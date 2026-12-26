use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Url;
use rig_agent::completion::PromptError;
use rig_agent::AgentBuilder;
use rig_core::tool::DynamicTool;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use super::inbox::TurnInboxGuard;
use super::rig_inbox::{InboxHook, RigInbox};
use crate::agent::llm::{Ev, Opts};
use crate::agent::model_gateway::ChatConfig;
use crate::agent::rig_memory::{
    checkpoint_dir, compact_with_gateway, is_context_overflow, load_checkpoint, load_turns,
    plan_context, text_tokens_and_chars, MemorySettings,
};
use crate::agent::shell_timeout::ShellTimeoutSettings;
use crate::presentation::{final_text, warn_reply_style};
use crate::prompts::system::system_prompt;
use crate::security::perm::{Lane, PermissionPolicy};
use rumi_core::protocol::{ExecutionState, STOPPED};

/// 任务线（非交互 lane，含任务与 cron）总轮次硬上限。
///
/// 到线不判失败也不冒充完成：走任务收尾路径交回阶段结果（已经做成什么、
/// 还差什么、下一步是什么），并写明已到轮次上限；外层重跑共用同一份总上限。
const RIG_MAX_TURNS: usize = 128;
/// 任务线到线收尾短推理自己的时限。
const TASK_TURN_LIMIT_SHORT_REPLY_SECS: u64 = 20;
/// 到线收尾短推理的系统提示：只要阶段结果三件事，不冒充完成。
const TASK_TURN_LIMIT_SHORT_SYSTEM: &str =
    "你是后台任务的执行侧，这次执行的轮次上限到了，先交回当前阶段结果。用两到四行写清：\
     已经做成什么、还差什么、下一步是什么，并写明已到轮次上限；\
     只说真的做成或查到的事，没做完的不写成已完成；不提内部工具名、编号或卡号。";
/// Native invalid-tool retries are bounded per distinct feedback by
/// `UnknownToolHook`; this ceiling is only a safety net against a runaway
/// provider that keeps inventing new wrong names.
const RIG_INVALID_TOOL_RETRY_BUDGET: usize = 256;
/// Rig 在连续第 5 个回合仍收到非 JSON 对象的工具参数时终止本次 run；
/// 期间每轮由 Rig 自动回传参数纠正，正常工具步骤会清零连续计数。
const RIG_MAX_CONSECUTIVE_MALFORMED_TURNS: usize = 4;
/// Rig runs tools in one model reply concurrently up to this bound. With
/// footprint ordering, annotated read-only tools (read/search/list) run side
/// by side; writes, shell and undeclared tools still wait for earlier calls.
const RIG_TOOL_CONCURRENCY: usize = 4;

/// 交互线（`Lane::Session`，含 `chat` 房间对话与 `foreground`）单轮预算。
///
/// 交互线 job 之间互斥：一轮对话拖多久，后面所有对话都在排队。所以只给交互线加硬预算。
/// 超限只结束当前这一轮，是否成为任务是意图路由/显式工具调用的事，不由预算代决定；
/// 收口回话走一次短推理，说本轮真有的进展，给不出就如实说明没有确认结论。
const SESSION_MAX_TURNS: usize = 20;
const SESSION_MAX_SECS: u64 = 300;
const SESSION_BUDGET_FALLBACK: &str =
    "这一轮目前没查到能确认的结果，卡在还没拿到够下结论的事实；可以让我接着从这一步查，或把范围再说具体一点。";
/// 收口短推理自己的时限：给得出就说进展，给不出就如实回落。
const SESSION_BUDGET_SHORT_REPLY_SECS: u64 = 20;
/// 收口回话不该出现的内部说法；命中即算不可用，回落固定文案。
const SESSION_BUDGET_BANNED: [&str; 4] = ["rumi_task", "预算", "任务", "卡"];
/// 收口短推理的系统提示：只要一句给用户的话，不要内部说法、不复述问题。
const SESSION_BUDGET_SHORT_SYSTEM: &str =
    "你在跟用户对话，这一轮时间到了，先回用户一句，剩下的接着做。只说你这一轮真的查到或做到的事\
     和接下来要做什么，一到两句话的大白话；不复述用户的问题；\
     不提任务、卡、编号、预算这类内部说法，不预告要多久。";

/// 首轮/中途把事接过去后回给用户的一句：按用户这句话与去向生成，不重复固定句。
const SESSION_HANDOFF_SHORT_SYSTEM: &str =
    "你刚把用户交办的事接过去继续做，先回用户一句自然的大白话。结合用户刚才这句话，     说明你接下来会把哪件事做完、会接着哪件推进；一到两句话；不复述用户的问题；     不提任务、卡、编号、预算这类内部说法；不承诺完成时间。";
/// 接手回执短推理自己的时限：拿不到一句自然回话就用带用户请求摘要的回落句。
const SESSION_HANDOFF_SHORT_SECS: u64 = 8;

/// 把用户原话压成可复述的短摘要（回落句用），去掉句尾标点。
fn prompt_brief(prompt: &str) -> String {
    let brief = prompt
        .trim()
        .trim_end_matches(|c| matches!(c, '。' | '；' | ';' | '.' | '！' | '!' | '？' | '?'));
    crate::clip_head(brief, 48)
}

fn trim_progress(progress: &str) -> &str {
    progress
        .trim()
        .trim_end_matches(|c| matches!(c, '。' | '；' | ';' | '.'))
}

/// 交出去之后的回落句（短推理给不出时用）：带上用户这件事的摘要与本轮进展，
/// 不说「已经接手继续处理」这种零信息固定句；真的一点信息都没有时直说目前没查到。
fn handoff_short_fallback(brief: &str, progress: Option<&str>) -> String {
    let brief = prompt_brief(brief);
    let progress = progress.map(trim_progress).filter(|text| !text.is_empty());
    match (brief.is_empty(), progress) {
        (false, Some(progress)) => format!(
            "这一轮做到「{progress}」；「{brief}」已经接过去了，完成后把结果送到这里。"
        ),
        (false, None) => format!("「{brief}」这件事已经接过去了，完成后把结果送到这里。"),
        (true, Some(progress)) => format!(
            "这一轮做到「{progress}」；剩下的已经接过去了，完成后把结果送到这里。"
        ),
        (true, None) => {
            "目前没查到能确认的结果，卡在还没拿到够下结论的事实；这件事已经接过去了，完成后把结果送到这里。"
                .into()
        }
    }
}

/// 超限收口的固定文案（短推理不可用时才用）：有本轮进展就先说这一轮做到哪里，
/// 再说后续去向；不出现任务号与内部术语。没进展时直说没查到、卡在哪，
/// 转出去了就带上用户这件事的摘要，不再全员同一句。
fn session_budget_message(progress: Option<&str>, handed_off: bool, brief: &str) -> String {
    if handed_off {
        return handoff_short_fallback(brief, progress);
    }
    let Some(progress) = progress.map(trim_progress).filter(|text| !text.is_empty()) else {
        return SESSION_BUDGET_FALLBACK.into();
    };
    format!("{progress}。这一轮先停在这里，剩下的可以让我继续。")
}

/// 单轮预算只由交互线本身决定，不按具体渠道写死。
fn session_turn_budget(kind: &str) -> Option<(usize, u64)> {
    (Lane::for_turn(kind) == Lane::Session).then_some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
}

/// 收口短推理的输入：用户的问题、本轮真有的进展、剩下的交给谁。
/// 系统提示由 Rig 的 preamble 单独传，这里只构造 user 正文。
fn session_budget_short_messages(prompt: &str, progress: Option<&str>, handed_off: bool) -> String {
    let question = crate::clip_head(prompt.trim(), 400);
    let done = progress
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("目前没查到能确认的结果，卡在还没拿到够下结论的事实");
    let ending = if handed_off {
        "剩下的已经接手继续做，有结果就送到这里。"
    } else {
        "这一轮先停在这里，等用户决定是否继续。"
    };
    format!("用户的问题：{question}\n这一轮已经做到的：{done}\n后续：{ending}")
}

/// 收口前的短推理：一次短模型调用，把本轮真有的进展说成一句给用户的话。
/// 超时、失败、空话或带内部说法都算给不出来，返回 None 由调用方回落诚实说明。
async fn session_budget_short_reply(
    config: &ChatConfig,
    opts: &Opts,
    progress: Option<&str>,
    handed_off: bool,
) -> Option<String> {
    let content = session_budget_short_messages(&opts.prompt, progress, handed_off);
    let gateway = OneShotGateway::load(crate::data_dir(), config).ok()?;
    let reply = tokio::time::timeout(
        Duration::from_secs(SESSION_BUDGET_SHORT_REPLY_SECS),
        gateway.complete_limited(
            config,
            SESSION_BUDGET_SHORT_SYSTEM,
            rig_core::message::Message::user(content),
            4096,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let text = final_text(reply);
    if text.is_empty() || SESSION_BUDGET_BANNED.iter().any(|word| text.contains(word)) {
        return None;
    }
    warn_reply_style(&text);
    Some(text)
}

/// 超限收口时自动把当前请求转成后台任务，让任务线接着跑；返回（是否转出去, 兜底文案）。
/// 只在首轮路由判为可继续的工作且有本轮实际进展时允许，普通问句不会因超限自动建卡。
/// 缺来源会话、未授权或建卡失败时回落自然文案，不向用户暴露内部术语。
async fn session_budget_takeover(
    opts: &Opts,
    allow_handoff: bool,
    progress: Option<String>,
) -> (bool, String) {
    if allow_handoff && progress.is_some() {
        if let Some(origin) = crate::agent::tools::session_task_origin(
            &opts.history_key,
            opts.source_job_id.as_deref(),
        ) {
            match crate::agent::tools::task::session_handoff_create(
                &opts.prompt,
                &opts.asker,
                &origin,
                None,
            )
            .await
            {
                Ok(id) => {
                    let progress = progress.filter(|text| !text.contains(&id));
                    return (
                        true,
                        session_budget_message(progress.as_deref(), true, &opts.prompt),
                    );
                }
                Err(error) => {
                    crate::log_err_here(&format!("交互线超限自动转后台失败：{error}"));
                }
            }
        }
    }
    (false, session_budget_message(progress.as_deref(), false, &opts.prompt))
}

async fn session_budget_reply(
    opts: &Opts,
    config: &ChatConfig,
    allow_handoff: bool,
    tx: &mpsc::Sender<Ev>,
    progress: Option<String>,
) -> Result<String, String> {
    let (handed_off, fallback) =
        session_budget_takeover(opts, allow_handoff, progress.clone()).await;
    let text = session_budget_short_reply(config, opts, progress.as_deref(), handed_off)
        .await
        .unwrap_or(fallback);
    let _ = tx.send(Ev::Replace(text.clone())).await;
    Ok(text)
}

/// 任务卡上已了结与未了结的事项，用于到线收尾时如实说明「还差什么」。
#[derive(Default)]
struct TaskStage {
    done: Vec<String>,
    open: Vec<String>,
}

fn task_stage_snapshot(opts: &Opts) -> TaskStage {
    let (Some(data), Some(id)) = (crate::data_dir(), opts.task_id.as_deref()) else {
        return TaskStage::default();
    };
    let Some(rec) = crate::ledger::task::load(&data, id) else {
        return TaskStage::default();
    };
    let mut stage = TaskStage::default();
    for step in &rec.steps {
        let title = step.title.trim();
        if title.is_empty() {
            continue;
        }
        match step.status {
            rumi_core::protocol::StepStatus::Done
            | rumi_core::protocol::StepStatus::Skipped
            | rumi_core::protocol::StepStatus::NoChange => stage.done.push(title.to_string()),
            _ => stage.open.push(title.to_string()),
        }
    }
    stage
}

/// 任务线到线收尾的固定文案：带本轮真实进展与卡上未了结事项，写明已到轮次上限。
fn task_turn_limit_message(progress: Option<&str>, limit: usize, stage: &TaskStage) -> String {
    let progress = progress.map(trim_progress).filter(|text| !text.is_empty());
    let done = match (progress, stage.done.is_empty()) {
        (Some(progress), true) => progress.to_string(),
        (Some(progress), false) => format!("{progress}；已了结的步骤：{}", stage.done.join("、")),
        (None, true) => "这轮还没留下可确认的阶段产出".to_string(),
        (None, false) => format!("已了结的步骤：{}", stage.done.join("、")),
    };
    let open = if stage.open.is_empty() {
        "卡上剩余步骤还没全部了结".to_string()
    } else {
        format!("还没做完 {} 项：{}", stage.open.len(), stage.open.join("；"))
    };
    let next = stage
        .open
        .first()
        .map(|first| format!("接着做「{first}」，做完按验收收尾。"))
        .unwrap_or_else(|| "接着把剩下的部分补上，再按验收收尾。".to_string());
    format!(
        "已到轮次上限（{limit} 轮），还没全部办完，先把当前阶段结果交回来。\n已经做成：{done}\n还差什么：{open}\n下一步：{next}"
    )
}

fn task_turn_limit_brief(
    opts: &Opts,
    progress: Option<&str>,
    stage: &TaskStage,
    limit: usize,
) -> String {
    let brief = crate::clip_head(opts.prompt.trim(), 600);
    let progress = progress
        .map(trim_progress)
        .filter(|text| !text.is_empty())
        .unwrap_or("没有记录到可确认的阶段进展");
    let done = if stage.done.is_empty() {
        "（卡上没有已了结的步骤）".to_string()
    } else {
        stage.done.join("；")
    };
    let open = if stage.open.is_empty() {
        "（卡上没读到未了结步骤）".to_string()
    } else {
        stage.open.join("；")
    };
    format!(
        "已到轮次上限（{limit} 轮）。\n任务说明：{brief}\n本轮最近进展：{progress}\n已了结步骤：{done}\n未了结步骤：{open}"
    )
}

async fn task_turn_limit_short_reply(
    config: &ChatConfig,
    opts: &Opts,
    progress: Option<&str>,
    stage: &TaskStage,
    limit: usize,
) -> Option<String> {
    let content = task_turn_limit_brief(opts, progress, stage, limit);
    let gateway = OneShotGateway::load(crate::data_dir(), config).ok()?;
    let reply = tokio::time::timeout(
        Duration::from_secs(TASK_TURN_LIMIT_SHORT_REPLY_SECS),
        gateway.complete_limited(
            config,
            TASK_TURN_LIMIT_SHORT_SYSTEM,
            rig_core::message::Message::user(content),
            1024,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let text = final_text(reply);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.contains("轮次上限") {
        Some(text.to_string())
    } else {
        Some(format!("已到轮次上限（{limit} 轮），还没全部办完，先交回阶段结果。\n{text}"))
    }
}

/// 任务线到线收尾：不返回错误，也不冒充完成，走现有收尾路径交阶段结果。
async fn task_turn_limit_reply(
    opts: &Opts,
    config: &ChatConfig,
    tx: &mpsc::Sender<Ev>,
    progress: Option<String>,
    limit: usize,
) -> Result<String, String> {
    let stage = task_stage_snapshot(opts);
    let fallback = task_turn_limit_message(progress.as_deref(), limit, &stage);
    let text = task_turn_limit_short_reply(config, opts, progress.as_deref(), &stage, limit)
        .await
        .unwrap_or(fallback);
    let _ = tx.send(Ev::Replace(text.clone())).await;
    Ok(text)
}

fn handoff_receipt_fallback(
    opts: &Opts,
    done: &super::session_route::Handoff,
    open_cards: &[super::session_route::OpenCard],
) -> String {
    let brief = crate::clip_head(opts.prompt.trim().trim_end_matches(|c| matches!(c, '。' | '；' | ';' | '.' | '！' | '!' | '？' | '?')), 48);
    match done {
        super::session_route::Handoff::Created(_) => {
            if brief.is_empty() {
                handoff_short_fallback(&opts.prompt, None)
            } else {
                format!("「{brief}」我接过去继续做，做完把结果送到这里。")
            }
        }
        super::session_route::Handoff::Continued(id) => {
            let title = open_cards
                .iter()
                .find(|card| card.id == *id)
                .map(|card| card.title.trim())
                .filter(|title| !title.is_empty());
            if let Some(title) = title {
                format!("「{}」这件事我接着往下做完，结果送到这里。", crate::clip_head(title, 40))
            } else if !brief.is_empty() {
                format!("「{brief}」我接着原来的继续做完，结果送到这里。")
            } else {
                handoff_short_fallback(&opts.prompt, None)
            }
        }
    }
}

/// 移交任务线后回给用户的一句：短推理按“用户这句话 + 新建/续办去向”自然生成；
/// 失败、空话或带内部术语时回落带用户请求/在办卡主题的说明句，不再全员同一句。
async fn session_handoff_receipt(
    config: &ChatConfig,
    opts: &Opts,
    done: &super::session_route::Handoff,
    open_cards: &[super::session_route::OpenCard],
) -> String {
    let fallback = handoff_receipt_fallback(opts, done, open_cards);
    let direction = match done {
        super::session_route::Handoff::Created(_) => {
            "去向：这件事刚接过去，接下来由后台接着做完。".to_string()
        }
        super::session_route::Handoff::Continued(id) => {
            let title = open_cards
                .iter()
                .find(|card| card.id == *id)
                .map(|card| card.title.trim())
                .filter(|title| !title.is_empty());
            match title {
                Some(title) => format!(
                    "去向：已有一件在做的「{}」，接下来接着原来的继续推进。",
                    crate::clip_head(title, 60)
                ),
                None => "去向：已有一件在做的同一件事，接下来接着原来的继续推进。".to_string(),
            }
        }
    };
    let content = format!(
        "用户刚才说：{}\n{}\n请直接回用户一句。",
        crate::clip_head(opts.prompt.trim(), 400),
        direction
    );
    let Ok(gateway) = OneShotGateway::load(crate::data_dir(), config) else {
        return fallback;
    };
    let Ok(Ok(reply)) = tokio::time::timeout(
        Duration::from_secs(SESSION_HANDOFF_SHORT_SECS),
        gateway.complete_limited(
            config,
            SESSION_HANDOFF_SHORT_SYSTEM,
            rig_core::message::Message::user(content),
            2048,
        ),
    )
    .await
    else {
        return fallback;
    };
    let text = final_text(reply);
    let text = text.trim();
    if text.is_empty() || SESSION_BUDGET_BANNED.iter().any(|word| text.contains(word)) {
        fallback
    } else {
        warn_reply_style(text);
        text.to_string()
    }
}

/// 会话线首轮路由／中途出口的统一出口：判成建卡就这一轮交出去，返回回给用户的一句；
/// 建卡失败只记日志并返回 None，由调用方回落原路，不让路由本身挡回话。
async fn session_route_handoff(
    config: &ChatConfig,
    opts: &Opts,
    origin: &crate::ledger::task::TaskOrigin,
    decision: &super::session_route::Decision,
    open_cards: &[super::session_route::OpenCard],
) -> Option<String> {
    match super::session_route::handoff(&opts.prompt, &opts.asker, origin, decision, open_cards)
        .await
    {
        Ok(done) => Some(session_handoff_receipt(config, opts, &done, open_cards).await),
        Err(error) => {
            crate::log_err_here(&format!("会话路由交出去失败：{error}"));
            None
        }
    }
}

fn chat_additional_params(config: &ChatConfig) -> serde_json::Value {
    json!({
        "chat_template_kwargs": {
            "enable_thinking": config.enable_thinking
        }
    })
}

/// 失败回执：上下文压缩失败或超出窗口时写明具体原因。
fn failure_message(error: &str, context_hint: Option<&str>) -> String {
    let mut message = format!("Rig loop 失败：{error}");
    if let Some(hint) = context_hint {
        message.push('｜');
        message.push_str(hint);
    }
    message
}

/// 上下文相关失败的具体原因：压缩失败在前，发送前已超窗口在后；都没命中就不猜。
fn context_failure_hint(
    tokens_before: u64,
    tokens_after: u64,
    settings: MemorySettings,
    compact_error: Option<&str>,
    overflow_error: bool,
) -> Option<String> {
    if let Some(error) = compact_error {
        return Some(format!(
            "会话上下文压缩失败（{error}），本轮未压缩发送，约 {tokens_before} tokens，窗口 {}",
            settings.context_window_tokens
        ));
    }
    let budget = settings
        .context_window_tokens
        .saturating_sub(settings.reserve_tokens);
    if tokens_after > budget {
        return Some(format!(
            "会话上下文超出模型窗口：约 {tokens_after} tokens，窗口 {}（预留 {}）",
            settings.context_window_tokens, settings.reserve_tokens
        ));
    }
    overflow_error.then(|| {
        format!(
            "模型上下文超限（约 {tokens_after} tokens，窗口 {}）",
            settings.context_window_tokens
        )
    })
}

/// Rig-native one-shot endpoint used by Rumi's short reasoning paths. The actual
/// provider transport lives in `rumi-runtime`; this adapter only carries Rumi config
/// and maps runtime errors to its user-facing wording.
pub(super) struct OneShotGateway {
    endpoint: rumi_runtime::model::ModelEndpoint,
}

fn one_shot_error(error: rumi_runtime::model::ModelCallError) -> String {
    use rumi_runtime::model::ModelCallError;
    if let Some(status) = error.http_status() {
        if status >= 400 {
            return format!("模型请求失败（HTTP {status}）");
        }
    }
    match error {
        ModelCallError::NotCompleted => "模型未完成回复".into(),
        other => format!("模型请求失败（Rig：{}）", other.kind_code()),
    }
}

fn one_shot_settings(config: &ChatConfig) -> rumi_runtime::model::RequestSettings {
    rumi_runtime::model::RequestSettings::default()
        .with_temperature(0.0)
        .with_additional_params(chat_additional_params(config))
}

impl OneShotGateway {
    pub(super) fn load(data: Option<&std::path::Path>, config: &ChatConfig) -> Result<Self, String> {
        let base_url = base_url_from_chat_url(&config.url)?;
        let key = crate::config::llm_key(data, &config.key_file)
            .map_err(|_| "Hub 未配置可读的模型密钥")?;
        Ok(Self {
            endpoint: rumi_runtime::model::ModelEndpoint::new(base_url, key, config.model.clone()),
        })
    }

    pub(super) async fn complete_limited(
        &self,
        config: &ChatConfig,
        system: &str,
        message: rig_core::message::Message,
        max_tokens: u64,
    ) -> Result<String, String> {
        let settings = one_shot_settings(config).with_max_tokens(max_tokens);
        self.complete_with(system, message, &settings).await
    }

    /// Rig extractor call: the model submits a typed value through the
    /// schema-derived `submit` tool; Rig owns validation and retry attempts.
    pub(super) async fn extract_typed<T>(
        &self,
        config: &ChatConfig,
        instructions: &str,
        message: rig_core::message::Message,
        retries: usize,
    ) -> Result<T, rig_agent::completion::StructuredOutputError>
    where
        T: schemars::JsonSchema
            + serde::de::DeserializeOwned
            + rig_core::wasm_compat::WasmCompatSend
            + rig_core::wasm_compat::WasmCompatSync
            + 'static,
    {
        let settings = one_shot_settings(config).with_max_tokens(4096);
        rumi_runtime::model::complete_typed(&self.endpoint, instructions, message, &settings, retries)
            .await
    }

    /// No output-token cap: used by compaction summaries, which previously used
    /// the raw gateway without `max_tokens`.
    pub(super) async fn complete_summary(
        &self,
        config: &ChatConfig,
        system: &str,
        message: rig_core::message::Message,
    ) -> Result<String, String> {
        self.complete_with(system, message, &one_shot_settings(config))
            .await
    }

    async fn complete_with(
        &self,
        system: &str,
        message: rig_core::message::Message,
        settings: &rumi_runtime::model::RequestSettings,
    ) -> Result<String, String> {
        let reply = rumi_runtime::model::complete_text(&self.endpoint, system, message, settings)
            .await
            .map_err(one_shot_error)?;
        let text = final_text(reply.text);
        if text.trim().is_empty() {
            return Err("模型未返回正文".into());
        }
        Ok(text)
    }
}

#[cfg(test)]
pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    run_with_task_turn_limit(opts, tx, cancel, config, RIG_MAX_TURNS).await
}

/// 网关入口使用：同一轮共享一份真实遥测，结束由 `record_gateway_outcome` 并进 timing。
pub(crate) async fn run_observed(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
    metrics: Arc<super::rig_hook::TurnMetrics>,
) -> Result<String, String> {
    run_with_task_turn_limit_inner(opts, tx, cancel, config, RIG_MAX_TURNS, metrics).await
}

#[cfg(test)]
async fn run_with_task_turn_limit(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
    task_turn_limit: usize,
) -> Result<String, String> {
    let metrics = Arc::new(super::rig_hook::TurnMetrics::default());
    run_with_task_turn_limit_inner(opts, tx, cancel, config, task_turn_limit, metrics).await
}

async fn run_with_task_turn_limit_inner(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
    task_turn_limit: usize,
    metrics: Arc<super::rig_hook::TurnMetrics>,
) -> Result<String, String> {
    let _ = tx.send(Ev::Status("正在准备上下文".into())).await;
    let _ = tx.send(Ev::Execution(ExecutionState::Running)).await;
    // 状态快答不再靠当前文字词表；必须先由结构化前置路由判成 check_status。
    let key = crate::config::llm_key(crate::data_dir(), &config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    // Provider construction belongs to rumi-runtime; the loop only builds Rig
    // agents and hooks on top of this model handle.
    let endpoint = rumi_runtime::model::ModelEndpoint::new(base_url, key, config.model.clone());
    let model = rumi_runtime::model::agent_model(&endpoint);
    let history_key = if opts.history_key.is_empty() {
        "room".to_string()
    } else {
        opts.history_key.clone()
    };
    let lane = Lane::for_turn(opts.kind);
    let session_budget = session_turn_budget(opts.kind);
    // 任务线硬轮次上限：外层重跑（MCP 激活 / 压缩重试）共用同一份已用轮次。
    let task_turn_cap = (lane == Lane::Task).then_some(task_turn_limit);
    let task_turns_used = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 会话从 Hub 的 mcp.json 装载；任务没有派发配置时用执行设备自己的 mcp.json。
    let mcp_data: Option<&Path> = opts
        .session_mcp_data
        .as_deref()
        .or_else(|| crate::data_dir());
    let policy = crate::security::perm::load(mcp_data, lane);
    let handoff_allowed = opts.allow_tools
        && (policy.allow("rumi_task") || policy.allow("rumi_task/create"));
    let shell_timeout = ShellTimeoutSettings::from_config(config);
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let thread_task = crate::agent::task_thread::task_of_key(&history_key).map(str::to_owned);
    // 前置路由只读少量会话历史和卡摘要：在组装模型、system prompt、MCP 和工具 schema
    // 之前就决定“直接答 / 只读查证 / 交卡 / 澄清”，避免早可结束的请求付完整准备成本。
    let session_origin = (lane == Lane::Session && handoff_allowed && !opts.card_wake)
        .then(|| {
            crate::agent::tools::session_task_origin(
                &opts.history_key,
                opts.source_job_id.as_deref(),
            )
        })
        .flatten();
    let open_cards = if session_origin.is_some() {
        super::session_route::open_cards(data)
    } else {
        Vec::new()
    };
    let pre_route_turns = if session_origin.is_some() {
        let recent_dir = data.map(Path::to_path_buf);
        let thread_task = thread_task.clone();
        let asker = opts.asker.clone();
        let runner = opts.runner.clone();
        let source_job_id = opts.source_job_id.clone();
        let history_peer = opts.history_peer.clone();
        let route_history_key = history_key.clone();
        tokio::task::spawn_blocking(move || match (recent_dir.as_deref(), thread_task.as_deref()) {
            (Some(dir), Some(task_id)) => crate::agent::task_thread::load_turns(
                dir,
                task_id,
                &asker,
                source_job_id.as_deref(),
            )
                .into_iter()
                .rev()
                .take(super::session_route::RECENT_TURNS)
                .collect(),
            (Some(dir), None) if !asker.is_empty() || !route_history_key.is_empty() => load_turns(
                &dir.join("hist.json"),
                &route_history_key,
                &asker,
                &history_peer,
                &runner,
            )
                .into_iter()
                .rev()
                .take(super::session_route::RECENT_TURNS)
                .collect(),
            _ => Vec::new(),
        })
        .await
        .unwrap_or_else(|error| {
            crate::log_err_here(&format!("会话路由历史读取失败：{error}"));
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let mut session_route_note: Option<String> = None;
    let mut session_budget_handoff = false;
    let mut session_history_need = super::session_route::HistoryNeed::Full;
    if let Some(origin) = session_origin.as_ref() {
        if !opts.prompt.trim().is_empty() {
            match super::session_route::classify(
                config,
                &opts.prompt,
                &pre_route_turns,
                &open_cards,
            )
            .await
            {
                Some(decision) if decision.route == super::session_route::Route::Handoff => {
                    metrics.record_route(&decision);
                    session_budget_handoff = handoff_allowed;
                    if let Some(reply) =
                        session_route_handoff(config, opts, origin, &decision, &open_cards).await
                    {
                        let _ = tx.send(Ev::Replace(reply.clone())).await;
                        return Ok(reply);
                    }
                }
                Some(decision) if decision.route == super::session_route::Route::Clarify => {
                    metrics.record_route(&decision);
                    let missing = if decision.reason.trim().is_empty() {
                        "你想要我只回答、只读查证，还是实际改动/执行？".to_string()
                    } else {
                        decision.reason.clone()
                    };
                    let reply = format!("我需要先确认一点：{missing}");
                    let _ = tx.send(Ev::Replace(reply.clone())).await;
                    return Ok(reply);
                }
                Some(decision) if decision.direct_reply.is_some() => {
                    metrics.record_route(&decision);
                    let reply = decision.direct_reply.expect("matched Some");
                    crate::presentation::warn_reply_style(&reply);
                    let _ = tx.send(Ev::Replace(reply.clone())).await;
                    return Ok(reply);
                }
                Some(decision) if decision.intent == super::session_route::Intent::CheckStatus => {
                    metrics.record_route(&decision);
                    session_history_need = decision.history_need;
                    if let Some(reply) = super::session_route::status_snapshot_reply(
                        data,
                        &decision,
                        rumi_core::protocol::now_ms(),
                    ) {
                        let _ = tx.send(Ev::Replace(reply.clone())).await;
                        return Ok(reply);
                    }
                    session_budget_handoff = false;
                    session_route_note = Some(super::session_route::route_note(decision.route));
                }
                Some(decision) => {
                    metrics.record_route(&decision);
                    session_history_need = decision.history_need;
                    session_budget_handoff =
                        handoff_allowed && decision.route != super::session_route::Route::Reply;
                    session_route_note = Some(super::session_route::route_note(decision.route));
                }
                None => {
                    metrics.record_route_fallback("invalid_or_unavailable");
                    let reply = "我没把这句话归类清楚：你想要我只回答、只读查证，还是实际修改/执行？".to_string();
                    let _ = tx.send(Ev::Replace(reply.clone())).await;
                    return Ok(reply);
                }
            }
        }
    }
    // 挂自动复查的长期卡走有界线程，不再叠一份覆盖许多旧轮次的压缩摘要；
    // 否则旧 checkpoint 会把刚裁掉的上下文重新带回每次例行复查。
    let deferred_history = data
        .zip(thread_task.as_deref())
        .and_then(|(dir, id)| crate::ledger::task::load(dir, id))
        .is_some_and(|record| record.deferred.is_some());
    let ckpt_dir = if deferred_history {
        None
    } else {
        data.map(checkpoint_dir)
    };
    // MCP discovery may wait on child-process handshakes or remote servers; overlap
    // it with loading/decoding this conversation's durable history.
    let rmcp_future = async {
        if opts.allow_tools {
            crate::agent::rig_rmcp::load(mcp_data, opts.mcp_config.as_deref(), &policy, lane).await
        } else {
            crate::agent::rig_rmcp::Loaded::default()
        }
    };
    let fallback_policy = policy.clone();
    let turns_future = {
        let data = data.map(Path::to_path_buf);
        let thread_task = thread_task.clone();
        let asker = opts.asker.clone();
        let runner = opts.runner.clone();
        let history_key = history_key.clone();
        let source_job_id = opts.source_job_id.clone();
        let history_peer = opts.history_peer.clone();
        let history_need = session_history_need;
        async move {
            let turns = tokio::task::spawn_blocking(move || match (data.as_deref(), thread_task.as_deref()) {
                (Some(dir), Some(task_id)) => crate::agent::task_thread::load_turns(
                    dir,
                    task_id,
                    &asker,
                    source_job_id.as_deref(),
                ),
                (Some(dir), None) if !asker.is_empty() || !history_key.is_empty() => load_turns(
                    &dir.join("hist.json"),
                    &history_key,
                    &asker,
                    &history_peer,
                    &runner,
                ),
                _ => Vec::new(),
            })
            .await
            .unwrap_or_else(|error| {
                crate::log_err_here(&format!("会话历史读取任务失败：{error}"));
                Vec::new()
            });
            super::session_route::trim_history(turns, history_need)
        }
    };
    let prompt_future = {
        let prompt_opts = opts.clone();
        let prompt_config = config.clone();
        async move {
            tokio::task::spawn_blocking(move || system_prompt(&prompt_config, &prompt_opts))
                .await
                .unwrap_or_else(|error| {
                    crate::log_err_here(&format!("开场提示准备任务失败：{error}"));
                    system_prompt(config, opts)
                })
        }
    };
    let tools_future = {
        let tools_opts = opts.clone();
        let policy = policy.clone();
        async move {
            tokio::task::spawn_blocking(move || {
                crate::agent::tools::advertised_rig_for_session(
                    &tools_opts,
                    shell_timeout,
                    &policy,
                )
            })
            .await
            .unwrap_or_else(|error| {
                crate::log_err_here(&format!("工具面准备任务失败：{error}"));
                crate::agent::tools::advertised_rig_for_session(opts, shell_timeout, &fallback_policy)
            })
        }
    };
    let checkpoint_future = {
        let ckpt_dir = ckpt_dir.clone();
        let checkpoint_key = history_key.clone();
        let load_ckpt = !opts.history_key.is_empty() || !opts.asker.is_empty();
        async move {
            tokio::task::spawn_blocking(move || {
                ckpt_dir
                    .as_deref()
                    .filter(|_| load_ckpt)
                    .and_then(|dir| load_checkpoint(dir, &checkpoint_key))
            })
            .await
            .unwrap_or_else(|error| {
                crate::log_err_here(&format!("检查点预读任务失败：{error}"));
                None
            })
        }
    };
    let (rmcp, turns, base_prompt, core_tools, checkpoint) = tokio::join!(
        rmcp_future,
        turns_future,
        prompt_future,
        tools_future,
        checkpoint_future
    );
    metrics.record_history(&turns);
    if let Some(first_warning) = rmcp.warnings.first() {
        let summary = if rmcp.warnings.len() == 1 {
            format!("MCP 警告：{first_warning}")
        } else {
            format!(
                "MCP 警告：{first_warning}（另 {} 条见日志）",
                rmcp.warnings.len() - 1
            )
        };
        let _ = tx.send(Ev::Milestone(summary)).await;
    }
    for warning in &rmcp.warnings {
        crate::log_err_here(warning);
    }
    // 在跑的 job 都接执行途中的追问：任务线、对话线都在下一次模型调用边界插入。
    let inbox = Arc::new(RigInbox::for_job(opts.source_job_id.clone()));
    let _inbox = TurnInboxGuard(opts.source_job_id.as_deref());
    let mut pending_feedback: Option<String> = None;
    // Shared with Rig's invalid-call hook: the hook delivers the first
    // correction inside the run, the outer loop only owns MCP activation.
    let delivered_tool_feedback = Arc::new(Mutex::new(HashSet::new()));
    let tool_face = ToolFace::new(core_tools, rmcp.tools, lane);
    // First-turn schema JSON encoding and token budgeting can be sizable with
    // many MCP tools; keep it off the async worker that serves Hub/TUI events.
    let mut tool_face = tokio::task::spawn_blocking(move || {
        let mut face = tool_face;
        face.prepare()
            .map_err(|error| format!("工具预算编码失败：{error}"))?;
        Ok::<_, String>(face)
    })
    .await
    .map_err(|error| format!("工具准备任务失败：{error}"))??;
    let session_progress = opts.source_role == "hub" && opts.kind == "chat";
    let turn_progress = Arc::new(super::rig_hook::TurnProgress::default());

    let mut overflowed = false;
    loop {
        // 上一轮外层重跑（MCP 激活 / 压缩重试）可能已把任务线轮次用完：
        // 到线直接收尾交阶段结果，不再起新 run，也不判失败。
        if let Some(limit) = task_turn_cap {
            if task_turns_used.load(std::sync::atomic::Ordering::Relaxed) >= limit {
                return task_turn_limit_reply(opts, config, tx, turn_progress.latest(), limit)
                    .await;
            }
        }
        // Snapshot before `prepare` borrows the face for this run. Active MCP
        // membership only changes between runs, when the outer loop activates a
        // deferred server group.
        let tool_snapshot = tool_face.snapshot();
        let (tools, prepared_tools) = tool_face
            .prepare()
            .map_err(|error| format!("工具预算编码失败：{error}"))?;
        let mut preamble = base_prompt.clone();
        preamble.push_str(&prepared_tools.deferred_block);
        if let Some(note) = session_route_note.as_deref() {
            preamble.push_str(note);
        }
        let handoff_batch = (lane == Lane::Session).then(|| {
            Arc::new(std::sync::Mutex::new(
                super::rig_hook::HandoffBatch::default(),
            ))
        });
        let observability = crate::agent::rig_hook::ObservabilityHook::new(
            tx.clone(),
            handoff_batch.clone(),
            session_progress,
            Some(Arc::clone(&turn_progress)),
        )
        .with_metrics(Arc::clone(&metrics));
        // 长工具调用期间由后台节拍补事实进度；守卫随本轮 run 结束自动取消。
        let _tool_heartbeat = observability.spawn_heartbeat();
        let mut builder = AgentBuilder::new(model.clone())
            .preamble(&preamble)
            .additional_params(chat_additional_params(config))
            .dynamic_tools(tools)
            .add_hook(InboxHook::new(
                Arc::clone(&inbox),
                tx.clone(),
                handoff_batch.clone(),
            ))
            .add_hook(observability)
            .add_hook(crate::agent::rig_hook::ContextBudgetHook::new(
                settings.compact_at_tokens,
                settings.keep_recent_tokens,
                settings.history_trim_at_tokens,
                settings.tool_result_head_chars,
            ))
            .add_hook(super::unknown_tool::UnknownToolHook::new(
                tool_snapshot,
                lane,
                Arc::clone(&delivered_tool_feedback),
                session_origin.is_some(),
            ));
        if let Some(limit) = task_turn_cap {
            builder = builder.add_hook(crate::agent::rig_hook::TurnBudgetHook::new(
                preamble.clone(),
                Arc::clone(&task_turns_used),
                task_turns_used.load(std::sync::atomic::Ordering::Relaxed),
                limit,
            ));
        }
        let agent = builder.build();

        let mut prepared = plan_context(
            settings,
            &preamble,
            prepared_tools.budget.tokens,
            &turns,
            &opts.prompt,
            &opts.asker,
            &opts.runner,
            &history_key,
            || checkpoint.as_ref(),
            overflowed,
        );
        let mut compact_error: Option<String> = None;
        if prepared.needs_compaction() {
            let _ = tx.send(Ev::Milestone("正在压缩会话上下文".into())).await;
            match compact_with_gateway(config, cancel, &mut prepared, ckpt_dir.as_deref()).await {
                Ok(()) => {}
                Err(error) if error == STOPPED => return Err(error),
                Err(error) => {
                    crate::log_err_here(&format!("会话上下文压缩失败：{error}"));
                    compact_error = Some(error);
                }
            }
        }
        // 压缩会替换起始历史；重试输入在其后追加，保留原文。
        prepared.history.extend(inbox.take_messages());
        let retry_feedback = pending_feedback.take();
        if let Some(feedback) = retry_feedback.as_deref() {
            prepared
                .history
                .push(rig_core::message::Message::user(feedback));
        }
        // The hook itself stops repeated identical feedback; the large Rig
        // budget only replaces the old outer-loop retry ceiling for distinct
        // recoverable invalid tool calls.
        let max_turns = match (session_budget, task_turn_cap) {
            (Some((turns, _)), _) => turns,
            (None, Some(limit)) => limit.saturating_sub(
                task_turns_used.load(std::sync::atomic::Ordering::Relaxed),
            ).max(1),
            (None, None) => RIG_MAX_TURNS,
        };
        let mut run = agent
            .prompt(opts.prompt.as_str())
            .max_turns(max_turns)
            .tool_concurrency(RIG_TOOL_CONCURRENCY)
            .ordered_by_footprint(true)
            .max_invalid_tool_call_retries(RIG_INVALID_TOOL_RETRY_BUDGET)
            .max_consecutive_malformed_tool_calls(Some(RIG_MAX_CONSECUTIVE_MALFORMED_TURNS));
        if !prepared.history.is_empty() {
            run = run.history(prepared.history);
        }
        // 走流式驱动：终态回执与阻塞驱动完全一致，但推理 delta 会经 hook 实时吐给会话，
        // 用户不必等整轮模型调用结束才看到思考内容。事件 feed 丢掉，跑动不被背压拖住。
        let (drive, events) = run.run_channel();
        drop(events);
        let drive = Box::pin(drive);
        let result = if let Some((_, max_secs)) = session_budget {
            tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Err(STOPPED.into());
                }
                result = tokio::time::timeout(Duration::from_secs(max_secs), drive) => {
                    match result {
                        Ok(result) => result,
                        Err(_) => {
                            return session_budget_reply(
                                opts,
                                config,
                                session_budget_handoff && turn_progress.mutated(),
                                tx,
                                turn_progress.latest(),
                            )
                            .await
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Err(STOPPED.into());
                }
                result = drive => result,
            }
        };
        // run 已结束，先停心跳，避免收口短推理/失败整理期间还报旧的「仍在执行」。
        drop(_tool_heartbeat);
        match result {
            Ok(response) => {
                let answer = final_text(response.output());
                if answer.is_empty() {
                    return Err("Rig loop 返回空回复".into());
                }
                if Lane::for_turn(opts.kind) == Lane::Session {
                    warn_reply_style(&answer);
                }
                let _ = tx.send(Ev::Replace(answer.clone())).await;
                return Ok(answer);
            }
            Err(error) => {
                if session_budget.is_some() && matches!(error, PromptError::MaxTurns { .. }) {
                    return session_budget_reply(
                        opts,
                        config,
                        session_budget_handoff && turn_progress.mutated(),
                        tx,
                        turn_progress.latest(),
                    )
                    .await;
                }
                if let Some(limit) = task_turn_cap {
                    if matches!(error, PromptError::MaxTurns { .. }) {
                        return task_turn_limit_reply(
                            opts,
                            config,
                            tx,
                            turn_progress.latest(),
                            limit,
                        )
                        .await;
                    }
                    if task_turns_used.load(std::sync::atomic::Ordering::Relaxed) >= limit {
                        return task_turn_limit_reply(
                            opts,
                            config,
                            tx,
                            turn_progress.latest(),
                            limit,
                        )
                        .await;
                    }
                }
                let handed_off = match local_session_stop(&error) {
                    Some(SessionStop::Handoff) => handoff_batch.as_ref().is_some_and(|batch| {
                        let batch = batch.lock().unwrap();
                        !batch.ids.is_empty()
                    }),
                    None => false,
                };
                if handed_off {
                    // 卡已建好转出去了，回用户那句也走短推理；回落句带上用户这件事与本轮进展，
                    // 不用「已经接手继续处理」这种零信息固定句。
                    let progress = turn_progress.latest();
                    let receipt = session_budget_short_reply(
                        config,
                        opts,
                        progress.as_deref(),
                        true,
                    )
                    .await
                    .unwrap_or_else(|| handoff_short_fallback(&opts.prompt, progress.as_deref()));
                    let _ = tx.send(Ev::Replace(receipt.clone())).await;
                    return Ok(receipt);
                }
                let raw_error = error.to_string();
                let overflow_error = is_context_overflow(&raw_error);
                if !overflowed && overflow_error {
                    overflowed = true;
                    delivered_tool_feedback.lock().unwrap().clear();
                    continue;
                }
                let hint = context_failure_hint(
                    prepared.tokens_before,
                    prepared.tokens_after,
                    settings,
                    compact_error.as_deref(),
                    overflow_error,
                );
                let message = failure_message(&raw_error, hint.as_deref());
                let PromptError::UnknownToolCall { tool_name, .. } = &error else {
                    return Err(message);
                };
                // 会话中途出口：会话轮里点了会话线没授权的工具（权限不够），
                // 当轮建卡交出去，不等轮次／时间上限。
                if let Some(origin) = session_origin.as_ref() {
                    let denied_here = crate::agent::tools::tool_exists_in_system(tool_name)
                        && !crate::security::perm::load(crate::data_dir(), lane).allow(tool_name);
                    if denied_here {
                        // 会话线权限不够被迫中途交卡：能交给外部编码 Agent 的就别让
                        // Rumi 自己再烧一轮任务线；用户点名 Copilot 的首轮路由会在前面生效。
                        let decision = super::session_route::Decision::handoff(None).with_driver(Some(
                            rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() },
                        ));
                        if let Some(reply) =
                            session_route_handoff(config, opts, origin, &decision, &open_cards).await
                        {
                            let _ = tx.send(Ev::Replace(reply.clone())).await;
                            return Ok(reply);
                        }
                    }
                }
                // Feedback/repair already happened inside Rig's native hook.
                // Reaching here with no deferred MCP group to activate means
                // the correction was repeated or could not be applied: keep
                // the terminal error instead of starting another outer run.
                let Some(feedback) = tool_face.activate_unknown(tool_name) else {
                    return Err(message);
                };
                delivered_tool_feedback.lock().unwrap().clear();
                pending_feedback = Some(feedback);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SessionStop {
    Handoff,
}

fn local_session_stop(error: &PromptError) -> Option<SessionStop> {
    let PromptError::Cancelled { reason, .. } = error else {
        return None;
    };
    (reason == super::rig_hook::HANDOFF_STOP).then_some(SessionStop::Handoff)
}

/// 估算用的工具编码：按这一轮真正下发的 schema 序列化，含 MCP 工具。
///
/// 旧实现只序列化 rumi 核心工具、MCP 侧仅追加一行名字，少算约 100KB（≈27K token），
/// 压缩阈值因此永远达不到，历史一路涨到超窗（实测 13.6% 请求超 128K）。
fn compose_tools_blob(tools: &[DynamicTool]) -> serde_json::Result<String> {
    #[derive(serde::Serialize)]
    struct BudgetTool {
        description: String,
        name: rig_core::message::ToolName,
        parameters: serde_json::Value,
    }

    struct BudgetTools<'a>(&'a [DynamicTool]);

    impl serde::Serialize for BudgetTools<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(self.0.iter().map(|tool| {
                let definition = tool.definition();
                BudgetTool {
                    name: definition.name,
                    description: definition.description,
                    parameters: definition.parameters,
                }
            }))
        }
    }

    serde_json::to_string(&BudgetTools(tools))
}

/// MCP 工具数超过这个值才转两级加载：常驻 rumi 与编码工具，MCP 只列名字。
/// 阈值取 8：小规模安装（一两个 server、几个工具）schema 只有几 KB，
/// 为省这点体积付出的首调往返不划算。
const DEFER_MCP_TOOLS_MIN: usize = 8;

/// 本轮的工具面：会话 MCP 随核心工具一起提供；任务 MCP 可按需装载。
struct ToolFace {
    core: Vec<DynamicTool>,
    mcp: Vec<DynamicTool>,
    active: BTreeSet<String>,
    prepared: Option<PreparedToolFace>,
}

struct PreparedToolFace {
    active_mcp: Vec<usize>,
    deferred_block: String,
    budget: ToolBudget,
}

struct ToolBudget {
    tokens: u64,
}

impl ToolFace {
    fn new(core: Vec<DynamicTool>, mcp: Vec<DynamicTool>, lane: Lane) -> Self {
        let mut active = BTreeSet::new();
        if lane == Lane::Session || mcp.len() < DEFER_MCP_TOOLS_MIN {
            for tool in &mcp {
                active.insert(tool.name().as_str().to_string());
            }
        }
        Self {
            core,
            mcp,
            active,
            prepared: None,
        }
    }

    fn prepare(&mut self) -> serde_json::Result<(Vec<DynamicTool>, &PreparedToolFace)> {
        let collect_tools = |active_mcp: &[usize]| {
            let mut tools = Vec::with_capacity(self.core.len() + active_mcp.len());
            tools.extend(self.core.iter().cloned());
            tools.extend(active_mcp.iter().map(|&index| self.mcp[index].clone()));
            tools
        };
        match &mut self.prepared {
            Some(face) => Ok((collect_tools(&face.active_mcp), face)),
            slot => {
                let mut active_mcp = Vec::new();
                let mut deferred = Vec::new();
                for (index, tool) in self.mcp.iter().enumerate() {
                    let name = tool.name().as_str();
                    if self.active.contains(name) {
                        active_mcp.push(index);
                    } else {
                        deferred.push(name.to_string());
                    }
                }
                deferred.sort();
                let tools = collect_tools(&active_mcp);
                let blob = compose_tools_blob(&tools)?;
                let (tokens, _) = text_tokens_and_chars(&blob);
                Ok((
                    tools,
                    slot.insert(PreparedToolFace {
                        active_mcp,
                        deferred_block: crate::prompts::runtime::deferred_tools_block(&deferred),
                        budget: ToolBudget { tokens },
                    }),
                ))
            }
        }
    }

    /// Tool names and active set seen by one Rig run's invalid-call hook.
    fn snapshot(&self) -> super::unknown_tool::ToolFaceSnapshot {
        super::unknown_tool::ToolFaceSnapshot {
            mcp_names: self
                .mcp
                .iter()
                .map(|tool| tool.name().as_str().to_string())
                .collect(),
            active: self.active.iter().cloned().collect(),
        }
    }

    /// Outer loop only handles unknown calls that require a new tool face:
    /// activating every deferred tool of the canonical MCP server group. All
    /// feedback/repair cases are resolved inside Rig's invalid-call hook.
    fn activate_unknown(&mut self, name: &str) -> Option<String> {
        use super::unknown_tool::{classify_unknown_tool, UnknownToolRecovery};
        let mcp_names: Vec<String> = self
            .mcp
            .iter()
            .map(|tool| tool.name().as_str().to_string())
            .collect();
        let UnknownToolRecovery::Activate(canonical) =
            classify_unknown_tool(name, &mcp_names, &self.active, |_| false)
        else {
            return None;
        };
        // 同一个 MCP 服务器的按需工具一次全部装载：一次首调代价就够，
        // 不按工具逐个吃 unknown or disallowed 往返。
        let group: Vec<String> = match mcp_server_prefix(&canonical) {
            Some(prefix) => mcp_names
                .iter()
                .filter(|tool| tool.starts_with(&prefix))
                .cloned()
                .collect(),
            None => vec![canonical.clone()],
        };
        self.active.extend(group);
        self.prepared = None;
        Some(crate::prompts::runtime::tool_activated_feedback(&canonical))
    }
}

/// MCP 工具名归组前缀：`mcp_<server>_<tool>` 取到服务器段。
/// 不按服务器的工具（没有 `mcp_<server>_` 形制）不归组。
fn mcp_server_prefix(name: &str) -> Option<String> {
    let rest = name.strip_prefix("mcp_")?;
    let (server, _) = rest.split_once('_')?;
    (!server.is_empty()).then(|| format!("mcp_{server}_"))
}

fn base_url_from_chat_url(url: &str) -> Result<String, String> {
    let mut parsed = Url::parse(url).map_err(|error| format!("llm.url 无效：{error}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("llm.url 不支持内嵌用户名或密码".into());
    }
    let path = parsed.path().to_string();
    let base_path = path
        .strip_suffix("/chat/completions")
        .ok_or("llm.url 必须指向 /chat/completions")?;
    let base_path = if base_path.is_empty() { "/" } else { base_path };
    parsed.set_path(base_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(trim_trailing_slash(parsed).to_string())
}

fn trim_trailing_slash(mut url: Url) -> Url {
    if url.path() != "/" {
        let trimmed = url.path().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            url.set_path(&trimmed);
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::super::rig_memory::text_tokens;
    use super::*;
    use crate::prompts::system::{compose_prompt, duty_body_in, PREAMBLE_LINE};
    use rig_core::message::ToolName;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn tool_budget_encoding_preserves_the_model_schema_projection() {
        let parameters = json!({
            "type": "object",
            "properties": {"page":{"type":"integer","description":"查询第几页"}},
        });
        let description = "只读查询\n\"下一页\"";
        let tool = DynamicTool::new(
            ToolName::new("list_sessions").unwrap(),
            description,
            parameters.clone(),
            |_| Box::pin(async { unreachable!() }),
        );
        assert_eq!(
            compose_tools_blob(&[tool]).unwrap(),
            json!([{
                "name": "list_sessions",
                "description": description,
                "parameters": parameters,
            }])
            .to_string()
        );
    }

    #[test]
    fn failure_message_names_the_context_cause_only_when_known() {
        let settings = MemorySettings {
            context_window_tokens: 128_000,
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            keep_head_tokens: 4_000,
            compact_at_tokens: 1_000_000,
            history_trim_at_tokens: 48_000,
            tool_result_head_chars: 512,
        };
        let raw = "ProviderResponseError: status 400 Bad Request: refused";
        assert_eq!(
            failure_message(raw, None),
            format!("Rig loop 失败：{raw}")
        );
        assert_eq!(
            context_failure_hint(120_000, 90_000, settings, None, false),
            None
        );
        assert!(
            context_failure_hint(120_000, 120_000, settings, None, false)
                .unwrap()
                .contains("会话上下文超出模型窗口")
        );
        let failed =
            context_failure_hint(120_000, 120_000, settings, Some("网关 HTTP 400"), false).unwrap();
        assert!(failed.contains("会话上下文压缩失败（网关 HTTP 400）"));
        assert!(context_failure_hint(1_000, 1_000, settings, None, true)
            .unwrap()
            .contains("模型上下文超限"));
        assert_eq!(
            failure_message(raw, Some("会话上下文压缩失败")),
            format!("Rig loop 失败：{raw}｜会话上下文压缩失败")
        );
    }

    #[test]
    fn tool_face_activates_deferred_mcp_groups_and_keeps_session_line_fully_active() {
        let mcp = (0..DEFER_MCP_TOOLS_MIN)
            .rev()
            .map(|index| {
                DynamicTool::new(
                    ToolName::new(format!("fixture_mcp_{index}")).unwrap(),
                    "fixture",
                    json!({"type":"object"}),
                    |_| Box::pin(async { unreachable!() }),
                )
            })
            .collect::<Vec<_>>();
        let mut session = ToolFace::new(Vec::new(), mcp.clone(), Lane::Session);
        let (tools, initial) = session.prepare().unwrap();
        assert_eq!(tools.len(), DEFER_MCP_TOOLS_MIN);
        assert!(tools
            .iter()
            .any(|tool| tool.name().as_str() == "fixture_mcp_0"));
        assert!(initial.deferred_block.is_empty());

        let mut face = ToolFace::new(Vec::new(), mcp, Lane::Task);
        let (tools, initial) = face.prepare().unwrap();
        assert!(tools.is_empty());
        assert!(initial
            .deferred_block
            .contains("fixture_mcp_0,fixture_mcp_1"));
        assert!(face.activate_unknown("fixture_mcp_0").is_some());
        assert!(face.prepared.is_none());
        let (tools, active) = face.prepare().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name().as_str(), "fixture_mcp_0");
        assert!(!active.deferred_block.contains("fixture_mcp_0"));
        let encoded = compose_tools_blob(&tools).unwrap();
        assert_eq!(active.budget.tokens, text_tokens(&encoded));
        // Feedback/repair is the Rig hook's job; activation is idempotent and
        // declines names that need no new tool face.
        assert!(face.activate_unknown("fixture_mcp_0").is_none());
        assert!(face.activate_unknown("fixture_missing").is_none());
        let (retry_tools, retry) = face.prepare().unwrap();
        assert_eq!(compose_tools_blob(&retry_tools).unwrap(), encoded);
        assert!(!retry.deferred_block.contains("fixture_mcp_0"));
    }

    #[test]
    fn activate_unknown_activates_the_whole_mcp_server_group_on_first_call() {
        let fixture = |name: &str| {
            DynamicTool::new(
                ToolName::new(name.to_string()).unwrap(),
                "fixture",
                json!({"type":"object"}),
                |_| Box::pin(async { unreachable!() }),
            )
        };
        let mut mcp: Vec<_> = (0..DEFER_MCP_TOOLS_MIN)
            .map(|index| fixture(&format!("mcp_aide_tool{index}")))
            .collect();
        mcp.push(fixture("mcp_demo_send"));
        let mut face = ToolFace::new(Vec::new(), mcp, Lane::Task);
        assert!(face.prepare().unwrap().0.is_empty());
        assert!(face.activate_unknown("mcp_aide_tool0").is_some());
        let (tools, active) = face.prepare().unwrap();
        assert!(tools
            .iter()
            .all(|tool| tool.name().as_str().starts_with("mcp_aide_")));
        assert_eq!(tools.len(), DEFER_MCP_TOOLS_MIN);
        assert!(active.deferred_block.contains("mcp_demo_send"));
        // 同服务器的其它工具已可直接调用，无需再次激活。
        assert!(face.activate_unknown("mcp_aide_tool1").is_none());
    }

    #[test]
    fn bare_mcp_tool_name_resolves_to_the_qualified_tool_only_when_unique() {
        let fixture = |name: &str| {
            DynamicTool::new(
                ToolName::new(name.to_string()).unwrap(),
                "fixture",
                json!({"type":"object"}),
                |_| Box::pin(async { unreachable!() }),
            )
        };
        // cron／任务 lane 工具多时全部折叠：旧卡里的裸名 `send` 要能装载并按规范名重发。
        let mut deferred: Vec<_> = (0..DEFER_MCP_TOOLS_MIN)
            .map(|index| fixture(&format!("mcp_pad_tool{index}")))
            .collect();
        deferred.push(fixture("mcp_demo_send"));
        let mut face = ToolFace::new(Vec::new(), deferred, Lane::Task);
        assert!(face.prepare().unwrap().0.is_empty());
        assert_eq!(
            face.activate_unknown("send"),
            Some(crate::prompts::runtime::tool_activated_feedback("mcp_demo_send"))
        );
        let (tools, _) = face.prepare().unwrap();
        assert_eq!(tools[0].name().as_str(), "mcp_demo_send");
        // 已装载后再用裸名：由 in-run hook 修成规范名，不再需要外层激活。
        assert_eq!(face.activate_unknown("send"), None);

        // 两个服务器都有同名工具时不猜，归属缺失反馈。
        let mut ambiguous = ToolFace::new(
            Vec::new(),
            vec![fixture("mcp_demo_send"), fixture("mcp_other_send")],
            Lane::Task,
        );
        assert_eq!(ambiguous.activate_unknown("send"), None);
    }

    #[tokio::test]
    async fn conversation_dry_run_measures_the_rig_execution_path() {
        const REPLAY_PROMPT: &str = "Check the task log fixture and explain what replay does.";
        const ANCHOR: &str = "The log confirms replay. I’ll check what it restores.";
        let data =
            std::env::temp_dir().join(format!("rumi-path-replay-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();
        for (prompt, replies, allow_tools, expected, budget) in [
            (
                "Why does the Hub read task logs at startup?",
                vec![answer("To restore task status, not to rerun tasks.")],
                false,
                Some("To restore task status, not to rerun tasks."),
                (1, 0, 0, 0),
            ),
            (
                REPLAY_PROMPT,
                {
                    let mut first = tool_call("rumi_cron", json!({"action":"list"}));
                    first["message"]["content"] = json!("I am getting started.");
                    let mut next = first.clone();
                    next["message"]["content"] = json!(ANCHOR);
                    next["message"]["tool_calls"][0]["id"] = json!("fixture-followup");
                    vec![
                        first,
                        next,
                        answer("Replay restores status without rerunning tasks."),
                    ]
                },
                true,
                Some("Replay restores status without rerunning tasks."),
                (3, 2, 0, 2),
            ),
            (
                "Continue the previous scheduled job.",
                vec![answer("Which scheduled job should I continue?")],
                false,
                Some("Which scheduled job should I continue?"),
                (1, 0, 0, 0),
            ),
            (
                "Continue the previous scheduled job.",
                vec![
                    tool_call("fixture_missing_scheduler", json!({})),
                    answer("Which scheduled job should I continue?"),
                ],
                false,
                Some("Which scheduled job should I continue?"),
                (2, 1, 1, 0),
            ),
            (
                "Continue the previous scheduled job.",
                vec![tool_call("fixture_missing_scheduler", json!({})); 3],
                false,
                None,
                (2, 2, 1, 0),
            ),
            (
                "Check whether the requested scheduler tool is available.",
                vec![
                    tool_call("fixture_missing_scheduler", json!({})),
                    tool_call("fixture_missing_timer", json!({})),
                    answer("The requested scheduler tool is not available."),
                ],
                true,
                Some("The requested scheduler tool is not available."),
                (3, 2, 2, 0),
            ),
            (
                "Check whether the requested scheduler tool is available.",
                vec![tool_call("fixture_missing_scheduler", json!({})); 3],
                true,
                None,
                (2, 2, 1, 0),
            ),
            (
                "Check whether either scheduler tool is available.",
                vec![
                    tool_call("fixture_missing_scheduler", json!({})),
                    tool_call("fixture_missing_timer", json!({})),
                    tool_call("fixture_missing_scheduler", json!({})),
                    tool_call("fixture_missing_timer", json!({})),
                ],
                true,
                None,
                (3, 3, 2, 0),
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            );
            let (trace_tx, mut trace) = mpsc::unbounded_channel();
            let index = Arc::new(AtomicUsize::new(0));
            let app = axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                    let round = index.fetch_add(1, Ordering::Relaxed);
                    let reply = replies.get(round).cloned();
                    trace_tx
                        .send((request, reply.as_ref().is_some_and(|r| r["finish_reason"] == "tool_calls")))
                        .unwrap();
                    async move {
                        match reply {
                            Some(choice) => axum::response::Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(axum::body::Body::from(sse_reply(&choice)))
                                .unwrap(),
                            None => axum::response::Response::builder()
                                .status(500)
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(
                                    json!({"error":{"message":"fixture script exhausted"}})
                                        .to_string(),
                                ))
                                .unwrap(),
                        }
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let config =
                serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
            let mut opts = Opts::for_test();
            opts.prompt = prompt.into();
            opts.allow_tools = allow_tools;
            opts.source_role = "hub".into();
            let (tx, mut events) = mpsc::channel(128);
            let (_stop, mut stop) = watch::channel(false);
            let outcome =
                tokio::time::timeout(Duration::from_secs(5), run(&opts, &tx, &mut stop, &config))
                    .await
                    .expect("replay timed out");
            server.abort();
            let requests: Vec<_> = std::iter::from_fn(|| trace.try_recv().ok()).collect();
            if allow_tools {
                for (request, _) in &requests {
                    let tools = request["tools"].as_array().expect("tool-enabled request");
                    assert!(!tools.is_empty());
                    assert!(tools
                        .iter()
                        .all(|tool| tool["function"]["name"] != "rumi_result_page"));
                }
            }
            let attempts = requests.iter().filter(|(_, asked)| *asked).count();
            // Rig native invalid-call retries deliver Rumi's correction as a
            // synthetic tool result (not a fresh user turn as the old outer
            // loop did). Either carrier counts as a corrective retry here.
            let retries = requests
                .iter()
                .filter(|(request, _)| {
                    request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| {
                            matches!(message["role"].as_str(), Some("user" | "tool"))
                                && message["content"].to_string().contains("fixture_missing_")
                        })
                })
                .count();
            let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
            let completed_tools = events
                .iter()
                .filter(|event| matches!(event, Ev::ToolEvent { result, .. } if result.starts_with("完成")))
                .count();
            let progress: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Ev::SessionProgress(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if prompt == REPLAY_PROMPT {
                assert_eq!(progress, [ANCHOR]);
            } else {
                assert!(progress.is_empty(), "{progress:?}");
            }
            assert_eq!(
                (requests.len(), attempts, retries, completed_tools),
                budget,
                "{prompt}"
            );
            assert_eq!(outcome.as_deref().ok(), expected, "{outcome:?}");
            if expected.is_none() {
                assert!(outcome.unwrap_err().contains("fixture_missing_scheduler"));
            }
            if completed_tools != 0 {
                assert!(requests[1].0["messages"]
                    .to_string()
                    .contains("\\\"crons\\\""));
            }
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn session_budget_message_carries_actual_progress_and_no_internal_terms() {
        let first = session_budget_message(Some("查清了轮次上限在 rig_loop.rs"), false, "帮我看下超限那句回话");
        let second = session_budget_message(Some("跑通了相关单测"), true, "把导出改成 CSV");
        assert_ne!(first, second);
        assert!(first.contains("查清了轮次上限在 rig_loop.rs"), "{first}");
        assert!(second.contains("跑通了相关单测"), "{second}");
        assert!(second.contains("把导出改成 CSV"), "{second}");
        for text in [
            &first,
            &second,
            &session_budget_message(None, false, "帮我看下超限那句回话"),
            &session_budget_message(None, true, "把导出改成 CSV"),
        ] {
            for banned in ["rumi_task", "预算", "任务", "{id}", "后台"] {
                assert!(!text.contains(banned), "{banned} in {text}");
            }
            // 「卡在」是真人话，不算内部术语；剩下的「卡」才算。
            assert!(!text.replace("卡在", "").contains('卡'), "{text}");
        }
        // 没转出去又没进展：直说没查到、卡在哪；转出去了：带上用户这件事的摘要。
        assert_eq!(
            session_budget_message(None, false, "帮我看下超限那句回话"),
            SESSION_BUDGET_FALLBACK
        );
        assert!(SESSION_BUDGET_FALLBACK.contains("没查到"), "{SESSION_BUDGET_FALLBACK}");
        assert!(SESSION_BUDGET_FALLBACK.contains("卡在"), "{SESSION_BUDGET_FALLBACK}");
        let handed = session_budget_message(None, true, "把导出改成 CSV");
        assert!(handed.contains("把导出改成 CSV"), "{handed}");
        assert!(handed.contains("已经接过去了"), "{handed}");
        // 没有用户原话与进展时也不说「已经接手继续处理」这类零信息固定句。
        let bare = session_budget_message(None, true, "");
        assert!(!bare.contains("已经接手继续处理"), "{bare}");
        assert!(bare.contains("没查到") && bare.contains("卡在"), "{bare}");
        let local = session_budget_message(Some("定位到两个相关文件。"), false, "帮我看下日志");
        assert!(local.contains("定位到两个相关文件"), "{local}");
        assert!(!local.contains("。.") && !local.contains("。。"), "{local}");
    }

    #[test]
    fn session_budget_short_messages_carry_question_and_progress() {
        let content = session_budget_short_messages("帮我看下超限那句回话", Some("查到了 rig_loop.rs"), false);
        assert!(content.contains("帮我看下超限那句回话"), "{content}");
        assert!(content.contains("查到了 rig_loop.rs"), "{content}");
        assert!(content.contains("等用户决定是否继续"), "{content}");
        let handed = session_budget_short_messages("把这批文档校准完", Some("改完了三篇"), true);
        assert!(handed.contains("已经接手继续做"), "{handed}");
        let local = session_budget_short_messages("问一句", None, false);
        assert!(local.contains("目前没查到能确认的结果"), "{local}");
        assert!(local.contains("卡在"), "{local}");
        assert!(local.contains("等用户决定是否继续"), "{local}");
    }

    #[test]
    fn handoff_fallback_uses_request_or_open_card_not_one_fixed_sentence() {
        let opts = session_route_opts("把这几篇校准过的笔记和文档再过一遍");
        let created = super::super::session_route::Handoff::Created("card-1".into());
        let text = super::handoff_receipt_fallback(&opts, &created, &[]);
        assert!(text.contains("把这几篇校准过的笔记和文档再过一遍"), "{text}");
        assert!(!text.contains("任务") && !text.contains("卡") && !text.contains("预算"));
        let opts = session_route_opts("接着往下做");
        let open = vec![super::super::session_route::OpenCard {
            id: "card-2".into(),
            status: "doing".into(),
            title: "校准通道与集成笔记".into(),
        }];
        let continued = super::super::session_route::Handoff::Continued("card-2".into());
        let text = super::handoff_receipt_fallback(&opts, &continued, &open);
        assert!(text.contains("校准通道与集成笔记"), "{text}");
        assert!(!text.contains("这件事接着原来的做"), "{text}");
        // 没有用户原话也没有卡标题时，回落句也要带出没查到、卡在哪，而不是一句固定套话。
        let blank = session_route_opts("");
        let bare = super::handoff_receipt_fallback(&blank, &continued, &[]);
        assert!(bare.contains("没查到") && bare.contains("卡在"), "{bare}");
    }

    #[test]
    fn session_budget_is_decided_by_lane_not_channel() {
        assert_eq!(
            session_turn_budget("chat"),
            Some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
        );
        assert_eq!(
            session_turn_budget("foreground"),
            Some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
        );
        assert_eq!(session_turn_budget("task"), None);
        assert_eq!(session_turn_budget("cron"), None);
    }

    #[tokio::test]
    async fn chat_kind_closes_at_session_turn_budget_with_natural_fallback() {
        let data =
            std::env::temp_dir().join(format!("rumi-chat-budget-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let index = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&index);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let served = Arc::clone(&served);
                async move {
                    // 收口短推理走非流式 JSON；这里让它失败，验的是回落固定文案。
                    if !String::from_utf8_lossy(&body).contains("\"stream\":true") {
                        return axum::response::Response::builder()
                            .status(500)
                            .body(axum::body::Body::from("fixture short reply failure"))
                            .unwrap();
                    }
                    let round = served.fetch_add(1, Ordering::Relaxed);
                    let choice = if round < SESSION_MAX_TURNS {
                        tool_call("rumi_cron", json!({"action":"list"}))
                    } else {
                        answer("fixture should not reach this round")
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.prompt = "keep going until the session budget closes the turn".into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(30), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("chat budget replay timed out");
        server.abort();

        // 只数流式轮次；收口短推理那次非流式请求不计在内。
        assert_eq!(index.load(Ordering::Relaxed), SESSION_MAX_TURNS);
        let expected = session_budget_message(
            Some("已管理定时 list"),
            false,
            "keep going until the session budget closes the turn",
        );
        assert_eq!(outcome.as_deref(), Ok(expected.as_str()));
        assert!(!SESSION_BUDGET_FALLBACK.contains("rumi_task"));
        assert!(!SESSION_BUDGET_FALLBACK.contains("预算"));
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == &expected)));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 超限收口拿本轮助手正文里的进展，而不是固定句式。
    #[tokio::test]
    async fn chat_budget_closes_with_the_progress_this_turn_made() {
        let data = std::env::temp_dir().join(format!(
            "rumi-chat-budget-progress-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || async move {
                let choice = answer_with_tool(
                    "已查清轮次上限在 rig_loop.rs 里",
                    "rumi_cron",
                    json!({"action": "list"}),
                );
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse_reply(&choice)))
                    .unwrap()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.prompt = "keep going until the session budget closes the turn".into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(30), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("chat budget progress replay timed out");
        server.abort();

        let reply = outcome.as_deref().expect("budget close should still reply");
        assert!(reply.contains("已查清轮次上限在 rig_loop.rs 里"), "{reply}");
        assert_ne!(reply, SESSION_BUDGET_FALLBACK);
        for banned in ["rumi_task", "预算", "卡", "任务"] {
            assert!(!reply.contains(banned), "{banned} in {reply}");
        }
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 超限收口走一次短推理：把用户问题和本轮进展交给模型，回用户一句人话。
    #[tokio::test]
    async fn chat_budget_closes_with_a_short_reasoned_reply() {
        let data = std::env::temp_dir().join(format!(
            "rumi-chat-budget-short-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let short_bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&short_bodies);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let seen = Arc::clone(&seen);
                async move {
                    let body = String::from_utf8_lossy(&body).into_owned();
                    if !body.contains("\"stream\":true") {
                        seen.lock().unwrap().push(body);
                        let reply = json!({"id":"fixture","object":"chat.completion","created":1,"model":"mock",
                            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
                            "content":"已经查清轮次上限的位置，剩下的我接着做完。"}}]});
                        return axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(reply.to_string()))
                            .unwrap();
                    }
                    let choice = answer_with_tool(
                        "已查清轮次上限在 rig_loop.rs 里",
                        "rumi_task",
                        json!({"action": "list"}),
                    );
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.prompt = "keep going until the session budget closes the turn".into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(30), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("chat budget short reply replay timed out");
        server.abort();

        let reply = outcome
            .as_deref()
            .expect("short reply should close the turn");
        assert_eq!(reply, "已经查清轮次上限的位置，剩下的我接着做完。");
        let bodies = short_bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("已查清轮次上限在 rig_loop.rs 里"),
            "{}",
            bodies[0]
        );
        assert!(
            bodies[0].contains("keep going until the session budget closes the turn"),
            "{}",
            bodies[0]
        );
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn chat_budget_does_not_create_a_background_task() {
        let data = std::env::temp_dir().join(format!(
            "rumi-chat-budget-handoff-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let index = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&index);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let served = Arc::clone(&served);
                async move {
                    let raw = String::from_utf8_lossy(&body);
                    if !raw.contains("\"stream\":true") {
                        if raw.contains("判首轮去向") {
                            return axum::response::Response::builder()
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(json!({"id":"fixture","object":"chat.completion","created":1,"model":"mock",
                                    "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":
                                    r#"{"route":"inline","intent":"investigate","authorization":"read_only","scope":"read_only","capability":"read_evidence","confidence":90,"needs_clarification":false,"reason":"只读查证"}"#}}]}).to_string()))
                                .unwrap();
                        }
                        return axum::response::Response::builder()
                            .status(500)
                            .body(axum::body::Body::from("fixture short reply failure"))
                            .unwrap();
                    }
                    let round = served.fetch_add(1, Ordering::Relaxed);
                    let choice = if round < SESSION_MAX_TURNS {
                        tool_call("rumi_cron", json!({"action":"list"}))
                    } else {
                        answer("fixture should not reach this round")
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let prompt = "把这件事从头到尾查清楚并修好";
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create {
                text, from, origin, agent_driver, ..
            } = &request
            {
                *seen.lock().unwrap() = Some((
                    text.clone(),
                    from.clone(),
                    origin.session.clone(),
                    origin.anchor_job.clone(),
                    agent_driver.clone(),
                ));
            }
            Ok(json!({
                "phase": "created",
                "task_id": "card-auto-1",
                "runner": "rumi"
            }))
        }));
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.prompt = prompt.into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        opts.history_key = "room".into();
        opts.source_job_id = Some("job-1".into());
        opts.asker = "u1".into();
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(30), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("chat budget handoff replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        server.abort();

        let reply = outcome.as_deref().expect("budget close should reply");
        assert!(!reply.contains("card-auto-1"), "{reply}");
        assert!(!reply.contains("预算") && !reply.contains("rumi_task"), "{reply}");
        assert!(!reply.contains("任务") && !reply.contains("卡") && !reply.contains("后台"), "{reply}");
        assert_eq!(
            reply,
            session_budget_message(Some("已管理定时 list"), false, "把这件事从头到尾查清楚并修好")
        );
        let captured = captured.lock().unwrap().clone();
        assert!(captured.is_none(), "预算耗尽不应自动建卡：{captured:?}");
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 首轮路由：会话第一轮判成建卡就这一轮建卡并回执，不进对话循环、不等到预算上限。
    #[tokio::test]
    async fn session_first_round_hands_a_code_change_to_a_card_without_entering_the_loop() {
        let fixture = session_route_fixture(
            r#"{"route":"handoff","intent":"modify_work","authorization":"authorized_change","scope":"repository_change","capability":"external_coding_agent","driver":"dsh","confidence":95,"needs_clarification":false,"reason":"用户要求修改仓库代码"}"#,
            Some("好的，我接着把导出改成 CSV，完成后把结果送到这里。"),
        )
        .await;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create {
                text, from, origin, agent_driver, ..
            } = &request
            {
                *seen.lock().unwrap() = Some((
                    text.clone(),
                    from.clone(),
                    origin.session.clone(),
                    origin.anchor_job.clone(),
                    agent_driver.clone(),
                ));
            }
            Ok(json!({"phase":"created","task_id":"card-route-1","runner":"rumi"}))
        }));
        let opts = session_route_opts("帮我改一下导出，改成 CSV");
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("session route replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();

        let reply = outcome.as_deref().expect("routed handoff should succeed");
        assert_eq!(reply, "好的，我接着把导出改成 CSV，完成后把结果送到这里。");
        let bodies = fixture.bodies.lock().unwrap().clone();
        assert!(
            bodies.iter().any(|body| body.contains("帮我改一下导出，改成 CSV")
                && body.contains("刚接过去")),
            "接手回执应按用户这句话生成：{bodies:?}"
        );
        let captured = captured.lock().unwrap().clone().expect("create request");
        assert_eq!(
            captured,
            (
                opts.prompt.clone(),
                "u1".into(),
                "room".into(),
                "job-1".into(),
                Some(rumi_core::protocol::AgentDriverSpec { name: "dsh".into(), cwd: String::new() }),
            )
        );
        // 进不了对话循环：一条流式请求都没有，只有首轮分类那一次。
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[0].contains("在办卡"), "{}", bodies[0]);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    #[tokio::test]
    async fn coding_change_cannot_fall_through_inline_to_rumi_loop() {
        let fixture = session_route_fixture(
            r#"{"route":"inline","intent":"modify_work","authorization":"authorized_change","scope":"repository_change","capability":"external_coding_agent","confidence":94,"needs_clarification":false,"reason":"用户要求改代码和测试"}"#,
            Some("不该进这里"),
        )
        .await;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create { agent_driver, .. } = request {
                *seen.lock().unwrap() = agent_driver;
            }
            Ok(json!({"phase":"created","task_id":"card-coding","runner":"rumi"}))
        }));
        let opts = session_route_opts("把账本测试补完并合入");
        let (tx, _events) = mpsc::channel(32);
        let (_stop, mut stop) = watch::channel(false);
        let result = run(&opts, &tx, &mut stop, &fixture.config).await.unwrap();
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();
        assert!(!result.is_empty());
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0, "编码任务不能进入 Rumi 工具循环");
        assert_eq!(
            captured.lock().unwrap().as_ref().map(|spec: &rumi_core::protocol::AgentDriverSpec| spec.name.as_str()),
            Some("dsh"),
        );
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    #[tokio::test]
    async fn explicit_copilot_request_is_not_replaced_by_dsh() {
        let fixture = session_route_fixture(
            r#"{"route":"handoff","intent":"modify_work","authorization":"authorized_change","scope":"repository_change","capability":"external_coding_agent","driver":"copilot","confidence":98,"needs_clarification":false,"reason":"用户明确点名 Copilot"}"#,
            Some("已交给 Copilot"),
        )
        .await;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock().lock().await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create { agent_driver, .. } = request {
                *seen.lock().unwrap() = agent_driver;
            }
            Ok(json!({"phase":"created","task_id":"card-copilot","runner":"rumi"}))
        }));
        let opts = session_route_opts("让 Copilot 修这次编译警告并提交");
        let (tx, _events) = mpsc::channel(32);
        let (_stop, mut stop) = watch::channel(false);
        let _ = run(&opts, &tx, &mut stop, &fixture.config).await.unwrap();
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();
        assert_eq!(
            captured.lock().unwrap().as_ref().map(|spec: &rumi_core::protocol::AgentDriverSpec| spec.name.as_str()),
            Some("copilot"),
        );
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    #[tokio::test]
    async fn invalid_route_asks_before_entering_model_loop() {
        let fixture = session_route_fixture(r#"{"route":"inline","confidence":30}"#, Some("不该进这里")).await;
        let opts = session_route_opts("给我处理一下");
        let (tx, _events) = mpsc::channel(16);
        let (_stop, mut stop) = watch::channel(false);
        let reply = run(&opts, &tx, &mut stop, &fixture.config).await.unwrap();
        fixture.shutdown();
        assert!(reply.contains("归类清楚") || reply.contains("实际修改"), "{reply}");
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 纯寒暄直达：只调一次路由模型，不进主模型循环、不准备工具/历史。
    #[tokio::test]
    async fn social_turn_direct_reply_skips_main_model_loop() {
        let fixture = session_route_fixture(
            r#"{"route":"reply","intent":"answer","authorization":"discussion_only","scope":"none","capability":"chat","history_need":"none","direct_reply":"在，你说。","confidence":96,"needs_clarification":false,"reason":"纯寒暄","driver":null}"#,
            Some("不该进入主模型"),
        )
        .await;
        let opts = session_route_opts("hey");
        let (tx, mut events) = mpsc::channel(32);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("direct reply timed out");
        fixture.shutdown();
        assert_eq!(outcome.as_deref(), Ok("在，你说。"));
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0, "直达不应进入主模型 Rig loop");
        let bodies = fixture.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "只应有路由一次请求，实际：{bodies:?}");
        assert!(bodies[0].contains("判首轮去向") && !bodies[0].contains("\"stream\":true"), "{}", bodies[0]);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(event, Ev::Replace(text) if text == "在，你说。")));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 首轮路由：普通问句判成就地办完，照常答、不建卡，分类过程不外露。
    #[tokio::test]
    async fn session_first_round_answers_a_plain_question_without_creating_a_card() {
        let fixture = session_route_fixture(
            r#"{"route":"inline","intent":"investigate","authorization":"read_only","scope":"read_only","capability":"read_evidence","confidence":90,"needs_clarification":false,"reason":"当前句可只读查证"}"#,
            Some("导出逻辑在 src/export.rs 里。"),
        )
        .await;
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&asked);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            seen.lock().unwrap().push(request_kind(&request).to_string());
            Ok(json!({"phase":"created","task_id":"card-should-not-exist","runner":"rumi"}))
        }));
        let opts = session_route_opts("导出逻辑在哪个文件里？");
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("session route replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();

        assert_eq!(outcome.as_deref(), Ok("导出逻辑在 src/export.rs 里。"));
        assert!(asked.lock().unwrap().is_empty(), "普通问句不该建卡");
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 1);
        let bodies = fixture.bodies.lock().unwrap().clone();
        // 开场末尾补了本轮去向；用户看得到的回话里没有分类过程。
        assert!(bodies.iter().any(|body| body.contains("本轮：只读查证")), "{bodies:?}");
        let answer = outcome.unwrap();
        assert!(!answer.contains("本轮：只读查证") && !answer.contains("route"));
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == &answer)));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 首轮路由：已有在办卡的续办走续办到那张卡，不新建第二张。
    #[tokio::test]
    async fn session_first_round_continues_the_open_card_instead_of_a_second_card() {
        let fixture = session_route_fixture(
            r#"{"route":"handoff","intent":"continue_work","authorization":"authorized_change","scope":"repository_change","capability":"external_coding_agent","continue":"card-open-1","confidence":96,"needs_clarification":false,"reason":"续办已有编码卡"}"#,
            Some("好，我接着把原来那件改完，完成后把结果送回来。"),
        )
        .await;
        let record = crate::ledger::task::TaskRecord {
            id: "card-open-1".into(),
            title: "导出改成 CSV".into(),
            goal: "改完导出".into(),
            status: crate::ledger::task::TaskStatus::Doing,
            ..Default::default()
        };
        crate::ledger::task::save(&fixture.data, &record).unwrap();
        crate::set_data(fixture.data.clone());

        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&asked);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            let name = request_kind(&request);
            if name == "continue" {
                if let crate::agent::tools::task::TaskToolRequest::Continue { task_id, .. } = &request {
                    seen.lock().unwrap().push(format!("continue:{task_id}"));
                }
            } else {
                seen.lock().unwrap().push(name.to_string());
            }
            Ok(json!({"phase":"continued","task_id":"card-open-1","runner":"rumi"}))
        }));
        let opts = session_route_opts("接着把那张卡剩下的改完");
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("session route replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();

        assert_eq!(
            outcome.as_deref(),
            Ok("好，我接着把原来那件改完，完成后把结果送回来。")
        );
        assert_eq!(*asked.lock().unwrap(), vec!["continue:card-open-1".to_string()]);
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == "好，我接着把原来那件改完，完成后把结果送回来。")));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 中途出口：会话轮里点了会话线没授权的工具，当轮建卡交接，不等轮次／时间上限。
    #[tokio::test]
    async fn session_mid_turn_permission_denial_hands_off_immediately() {
        let fixture = session_route_fixture(
            r#"{"route":"inline","intent":"investigate","authorization":"read_only","scope":"read_only","capability":"read_evidence","confidence":90,"needs_clarification":false,"reason":"当前句可只读查证"}"#,
            Some("好，我现在就把导出这处改掉，完成后把结果送到这里。"),
        )
        .await;
        fixture
            .tools
            .lock()
            .unwrap()
            .push(tool_call("edit", json!({"path": "src/export.rs"})));
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create { text, .. } = &request {
                *seen.lock().unwrap() = Some(text.clone());
            }
            Ok(json!({"phase":"created","task_id":"card-denied-1","runner":"rumi"}))
        }));
        let opts = session_route_opts("看一下这个仓库的导出怎么写的，顺手改了");
        let (tx, _events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("session route replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        fixture.shutdown();

        assert_eq!(
            outcome.as_deref(),
            Ok("好，我现在就把导出这处改掉，完成后把结果送到这里。")
        );
        assert_eq!(*captured.lock().unwrap(), Some(opts.prompt.clone()));
        // 只跑了一轮（那次被拒的工具调用），没接着空转。
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 1);
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 保底仍在：路由判成就地办完，跑满 20 轮预算照旧收口转后台，回话走一次短推理。
    #[tokio::test]
    async fn session_budget_fallback_still_closes_a_turn_routed_inline() {
        let fixture = session_route_fixture(
            r#"{"route":"inline","intent":"investigate","authorization":"read_only","scope":"read_only","capability":"read_evidence","confidence":90,"needs_clarification":false,"reason":"当前句可只读查证"}"#,
            Some("查清了导出在 src/export.rs。"),
        )
        .await;
        for _ in 0..SESSION_MAX_TURNS {
            fixture
                .tools
                .lock()
                .unwrap()
                .push(tool_call(
                    "rumi_cron",
                    json!({"action":"run","id":"cron-test"}),
                ));
        }
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::cron::install_hub_dispatch(Arc::new(|_| {
            Ok(json!({"phase":"controlled","status":"ok"}))
        }));
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create { text, origin, .. } = &request {
                *seen.lock().unwrap() = Some((text.clone(), origin.anchor_job.clone()));
            }
            Ok(json!({"phase":"created","task_id":"card-budget-1","runner":"rumi"}))
        }));
        let opts = session_route_opts("把导出相关的都查清楚，查不完就接着查");
        let (tx, _events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("session budget replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        crate::agent::tools::cron::clear_hub_dispatch();
        fixture.shutdown();

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), SESSION_MAX_TURNS);
        assert_eq!(
            captured.lock().unwrap().clone(),
            Some((opts.prompt.clone(), "job-1".to_string()))
        );
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 问答路由（reply）即使模型在轮内误调了会写入的工具，跑满预算也只收口回话，不自动建卡。
    #[tokio::test]
    async fn reply_route_never_auto_hands_off_on_budget() {
        let fixture = session_route_fixture(r#"{"route":"reply","intent":"answer","authorization":"discussion_only","scope":"none","capability":"chat","confidence":95,"needs_clarification":false,"reason":"普通回答"}"#, Some("查完了，结论如下。")).await;
        for _ in 0..SESSION_MAX_TURNS {
            fixture
                .tools
                .lock()
                .unwrap()
                .push(tool_call("rumi_cron", json!({"action":"run","id":"cron-test"})));
        }
        let captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::cron::install_hub_dispatch(Arc::new(|_| {
            Ok(json!({"phase":"controlled","status":"ok"}))
        }));
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            seen.lock().unwrap().push(request_kind(&request).to_string());
            Ok(json!({"phase":"created","task_id":"card-should-not-exist","runner":"rumi"}))
        }));
        let opts = session_route_opts("只回答这个指标现在是多少，不要改成待办");
        let (tx, _events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run(&opts, &tx, &mut stop, &fixture.config),
        )
        .await
        .expect("reply budget replay timed out");
        crate::agent::tools::task::clear_hub_dispatch();
        crate::agent::tools::cron::clear_hub_dispatch();
        fixture.shutdown();

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), SESSION_MAX_TURNS);
        assert!(captured.lock().unwrap().is_empty(), "reply 路由不得因超限建卡");
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    struct SessionRouteFixture {
        data: PathBuf,
        config: crate::agent::model_gateway::ChatConfig,
        rounds: Arc<AtomicUsize>,
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
        tools: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        server: tokio::task::JoinHandle<Result<(), std::io::Error>>,
    }

    impl SessionRouteFixture {
        fn shutdown(&self) {
            self.server.abort();
        }
    }

    /// 会话线首轮路由的夹具：非流式请求回首轮分类 JSON，流式请求按剧本回工具调用或正文。
    async fn session_route_fixture(route: &str, final_answer: Option<&str>) -> SessionRouteFixture {
        let data = std::env::temp_dir().join(format!(
            "rumi-session-route-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let rounds = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tools = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let served = Arc::clone(&rounds);
        let recorded = Arc::clone(&bodies);
        let script = Arc::clone(&tools);
        let route = route.to_string();
        let text = final_answer.unwrap_or("这一轮不进对话循环。").to_string();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let served = Arc::clone(&served);
                let recorded = Arc::clone(&recorded);
                let script = Arc::clone(&script);
                let route = route.clone();
                let text = text.clone();
                async move {
                    let body = String::from_utf8_lossy(&body).to_string();
                    recorded.lock().unwrap().push(body.clone());
                    if !body.contains("\"stream\":true") {
                        let content = if body.contains("判首轮去向") { route.clone() } else { text.clone() };
                        return axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({"id":"fixture","object":"chat.completion","created":1,"model":"mock",
                                    "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":content}}]})
                                    .to_string(),
                            ))
                            .unwrap();
                    }
                    served.fetch_add(1, Ordering::Relaxed);
                    let choice = {
                        let mut queue = script.lock().unwrap();
                        if queue.is_empty() {
                            answer(&text)
                        } else {
                            queue.remove(0)
                        }
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config = serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        SessionRouteFixture { data, config, rounds, bodies, tools, server }
    }

    fn request_kind(request: &crate::agent::tools::task::TaskToolRequest) -> &'static str {
        match request {
            crate::agent::tools::task::TaskToolRequest::Create { .. } => "create",
            crate::agent::tools::task::TaskToolRequest::Continue { .. } => "continue",
            _ => "other",
        }
    }

    fn session_route_opts(prompt: &str) -> Opts {
        let mut opts = Opts::for_test();
        opts.kind = "chat".into();
        opts.prompt = prompt.into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        opts.history_key = "room".into();
        opts.source_job_id = Some("job-1".into());
        opts.asker = "u1".into();
        opts
    }

    #[tokio::test]
    async fn malformed_tool_arguments_stop_after_rig_native_consecutive_limit() {
        let data = std::env::temp_dir().join(format!(
            "rumi-malformed-limit-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |_body: axum::body::Bytes| {
                counter.fetch_add(1, Ordering::Relaxed);
                async move {
                    // Valid JSON, but not a JSON object: Rig answers it with a
                    // synthetic correction and counts it as a malformed turn.
                    let choice = tool_call("read", json!([1, 2]));
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "task".into();
        opts.prompt = "keep sending malformed tool arguments".into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        let (tx, _events) = mpsc::channel(128);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(5), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("Rig must stop the malformed loop by itself");
        server.abort();
        let error = outcome.expect_err("fifth consecutive malformed turn must fail");
        assert_eq!(
            requests.load(Ordering::Relaxed),
            RIG_MAX_CONSECUTIVE_MALFORMED_TURNS + 1
        );
        assert!(error.contains("not a JSON object"), "{error}");
        assert!(error.contains("5 consecutive turns"), "{error}");
        std::fs::remove_dir_all(data).unwrap();
    }

    fn answer(text: &str) -> serde_json::Value {
        json!({"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text}})
    }

    fn tool_call(name: &str, args: serde_json::Value) -> serde_json::Value {
        json!({"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","tool_calls":[
            {"id":"fixture-call","type":"function","function":{"name":name,"arguments":args.to_string()}}
        ]}})
    }

    fn answer_with_tool(text: &str, name: &str, args: serde_json::Value) -> serde_json::Value {
        json!({"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":text,"tool_calls":[
            {"id":"fixture-call","type":"function","function":{"name":name,"arguments":args.to_string()}}
        ]}})
    }

    /// 把脚本里的一条完整 choice 拆成 OpenAI 流式 chunk（SSE），
    /// 让干跑测试走与生产一致的流式驱动。
    fn sse_reply(choice: &serde_json::Value) -> String {
        let mut out = String::new();
        let mut push = |delta: serde_json::Value, finish: serde_json::Value| {
            out.push_str(&format!(
                "data: {}\n\n",
                json!({
                    "id":"fixture","object":"chat.completion.chunk","created":1,"model":"mock",
                    "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
                })
            ));
        };
        let msg = &choice["message"];
        let mut first = json!({"role":"assistant"});
        if let Some(content) = msg["content"].as_str() {
            first["content"] = json!(content);
        }
        if let Some(calls) = msg["tool_calls"].as_array() {
            first["tool_calls"] = json!(calls
                .iter()
                .enumerate()
                .map(|(i, call)| json!({
                    "index": i,
                    "id": call["id"],
                    "type": "function",
                    "function": {
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    }
                }))
                .collect::<Vec<_>>());
        }
        push(first, json!(null));
        push(json!({}), choice["finish_reason"].clone());
        out.push_str("data: [DONE]\n\n");
        out
    }

    /// 流式驱动把推理 delta 实时吐成思考状态「正在思考中」，
    /// 不必等整轮模型调用结束。
    #[tokio::test]
    async fn streaming_reasoning_reaches_the_session_before_the_final_answer() {
        let data = std::env::temp_dir().join(format!(
            "rumi-stream-reasoning-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                let chunk = |delta: serde_json::Value, finish: serde_json::Value| {
                    format!(
                        "data: {}\n\n",
                        json!({
                            "id":"fixture","object":"chat.completion.chunk","created":1,"model":"mock",
                            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
                        })
                    )
                };
                let body = format!(
                    "{}{}{}{}data: [DONE]\n\n",
                    chunk(json!({"role":"assistant","reasoning_content":"先核对任务书"}), json!(null)),
                    chunk(json!({"reasoning_content":"，再决定要不要建卡"}), json!(null)),
                    chunk(json!({"content":"完成"}), json!(null)),
                    chunk(json!({}), json!("stop")),
                );
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config: ChatConfig =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.prompt = "看看这份任务书".into();
        opts.source_role = "hub".into();
        opts.allow_tools = false;
        let (tx, mut events) = mpsc::channel(128);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(Duration::from_secs(5), run(&opts, &tx, &mut stop, &config))
            .await
            .expect("stream timed out");
        server.abort();
        assert_eq!(outcome.as_deref().ok(), Some("完成"));
        let thinking: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                Ev::Status(text) if text == "正在思考中" => Some(text),
                _ => None,
            })
            .collect();
        assert!(!thinking.is_empty(), "推理 delta 应实时吐成思考状态");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn successful_handoff_records_create_evidence_and_stops_before_another_model_request() {
        assert_handoff_batch(None, false).await;
    }

    #[tokio::test]
    async fn handoff_includes_every_new_card_in_the_batch() {
        assert_handoff_batch(Some(("created", "card-2")), false).await;
    }

    #[tokio::test]
    async fn handoff_does_not_hide_a_failed_sibling_tool_call() {
        assert_handoff_batch(Some(("fail", "fixture create rejected")), false).await;
    }

    #[tokio::test]
    async fn handoff_does_not_hide_reuse_of_an_existing_card() {
        assert_handoff_batch(Some(("duplicate", "existing-card")), false).await;
    }

    #[tokio::test]
    async fn awaited_create_also_yields_the_session_lane() {
        // 会话轮建卡即让位：await_result 不再把对话轮留在 lane 里等结果。
        assert_handoff_batch(Some(("wait", "actual-delivery")), false).await;
    }

    #[tokio::test]
    async fn handoff_does_not_treat_a_read_result_as_a_create_receipt() {
        assert_handoff_batch(Some(("show", "read-card")), false).await;
    }

    #[tokio::test]
    async fn oversized_tool_output_reaches_the_model_without_pagination() {
        let text = format!("{}尾", "x".repeat(1_000_001));
        assert_handoff_batch(Some(("large", &text)), false).await;
    }

    #[tokio::test]
    async fn handoff_does_not_drop_a_followup_arriving_during_create() {
        assert_handoff_batch(None, true).await;
    }

    async fn assert_handoff_batch(sibling: Option<(&str, &str)>, followup: bool) {
        let job = "rig-handoff-followup";
        let followup_text = "Please summarize the task you just created.";
        let _inbox_guard = TurnInboxGuard(followup.then_some(job));
        let second_create = sibling.is_some_and(|(mode, _)| mode == "created");
        let waited_create = sibling.is_some_and(|(mode, _)| mode == "wait");
        let large_output = sibling
            .filter(|(mode, _)| *mode == "large")
            .map(|(_, output)| Arc::<str>::from(output));
        let sibling = sibling.map(|(mode, result)| (mode.to_owned(), result.to_owned()));
        // 建卡（含 await_result 的卡）一律让位；只有需要模型回话的兄弟调用/追问才多跑一轮。
        let yields = second_create || waited_create;
        let needs_reply = followup || (sibling.is_some() && !yields);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let round = count.fetch_add(1, Ordering::Relaxed);
                let sibling = sibling.clone();
                async move {
                    let (reason, message) = if round == 0 {
                        let mut tools = vec![json!({"id":"dispatch","type":"function",
                            "function":{"name":"rumi_task","arguments":r#"{"action":" CREATE ","handoff":true}"#}})];
                        if let Some((mode, _)) = &sibling {
                            tools.push(json!({"id":"other","type":"function",
                                "function":{"name":"rumi_task","arguments":json!({
                                    "action":if mode == "show" { "show" } else { "create" },
                                    "text":mode,"await_result":mode == "wait"
                                }).to_string()}}));
                        }
                        ("tool_calls", json!({"role":"assistant","tool_calls":tools}))
                    } else {
                        let tool_results = request["messages"].to_string();
                        if let Some((_, result)) = sibling {
                            assert!(tool_results.contains(&result));
                        }
                        if followup {
                            assert!(tool_results.contains(followup_text));
                        }
                        assert!(tool_results.contains("card-1"));
                        ("stop", json!({"role":"assistant","content":"both results accounted for"}))
                    };
                    axum::Json(json!({
                        "id":"fixture","object":"chat.completion","created":1,"model":"mock",
                        "choices":[{"index":0,"finish_reason":reason,"message":message}]
                    }))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let model = rumi_runtime::model::agent_model(&rumi_runtime::model::ModelEndpoint::new(
            url, "mock-key", "mock",
        ));
        let tool = DynamicTool::new(
            ToolName::new("rumi_task").unwrap(),
            "fixture",
            json!({"type":"object"}),
            move |args| {
                let large_output = large_output.clone();
                Box::pin(async move {
                    if followup {
                        super::super::followup::push(job, "question-1", followup_text);
                    }
                    if args["text"] == "fail" {
                        return Err(rig_core::tool::ToolExecutionError::other(
                            "fixture create rejected",
                        ));
                    }
                    if args["text"] == "large" {
                        return Ok(rig_core::tool::ToolOutput::text(
                            large_output.as_deref().unwrap(),
                        ));
                    }
                    let result = match args["text"].as_str() {
                        Some("created") => r#"{"phase":"created","task_id":"card-2"}"#,
                        Some("duplicate") => r#"{"phase":"duplicate","task_id":"existing-card"}"#,
                        Some("show") => r#"{"phase":"created","task_id":"read-card"}"#,
                        Some("wait") => {
                            r#"{"phase":"created","task_id":"card-2","observation":{"delivery_result":"actual-delivery"}}"#
                        }
                        _ => r#"{"phase":"created","task_id":"card-1"}"#,
                    };
                    Ok(rig_core::tool::ToolOutput::text(result))
                })
            },
        );
        let (tx, mut rx) = mpsc::channel(64);
        let batch = Arc::new(std::sync::Mutex::new(
            super::super::rig_hook::HandoffBatch::default(),
        ));
        let agent = AgentBuilder::new(model)
            .dynamic_tools(vec![tool])
            .add_hook(InboxHook::new(
                Arc::new(RigInbox::for_job(followup.then(|| job.into()))),
                tx.clone(),
                Some(batch.clone()),
            ))
            .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
                tx,
                Some(batch.clone()),
                false,
                None,
            ))
            .build();
        let result = agent.prompt("dispatch once").max_turns(2).await;
        server.abort();
        if needs_reply {
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(calls.load(Ordering::Relaxed), 2);
        } else {
            let Err(error) = result else {
                panic!("handoff did not stop Rig");
            };
            assert_eq!(local_session_stop(&error), Some(SessionStop::Handoff));
            let expected = if yields {
                vec!["card-1", "card-2"]
            } else {
                vec!["card-1"]
            };
            assert_eq!(batch.lock().unwrap().ids, expected);
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
        let created: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                Ev::ToolEvent { action, target, result }
                    if action == "管理任务" && result.starts_with("完成") =>
                {
                    target.strip_prefix("create ").map(str::to_owned)
                }
                _ => None,
            })
            .collect();
        assert!(created.iter().any(|id| id == "card-1"));
        assert!(!created.iter().any(|id| id == "read-card"));
    }


    fn temp_notes(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rumi-rigloop-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn write_rule(notes: &std::path::Path, name: &str, heading: &str) {
        let body = format!("---\nsummary: {heading}\n---\n## 1 {heading}\n\n判据一句话。\n");
        std::fs::write(notes.join(name), body).expect("写规则笔记");
    }

    /// 开场顺序固定：人格句 → duty 正文 → 规则块；规则块按 job 的执行器 scope 收窄。
    #[test]
    fn preamble_puts_duty_first_and_narrows_rules_by_scope() {
        let notes = temp_notes("preamble");
        write_rule(&notes, "Rule-Workerone-改代码.md", "worktrees 改代码");
        write_rule(&notes, "Rule-Runner-回报.md", "回报格式");
        let config = ChatConfig::default();
        let text = compose_prompt(
            &notes,
            &config,
            "duty 正文：代码执行器",
            "workerone",
            "rumi",
        );
        assert!(text.starts_with(PREAMBLE_LINE), "首条仍是人格句");
        let duty_at = text.find("duty 正文：代码执行器").expect("duty 进开场");
        let code_worker_at = text.find("worktrees 改代码").expect("本执行器的规则进开场");
        assert!(duty_at < code_worker_at, "顺序 duty → 规则块");
        assert!(
            !text.contains("回报格式"),
            "别的执行器的规则不进这张卡的开场：{text}"
        );
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// duty 取值：job 带过来的 → 内嵌仓库口径；盘上短稿不再盖住。
    #[test]
    fn duty_body_prefers_job_then_embedded_over_disk() {
        let data = temp_notes("duty-body");
        let mut opts = crate::agent::llm::Opts::for_test();
        assert_eq!(
            duty_body_in(Some(&data), &opts),
            crate::prompts::duty::EMBEDDED_RUMI_DUTY.trim(),
            "无 job duty 时走内嵌"
        );
        std::fs::create_dir_all(data.join("executors/rumi")).expect("建 duty 目录");
        std::fs::write(data.join("executors/rumi/duty.md"), "# rumi\n盘上人格\n").expect("写 duty");
        assert_eq!(
            duty_body_in(Some(&data), &opts),
            crate::prompts::duty::EMBEDDED_RUMI_DUTY.trim(),
            "盘上短稿不再盖住内嵌口径"
        );
        opts.duty = "job 带来的 duty".into();
        assert_eq!(duty_body_in(Some(&data), &opts), "job 带来的 duty");
        opts.duty.clear();
        opts.runner = "*/test-device/workerone".into();
        assert!(duty_body_in(Some(&data), &opts).is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn empty_scope_uses_executor_unless_runtime_overrides_it() {
        let notes = temp_notes("scope-empty");
        write_rule(&notes, "Rule-Workerone-改代码.md", "worktrees 改代码");
        write_rule(&notes, "Rule-Runner-回报.md", "回报格式");
        write_rule(&notes, "Rule-未分类.md", "未分类正文");
        let executor = crate::prompts::system::executor_scope("*/test-device/workerone");
        let config = ChatConfig::default();
        let native = compose_prompt(&notes, &config, "duty 正文", "", &executor);
        assert!(native.contains("worktrees 改代码"));
        assert!(!native.contains("回报格式"));
        assert!(!native.contains("未分类正文"));

        let config = ChatConfig {
            rule_notes_scope: "runner".into(),
            ..config
        };
        let fallback = compose_prompt(&notes, &config, "duty 正文", "", &executor);
        assert!(fallback.contains("回报格式"));
        assert!(!fallback.contains("worktrees 改代码"));
        let explicit = compose_prompt(&notes, &config, "duty 正文", "workerone", &executor);
        assert!(explicit.contains("worktrees 改代码"));
        assert!(!explicit.contains("回报格式"));
        let _ = std::fs::remove_dir_all(&notes);
    }

    /// 任务线默认硬上限 128 轮；会话线 20 轮 / 300 秒预算未动。
    #[test]
    fn task_turn_limit_defaults_to_128_and_session_budget_is_unchanged() {
        assert_eq!(RIG_MAX_TURNS, 128);
        assert_eq!(session_turn_budget("task"), None);
        assert_eq!(session_turn_budget("cron"), None);
        assert_eq!(
            session_turn_budget("chat"),
            Some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
        );
        assert_eq!(
            session_turn_budget("foreground"),
            Some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
        );
        assert_eq!((SESSION_MAX_TURNS, SESSION_MAX_SECS), (20, 300));
    }

    /// 执行器每轮看得到当前第几轮与还剩多少，最后一轮明确要求交阶段结果。
    #[test]
    fn task_turn_note_reports_current_turn_and_remaining() {
        let first = crate::agent::rig_hook::task_turn_note(1, 3);
        assert!(
            first.contains("第 1/3 轮") && first.contains("还剩 2 轮"),
            "{first}"
        );
        let last = crate::agent::rig_hook::task_turn_note(3, 3);
        assert!(
            last.contains("第 3/3 轮") && last.contains("最后一轮"),
            "{last}"
        );
        assert_eq!(crate::agent::rig_hook::task_turn_note(4, 3), last);
    }

    /// 任务线到小上限不判失败也不冒充完成：走收尾路径交阶段结果，带已到进度与未了结事项。
    #[tokio::test]
    async fn task_kind_closes_at_turn_limit_with_stage_result_and_progress() {
        const CAP: usize = 3;
        const PROGRESS: &str = "已查清轮次上限在 rig_loop.rs 里";
        let data =
            std::env::temp_dir().join(format!("rumi-task-limit-{}", rumi_core::protocol::nid()));
        std::fs::create_dir(&data).unwrap();
        let key = data.join("llm.key");
        std::fs::write(&key, "fixture-key").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&bodies);
        let index = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&index);
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let seen = Arc::clone(&seen);
                let served = Arc::clone(&served);
                async move {
                    let body = String::from_utf8_lossy(&body).into_owned();
                    seen.lock().unwrap().push(body.clone());
                    // 到线收尾短推理走非流式 JSON；这里让它失败，验回落固定文案。
                    if !body.contains("\"stream\":true") {
                        return axum::response::Response::builder()
                            .status(500)
                            .body(axum::body::Body::from("fixture short reply failure"))
                            .unwrap();
                    }
                    let round = served.fetch_add(1, Ordering::Relaxed);
                    let choice = if round < CAP {
                        answer_with_tool(PROGRESS, "rumi_cron", json!({"action":"list"}))
                    } else {
                        answer("fixture should not reach this round")
                    };
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse_reply(&choice)))
                        .unwrap()
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let config =
            serde_json::from_value(json!({"url":url,"model":"mock","key_file":key})).unwrap();
        let mut opts = Opts::for_test();
        opts.kind = "task".into();
        opts.prompt = "keep going until the task turn limit closes the turn".into();
        opts.allow_tools = true;
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            run_with_task_turn_limit(&opts, &tx, &mut stop, &config, CAP),
        )
        .await
        .expect("task turn limit replay timed out");
        server.abort();

        // 到上限是收尾交阶段结果，不是 Err 失败。
        let reply = outcome.expect("task turn limit should close with a stage result");
        assert!(reply.contains("已到轮次上限（3 轮）"), "{reply}");
        assert!(reply.contains(PROGRESS), "{reply}");
        assert!(
            reply.contains("已经做成") && reply.contains("还差什么") && reply.contains("下一步"),
            "{reply}"
        );

        let bodies = bodies.lock().unwrap().clone();
        let stream_bodies: Vec<&String> = bodies
            .iter()
            .filter(|body| body.contains("\"stream\":true"))
            .collect();
        assert_eq!(stream_bodies.len(), CAP);
        assert!(
            stream_bodies[0].contains("第 1/3 轮") && stream_bodies[0].contains("还剩 2 轮"),
            "{}",
            stream_bodies[0]
        );
        assert!(
            stream_bodies[CAP - 1].contains("第 3/3 轮")
                && stream_bodies[CAP - 1].contains("最后一轮"),
            "{}",
            stream_bodies[CAP - 1]
        );
        let final_bodies: Vec<&String> = bodies
            .iter()
            .filter(|body| !body.contains("\"stream\":true"))
            .collect();
        assert_eq!(final_bodies.len(), 1);
        assert!(
            final_bodies[0].contains(PROGRESS) && final_bodies[0].contains("已到轮次上限（3 轮）"),
            "{}",
            final_bodies[0]
        );
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == &reply)));
        std::fs::remove_dir_all(data).unwrap();
    }
}
