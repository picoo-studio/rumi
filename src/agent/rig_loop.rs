use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// 会话轮建卡让位后回给用户的那句：只承接本轮进展与后续去向。
const SESSION_HANDOFF_BATCH_SHORT_SYSTEM: &str =
    "你刚把用户交办的事接过去了，先回用户一句自然的大白话。只说你这一轮真的查到或做到的事\
     和接下来会接着哪里推进，一到两句话；不复述用户的问题；\
     不提任务、卡、编号、预算这类内部说法，不预告要多久。";
/// 让位回执短推理自己的时限：给得出就说进展，给不出就按事实回落。
const SESSION_HANDOFF_BATCH_SHORT_SECS: u64 = 20;
/// 回执短推理不该出现的内部说法；命中即算不可用，回落固定文案。
const SESSION_HANDOFF_BANNED: [&str; 4] = ["rumi_task", "预算", "任务", "卡"];

/// 会话轮（chat／foreground）单次回复的硬上限：模型调用次数或总墙钟时间。
/// 到线不再继续工具循环，直接给出本轮进展与下一步；不按语义猜测、也不自动建卡。
const SESSION_MAX_TURNS: usize = 8;
const SESSION_MAX_SECS: u64 = 60;
const SESSION_BUDGET_FALLBACK: &str =
    "这次先停一下：还没拿到能确认的结果。你可以让我接着查，或把范围说具体一点。";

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

/// 让位回执短推理的输入：用户的问题、本轮真有的进展、后续去向。
/// 系统提示由 Rig 的 preamble 单独传，这里只构造 user 正文。
fn session_handoff_batch_messages(prompt: &str, progress: Option<&str>) -> String {
    let question = crate::clip_head(prompt.trim(), 400);
    let done = progress
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("目前没查到能确认的结果，卡在还没拿到够下结论的事实");
    format!("用户的问题：{question}\n这一轮已经做到的：{done}\n后续：剩下的已经接手继续做，有结果就送到这里。")
}

/// 让位前的短推理：一次短模型调用，把本轮真有的进展与去向说成一句给用户的话。
/// 超时、失败、空话或带内部说法都算给不出来，返回 None 由调用方回落诚实说明。
async fn session_handoff_batch_reply(
    config: &ChatConfig,
    opts: &Opts,
    progress: Option<&str>,
) -> Option<String> {
    let content = session_handoff_batch_messages(&opts.prompt, progress);
    let gateway = OneShotGateway::load(crate::data_dir(), config).ok()?;
    let reply = tokio::time::timeout(
        Duration::from_secs(SESSION_HANDOFF_BATCH_SHORT_SECS),
        gateway.complete_limited(
            config,
            SESSION_HANDOFF_BATCH_SHORT_SYSTEM,
            rig_core::message::Message::user(content),
            4096,
        ),
    )
    .await
    .ok()?
    .ok()?;
    let text = final_text(reply);
    if text.is_empty() || SESSION_HANDOFF_BANNED.iter().any(|word| text.contains(word)) {
        return None;
    }
    warn_reply_style(&text);
    Some(text)
}

/// 会话轮单次回复预算：chat／foreground 同样受约束；任务线使用自己的轮次上限。
fn session_turn_budget(kind: &str) -> Option<(usize, u64)> {
    (Lane::for_turn(kind) == Lane::Session).then_some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
}

/// 到硬上限时的自然回复：不额外调模型，也不出现内部机制词。
fn session_budget_message(progress: Option<&str>) -> String {
    let Some(progress) = progress.map(trim_progress).filter(|text| !text.is_empty()) else {
        return SESSION_BUDGET_FALLBACK.to_string();
    };
    format!(
        "这次先停一下：本轮已做到「{progress}」。还没全部办完的话，你可以让我接着做，或把范围收窄一点。"
    )
}

async fn session_budget_reply(
    tx: &mpsc::Sender<Ev>,
    progress: Option<String>,
) -> Result<String, String> {
    let reply = session_budget_message(progress.as_deref());
    warn_reply_style(&reply);
    let _ = tx.send(Ev::Replace(reply.clone())).await;
    Ok(reply)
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

/// 会话轮点到本线未授权工具时当轮回给用户的提示：写清工具名、拦截原因与可选做法。
/// 不建任务卡，不改账本。
fn session_unauthorized_tool_notice(tool_name: &str) -> String {
    let tool = tool_name.trim();
    let tool = if tool.is_empty() { "这个工具" } else { tool };
    format!(
        "这个操作没有执行：会话当前没有授权使用工具 `{tool}`（`permissions.session.allow` 未放行）。\n\
         你可以：1）把 `{tool}` 加进 `permissions.session.allow` 授权后再让我做一次；\
         2）换个做法，改用已授权的工具，或告诉我这件事该交给谁处理。"
    )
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
    // 任务线硬轮次上限：外层重跑（MCP 激活 / 压缩重试）共用同一份已用轮次。
    let task_turn_cap = (lane == Lane::Task).then_some(task_turn_limit);
    let task_turns_used = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 会话线同样有硬上限：模型调用次数与墙钟时间；重跑共用已用次数和起点。
    let session_budget = session_turn_budget(opts.kind);
    let session_started = Instant::now();
    let session_turns_used = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 会话从 Hub 的 mcp.json 装载；任务没有派发配置时用执行设备自己的 mcp.json。
    let mcp_data: Option<&Path> = opts
        .session_mcp_data
        .as_deref()
        .or_else(|| crate::data_dir());
    let policy = crate::security::perm::load(mcp_data, lane);
    // 会话轮（系统唤醒的回执轮除外）遇到未授权工具时交回外层当轮提示，不建卡。
    let session_denied_to_outer = lane == Lane::Session && !opts.card_wake;
    let shell_timeout = ShellTimeoutSettings::from_config(config);
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let thread_task = crate::agent::task_thread::task_of_key(&history_key).map(str::to_owned);
    // 不再做首轮模型分流：所有会话轮直接进主模型，由工具、权限和完整上下文处理。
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
        async move {
            tokio::task::spawn_blocking(move || match (data.as_deref(), thread_task.as_deref()) {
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
            })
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
        if let Some((limit, max_secs)) = session_budget {
            let timed_out = session_started.elapsed() >= Duration::from_secs(max_secs);
            if timed_out
                || session_turns_used.load(std::sync::atomic::Ordering::Relaxed) >= limit
            {
                return session_budget_reply(tx, turn_progress.latest()).await;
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
        if session_progress {
            preamble.push_str(crate::prompts::runtime::SESSION_PROGRESS);
        }
        preamble.push_str(&prepared_tools.deferred_block);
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
                session_denied_to_outer,
            ));
        if let Some(limit) = task_turn_cap {
            builder = builder.add_hook(crate::agent::rig_hook::TurnBudgetHook::new(
                preamble.clone(),
                Arc::clone(&task_turns_used),
                task_turns_used.load(std::sync::atomic::Ordering::Relaxed),
                limit,
            ));
        }
        if let Some((limit, _)) = session_budget {
            builder = builder.add_hook(crate::agent::rig_hook::SessionTurnBudgetHook::new(
                preamble.clone(),
                Arc::clone(&session_turns_used),
                session_turns_used.load(std::sync::atomic::Ordering::Relaxed),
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
        let max_turns = match (task_turn_cap, session_budget) {
            (Some(limit), _) => limit
                .saturating_sub(task_turns_used.load(std::sync::atomic::Ordering::Relaxed))
                .max(1),
            (None, Some((limit, _))) => limit
                .saturating_sub(session_turns_used.load(std::sync::atomic::Ordering::Relaxed))
                .max(1),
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
            let remaining = Duration::from_secs(max_secs).saturating_sub(session_started.elapsed());
            if remaining.is_zero() {
                return session_budget_reply(tx, turn_progress.latest()).await;
            }
            tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Err(STOPPED.into());
                }
                result = tokio::time::timeout(remaining, drive) => match result {
                    Ok(result) => result,
                    Err(_) => {
                        return session_budget_reply(tx, turn_progress.latest()).await;
                    }
                },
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
                    return session_budget_reply(tx, turn_progress.latest()).await;
                }
                if let Some((limit, _)) = session_budget {
                    if session_turns_used.load(std::sync::atomic::Ordering::Relaxed) >= limit {
                        return session_budget_reply(tx, turn_progress.latest()).await;
                    }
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
                    let receipt = session_handoff_batch_reply(config, opts, progress.as_deref())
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
                // 会话轮里点了本线未授权的工具：当轮告知用户，不建卡。
                if session_denied_to_outer {
                    let denied_here = crate::agent::tools::tool_exists_in_system(tool_name)
                        && !crate::security::perm::load(crate::data_dir(), lane).allow(tool_name);
                    if denied_here {
                        let reply = session_unauthorized_tool_notice(tool_name);
                        warn_reply_style(&reply);
                        let _ = tx.send(Ev::Replace(reply.clone())).await;
                        return Ok(reply);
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
            history_trim_at_tokens: 32_000,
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
    fn handoff_fallback_carries_actual_progress_and_no_internal_terms() {
        let with_progress = handoff_short_fallback("把导出改成 CSV", Some("跑通了相关单测"));
        assert!(with_progress.contains("跑通了相关单测"), "{with_progress}");
        assert!(with_progress.contains("把导出改成 CSV"), "{with_progress}");
        let without_progress = handoff_short_fallback("把导出改成 CSV", None);
        assert!(without_progress.contains("把导出改成 CSV"), "{without_progress}");
        for text in [&with_progress, &without_progress] {
            for banned in ["rumi_task", "预算", "任务", "{id}", "后台"] {
                assert!(!text.contains(banned), "{banned} in {text}");
            }
            // 「卡在」是真人话，不算内部术语；剩下的「卡」才算。
            assert!(!text.replace("卡在", "").contains('卡'), "{text}");
        }
        // 没有用户原话与进展时也不说「已经接手继续处理」这类零信息固定句。
        let bare = handoff_short_fallback("", None);
        assert!(!bare.contains("已经接手继续处理"), "{bare}");
        assert!(bare.contains("没查到") && bare.contains("卡在"), "{bare}");
    }

    #[test]
    fn session_handoff_batch_messages_carry_question_and_progress() {
        let content = session_handoff_batch_messages("帮我看下超限那句回话", Some("查到了 rig_loop.rs"));
        assert!(content.contains("帮我看下超限那句回话"), "{content}");
        assert!(content.contains("查到了 rig_loop.rs"), "{content}");
        assert!(content.contains("剩下的已经接手继续做"), "{content}");
        let local = session_handoff_batch_messages("问一句", None);
        assert!(local.contains("目前没查到能确认的结果"), "{local}");
        assert!(local.contains("卡在"), "{local}");
        assert!(local.contains("剩下的已经接手继续做"), "{local}");
    }

    #[test]
    fn unauthorized_tool_notice_names_tool_reason_and_options() {
        let text = super::session_unauthorized_tool_notice("edit");
        assert!(text.contains("`edit`"), "{text}");
        assert!(text.contains("没有授权"), "{text}");
        assert!(text.contains("permissions.session.allow"), "{text}");
        assert!(text.contains("授权") && text.contains("换个做法"), "{text}");
        for banned in ["任务卡", "轮次", "交接", "收尾", "结案", "回执"] {
            assert!(!text.contains(banned), "{banned} in {text}");
        }
        let blank = super::session_unauthorized_tool_notice("  ");
        assert!(blank.contains("这个工具"), "{blank}");
    }

    /// 会话线（chat / foreground）每次回复有 8 次模型调用硬上限：无限工具循环会被收束，
    /// 直接回本轮真实进展与下一步，不再追加一次短推理或自动建卡。
    #[tokio::test]
    async fn session_turn_budget_stops_runaway_chat_and_foreground() {
        for kind in ["chat", "foreground"] {
            let data = std::env::temp_dir().join(format!(
                "rumi-session-budget-{kind}-{}",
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
            let json_calls = Arc::new(AtomicUsize::new(0));
            let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
            let served = Arc::clone(&rounds);
            let json_served = Arc::clone(&json_calls);
            let seen_bodies = Arc::clone(&bodies);
            let app = axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move |body: axum::body::Bytes| {
                    let served = Arc::clone(&served);
                    let json_served = Arc::clone(&json_served);
                    let seen_bodies = Arc::clone(&seen_bodies);
                    async move {
                        let raw = String::from_utf8_lossy(&body).to_string();
                        if !raw.contains("\"stream\":true") {
                            json_served.fetch_add(1, Ordering::Relaxed);
                            return axum::response::Response::builder()
                                .status(500)
                                .body(axum::body::Body::from(
                                    "session budget must not add a closing model call",
                                ))
                                .unwrap();
                        }
                        seen_bodies.lock().unwrap().push(raw);
                        served.fetch_add(1, Ordering::Relaxed);
                        let choice = tool_call("rumi_cron", json!({"action":"list"}));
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
            let mut opts = chat_test_opts("别停，继续无限查下去");
            opts.kind = kind.into();
            let (tx, mut events) = mpsc::channel(256);
            let (_stop, mut stop) = watch::channel(false);
            let outcome =
                tokio::time::timeout(Duration::from_secs(30), run(&opts, &tx, &mut stop, &config))
                    .await
                    .unwrap_or_else(|_| panic!("{kind} budget replay timed out"));
            server.abort();

            assert_eq!(rounds.load(Ordering::Relaxed), SESSION_MAX_TURNS, "{kind}");
            assert_eq!(json_calls.load(Ordering::Relaxed), 0, "{kind}: 收口不能再调模型");
            let reply = outcome.as_deref().expect("budget close should still reply");
            assert!(reply.contains("已管理定时 list"), "{kind}: {reply}");
            assert!(!reply.contains("别停，继续无限查下去"), "{kind}: {reply}");
            let seen = bodies.lock().unwrap();
            assert_eq!(seen.len(), SESSION_MAX_TURNS, "{kind}");
            assert!(seen.last().unwrap().contains("这是最后一轮"), "{kind}: 缺最后轮收束提示");
            assert!(!seen[0].contains("这是最后一轮"), "{kind}: 首轮不应出现收束提示");
            let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
            assert!(events
                .iter()
                .any(|event| matches!(event, Ev::Replace(text) if text == reply)), "{kind}");
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[test]
    fn session_budget_message_uses_real_progress_without_internal_terms() {
        let with_progress = session_budget_message(Some("已管理定时 list"));
        assert!(with_progress.contains("已管理定时 list"), "{with_progress}");
        assert!(with_progress.contains("这次先停一下"), "{with_progress}");
        let bare = session_budget_message(None);
        assert_eq!(bare, SESSION_BUDGET_FALLBACK);
        for text in [&with_progress, &bare] {
            for banned in ["rumi_task", "预算", "任务", "轮次", "收尾", "卡"] {
                assert!(!text.replace("卡在", "").contains(banned), "{banned} in {text}");
            }
        }
    }

    #[test]
    fn session_turn_note_only_guides_the_final_two_rounds() {
        assert!(crate::agent::rig_hook::session_turn_note(1, SESSION_MAX_TURNS).is_none());
        assert!(crate::agent::rig_hook::session_turn_note(6, SESSION_MAX_TURNS).is_none());
        let penultimate = crate::agent::rig_hook::session_turn_note(7, SESSION_MAX_TURNS).unwrap();
        assert!(penultimate.contains("还剩 1 轮") && penultimate.contains("下一轮直接给用户结果"), "{penultimate}");
        let last = crate::agent::rig_hook::session_turn_note(8, SESSION_MAX_TURNS).unwrap();
        assert!(last.contains("第 8/8 轮") && last.contains("这是最后一轮") && last.contains("不要再调用工具"), "{last}");
        assert_eq!(crate::agent::rig_hook::session_turn_note(9, SESSION_MAX_TURNS), Some(last));
    }

    /// 会话轮点到本线未授权的工具：当轮返回未授权提示，不建卡、不动账本。
    #[tokio::test]
    async fn session_denied_tool_informs_user_without_creating_card() {
        let fixture = chat_fixture("好，我现在就把导出这处改掉，完成后把结果送到这里。").await;
        fixture
            .tools
            .lock()
            .unwrap()
            .push(tool_call("edit", json!({"path": "src/export.rs"})));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            let label = match request {
                crate::agent::tools::task::TaskToolRequest::Create { .. } => "create",
                _ => "other",
            };
            seen.lock().unwrap().push(label);
            Ok(json!({"phase":"created","task_id":"card-should-not-exist","runner":"rumi"}))
        }));
        let opts = chat_test_opts("看一下这个仓库的导出怎么写的，顺手改了");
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

        let reply = outcome.expect("应返回未授权提示");
        assert!(reply.contains("`edit`"), "{reply}");
        assert!(reply.contains("没有授权"), "{reply}");
        assert!(reply.contains("permissions.session.allow"), "{reply}");
        assert!(reply.contains("授权") && reply.contains("换个做法"), "{reply}");
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ev::Replace(text) if text == &reply)),
            "{events:?}"
        );
        // 未授权出口不建卡：不调 rumi_task 建卡入口，账本也没有新增卡。
        assert!(requests.lock().unwrap().is_empty(), "未授权工具不应触发建卡");
        assert!(
            crate::ledger::task::matching(&fixture.data, |_| true).is_empty(),
            "账本不应新增卡"
        );
        assert!(!fixture.data.join("log/task").exists(), "不应写出账本目录");
        // 只跑了一轮（那次被拒的工具调用），没接着空转。
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 1);
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    struct ChatFixture {
        data: PathBuf,
        config: crate::agent::model_gateway::ChatConfig,
        rounds: Arc<AtomicUsize>,
        tools: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        server: tokio::task::JoinHandle<Result<(), std::io::Error>>,
    }

    impl ChatFixture {
        fn shutdown(&self) {
            self.server.abort();
        }
    }

    /// 直接进主模型循环的夹具：流式请求按剧本回工具调用或正文；非流式短回执返回给定正文。
    async fn chat_fixture(final_answer: &str) -> ChatFixture {
        let data = std::env::temp_dir().join(format!(
            "rumi-chat-fast-path-{}",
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
        let tools = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let served = Arc::clone(&rounds);
        let script = Arc::clone(&tools);
        let text = final_answer.to_string();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let served = Arc::clone(&served);
                let script = Arc::clone(&script);
                let text = text.clone();
                async move {
                    let body = String::from_utf8_lossy(&body).to_string();
                    if !body.contains("\"stream\":true") {
                        return axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({"id":"fixture","object":"chat.completion","created":1,"model":"mock",
                                    "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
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
        ChatFixture { data, config, rounds, tools, server }
    }

    fn chat_test_opts(prompt: &str) -> Opts {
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

    /// 任务线默认硬上限 128 轮；会话线单轮 8 次模型调用／60 秒，chat 与 foreground 同样生效。
    #[test]
    fn task_turn_limit_defaults_to_128_and_session_budget_is_bounded() {
        assert_eq!(RIG_MAX_TURNS, 128);
        assert_eq!((SESSION_MAX_TURNS, SESSION_MAX_SECS), (8, 60));
        assert_eq!(session_turn_budget("chat"), Some((8, 60)));
        assert_eq!(session_turn_budget("foreground"), Some((8, 60)));
        assert_eq!(session_turn_budget("task"), None);
        assert_eq!(session_turn_budget("cron"), None);
        assert_eq!(Lane::for_turn("chat"), Lane::Session);
        assert_eq!(Lane::for_turn("foreground"), Lane::Session);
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
