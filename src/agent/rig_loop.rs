use std::cell::OnceCell;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Url;
use rig_agent::completion::PromptError;
use rig_agent::AgentBuilder;
use rig_core::message::AssistantContent;
use rig_core::providers::openai::OpenAIConfig;
use rig_core::tool::DynamicTool;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use super::inbox::TurnInboxGuard;
use super::rig_inbox::{InboxHook, RigInbox};
use crate::agent::llm::{Ev, Opts};
use crate::agent::model_gateway::ChatConfig;
use crate::agent::rig_memory::{
    checkpoint_dir, compact_with_gateway, is_context_overflow, load_checkpoint, load_turns,
    log_memory, plan_context, text_tokens_and_chars, MemorySettings,
};
use crate::agent::shell_timeout::ShellTimeoutSettings;
use crate::presentation::final_text;
use crate::prompts::system::system_prompt;
use crate::security::perm::{Lane, PermissionPolicy};
use rumi_core::protocol::{ExecutionState, STOPPED};

// rig API 强制要求传入 usize；任务线不设硬轮次上限，使用 usize::MAX。
// 任务线另有基于结构化数据的重复失败保护（repeat_guard），不加硬轮次上限。
const RIG_MAX_TURNS: usize = usize::MAX;

/// 交互线（`Lane::Session`，含 `chat` 房间对话与 `foreground`）单轮预算。
///
/// 交互线 job 之间互斥：一轮对话拖多久，后面所有对话都在排队。所以只给交互线加硬预算，
/// 任务线（后台）不受影响。超限时把剩余工作自动转后台继续；收口那句回话走一次短推理，
/// 说本轮真有的进展；短推理给不出可用回话才回落固定文案。
const SESSION_MAX_TURNS: usize = 20;
const SESSION_MAX_SECS: u64 = 300;
const SESSION_BUDGET_FALLBACK: &str =
    "这一轮先到这里；如果还要继续，可以说「转后台继续」，我把剩下的放到后台处理。";
/// 收口短推理自己的时限：给得出就说进展，给不出就回落固定文案。
const SESSION_BUDGET_SHORT_REPLY_SECS: u64 = 20;
/// 收口回话不该出现的内部说法；命中即算不可用，回落固定文案。
const SESSION_BUDGET_BANNED: [&str; 4] = ["rumi_task", "预算", "任务", "卡"];
/// 收口短推理的系统提示：只要一句给用户的话，不要内部说法、不复述问题。
const SESSION_BUDGET_SHORT_SYSTEM: &str =
    "你在跟用户对话，这一轮时间到了，先回用户一句，剩下的接着做。只说你这一轮真的查到或做到的事\
     和接下来要做什么，一到两句话的大白话；不复述用户的问题；\
     不提任务、卡、编号、预算这类内部说法，不预告要多久。";

/// 超限收口的固定文案（短推理不可用时才用）：有本轮进展就先说这一轮做到哪里，
/// 再说后续去向；不出现任务号与内部术语。没进展时退回自然短句，不用固定句式。
fn session_budget_message(progress: Option<&str>, handed_off: bool) -> String {
    let progress = progress
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.trim_end_matches(|c| matches!(c, '。' | '；' | ';' | '.')));
    match (progress, handed_off) {
        (Some(progress), true) => format!(
            "{progress}。剩下的已转到后台继续处理，完成后把结果交到这里。"
        ),
        (Some(progress), false) => format!(
            "{progress}。剩下的还没做完，如果还要继续，可以说「转后台继续」，我把剩下的放到后台处理。"
        ),
        (None, true) => "这一轮先到这里，剩下的事已经接过去了，完成后把结果交到这里。".into(),
        (None, false) => SESSION_BUDGET_FALLBACK.into(),
    }
}

/// 单轮预算只由交互线本身决定，不按具体渠道写死。
fn session_turn_budget(kind: &str) -> Option<(usize, u64)> {
    (Lane::for_turn(kind) == Lane::Session).then_some((SESSION_MAX_TURNS, SESSION_MAX_SECS))
}

/// 短推理也给不出时的兑底回应：不暴露内部信息，也不复述用户问题。
fn user_problem_ack(_opts: &Opts) -> String {
    "好，我看一下".into()
}

/// 收口短推理的输入：用户的问题、本轮真有的进展、剩下的交给谁。
fn session_budget_short_messages(
    prompt: &str,
    progress: Option<&str>,
    handed_off: bool,
) -> serde_json::Value {
    let question = crate::clip_head(prompt.trim(), 400);
    let done = progress
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("这一轮还在看，没有能确认的结论");
    let ending = if handed_off {
        "剩下的已经接手继续做，有结果就送到这里。"
    } else {
        "剩下的还没做完，用户说一声就能接着做。"
    };
    json!([
        {"role": "system", "content": SESSION_BUDGET_SHORT_SYSTEM},
        {
            "role": "user",
            "content": format!(
                "用户的问题：{question}\n这一轮已经做到的：{done}\n后续：{ending}"
            ),
        },
    ])
}

/// 收口前的短推理：一次短模型调用，把本轮真有的进展说成一句给用户的话。
/// 超时、失败、空话或带内部说法都算给不出来，返回 None 由调用方回落固定文案。
async fn session_budget_short_reply(
    config: &ChatConfig,
    opts: &Opts,
    progress: Option<&str>,
    handed_off: bool,
) -> Option<String> {
    let messages = session_budget_short_messages(&opts.prompt, progress, handed_off);
    let reply = tokio::time::timeout(
        Duration::from_secs(SESSION_BUDGET_SHORT_REPLY_SECS),
        super::model_gateway::chat_completion(config, messages),
    )
    .await
    .ok()?
    .ok()?;
    let text = final_text(reply);
    if text.is_empty() || SESSION_BUDGET_BANNED.iter().any(|word| text.contains(word)) {
        return None;
    }
    Some(text)
}

async fn session_budget_reply(
    opts: &Opts,
    config: &ChatConfig,
    allow_handoff: bool,
    tx: &mpsc::Sender<Ev>,
    progress: Option<String>,
) -> Result<String, String> {
    // 先转后台照做，再让一次短推理把这一轮的进展说给用户；给不出才回落固定文案。
    let (handed_off, fallback) =
        session_budget_takeover(opts, allow_handoff, progress.clone()).await;
    let text = session_budget_short_reply(config, opts, progress.as_deref(), handed_off)
        .await
        .unwrap_or(fallback);
    let _ = tx.send(Ev::Replace(text.clone())).await;
    Ok(text)
}

/// 超限收口时自动把当前请求转成后台任务，让任务线接着跑；返回（是否转出去, 兜底文案）。
/// 缺来源会话、未授权或建卡失败时回落自然文案，不向用户暴露内部术语。
async fn session_budget_takeover(
    opts: &Opts,
    allow_handoff: bool,
    progress: Option<String>,
) -> (bool, String) {
    if allow_handoff {
        if let Some(origin) = crate::agent::tools::session_task_origin(
            &opts.history_key,
            opts.source_job_id.as_deref(),
        ) {
            match crate::agent::tools::task::session_handoff_create(
                &opts.prompt,
                &opts.asker,
                &origin,
            )
            .await
            {
                Ok(id) => {
                    // 进展原文里如果恰好出现这个任务号，就不引用它，只用兜底句。
                    let progress = progress.filter(|text| !text.contains(&id));
                    return (true, session_budget_message(progress.as_deref(), true));
                }
                Err(error) => {
                    crate::log_err_here(&format!("交互线超限自动转后台失败：{error}"));
                }
            }
        }
    }
    (false, session_budget_message(progress.as_deref(), false))
}

/// 会话线首轮路由／中途出口的统一出口：判成建卡就这一轮交出去，返回回给用户的一句；
/// 建卡失败只记日志并返回 None，由调用方回落原路，不让路由本身挡回话。
async fn session_route_handoff(
    opts: &Opts,
    origin: &crate::ledger::task::TaskOrigin,
    decision: &super::session_route::Decision,
    open_cards: &[super::session_route::OpenCard],
) -> Option<String> {
    match super::session_route::handoff(&opts.prompt, &opts.asker, origin, decision, open_cards)
        .await
    {
        Ok(done) => Some(done.reply().to_string()),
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

/// 失败回执：5xx 追加私网/代理诊断；上下文压缩失败或超出窗口时写明具体原因。
fn failure_message(error: &str, config: &ChatConfig, context_hint: Option<&str>) -> String {
    let mut message = format!("Rig loop 失败：{error}");
    if is_gateway_5xx(&message) {
        if let Some(hint) = crate::agent::model_gateway::gateway_hint(config) {
            message.push('｜');
            message.push_str(&hint);
        }
    }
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

/// 网关 5xx：只有这里会附加私网/代理诊断，其余错误原样抛出。
/// 判定靠状态码字面（`status 503` 与 `HTTP 503` 两种写法都有），不猜语义。
fn is_gateway_5xx(message: &str) -> bool {
    const PHRASES: [&str; 3] = ["Service Unavailable", "Bad Gateway", "Gateway Timeout"];
    if PHRASES.iter().any(|phrase| message.contains(phrase)) {
        return true;
    }
    ["status ", "HTTP "].iter().any(|prefix| {
        let mut rest = message;
        while let Some(at) = rest.find(prefix) {
            let tail = &rest[at + prefix.len()..];
            let code: String = tail.chars().take(3).collect();
            if matches!(code.as_str(), "500" | "502" | "503" | "504") {
                return true;
            }
            rest = tail;
        }
        false
    })
}

pub(super) struct OneShotGateway {
    base_url: String,
    key: String,
}

impl OneShotGateway {
    pub(super) fn load(data: &std::path::Path, config: &ChatConfig) -> Result<Self, String> {
        let base_url = base_url_from_chat_url(&config.url)?;
        let key = crate::config::llm_key(Some(data), &config.key_file)
            .map_err(|_| "Hub 未配置可读的模型密钥")?;
        Ok(Self { base_url, key })
    }

    pub(super) async fn complete(
        &self,
        config: &ChatConfig,
        system: &str,
        message: rig_core::message::Message,
    ) -> Result<String, String> {
        self.complete_limited(config, system, message, 4096).await
    }

    pub(super) async fn complete_limited(
        &self,
        config: &ChatConfig,
        system: &str,
        message: rig_core::message::Message,
        max_tokens: u64,
    ) -> Result<String, String> {
        use rig_core::completion::CompletionRequest;

        let client = OpenAIConfig::new(self.key.clone())
            .with_base_url(self.base_url.clone())
            .client();
        let model = client.chat(config.model.clone());
        let request = CompletionRequest::new(message)
            .preamble(system)
            .temperature(0.0)
            .max_tokens(max_tokens)
            .additional_params(chat_additional_params(config));
        let response = model.call(request).await.map_err(|error| {
            let report = error.report();
            match report.http_status {
                Some(status) if status >= 400 => format!("模型请求失败（HTTP {status}）"),
                _ => format!("模型请求失败（Rig：{}）", report.kind.code()),
            }
        })?;
        if response.error.is_some() || response.aborted.is_some() {
            return Err("模型未完成回复".into());
        }
        one_shot_text(response.choice)
    }
}

fn one_shot_text(choice: Vec<AssistantContent>) -> Result<String, String> {
    let mut text = String::new();
    for block in choice {
        match block {
            AssistantContent::ToolCall(_) => return Err("模型返回了工具调用，而不是正文".into()),
            AssistantContent::Text(block) if text.is_empty() => text = block.text,
            AssistantContent::Text(block) => text.push_str(&block.text),
            _ => {}
        }
    }
    let text = final_text(text);
    if text.is_empty() {
        return Err("模型未返回正文".into());
    }
    Ok(text)
}

pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let _ = tx.send(Ev::Status("正在准备上下文".into())).await;
    let _ = tx.send(Ev::Execution(ExecutionState::Running)).await;
    let key = crate::config::llm_key(crate::data_dir(), &config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let history_key = if opts.history_key.is_empty() {
        "room".to_string()
    } else {
        opts.history_key.clone()
    };
    let lane = Lane::for_turn(opts.kind);
    let session_budget = session_turn_budget(opts.kind);
    let repeat_state = (lane == Lane::Task).then(|| {
        Arc::new(Mutex::new(super::repeat_guard::RepeatFailureState::default()))
    });
    // 会话从 Hub 的 mcp.json 装载；任务没有派发配置时用执行设备自己的 mcp.json。
    let mcp_data: Option<&Path> = opts
        .session_mcp_data
        .as_deref()
        .or_else(|| crate::data_dir());
    let policy = crate::security::perm::load(mcp_data, lane);
    let handoff_allowed = opts.allow_tools
        && (policy.allow("rumi_task") || policy.allow("rumi_task/create"));
    let rmcp = if opts.allow_tools {
        crate::agent::rig_rmcp::load(mcp_data, opts.mcp_config.as_deref(), &policy, lane).await
    } else {
        crate::agent::rig_rmcp::Loaded::default()
    };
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
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let thread_task = crate::agent::task_thread::task_of_key(&history_key).map(str::to_owned);
    let turns = match (data, thread_task.as_deref()) {
        (Some(dir), Some(task_id)) => crate::agent::task_thread::load_turns(
            dir,
            task_id,
            &opts.asker,
            opts.source_job_id.as_deref(),
        ),
        (Some(dir), None) if !opts.asker.is_empty() || !opts.history_key.is_empty() => load_turns(
            &dir.join("hist.json"),
            if opts.history_key.is_empty() {
                "room"
            } else {
                &opts.history_key
            },
            &opts.asker,
            &opts.history_peer,
            &opts.runner,
        ),
        _ => Vec::new(),
    };
    // 会话线首轮路由：会话第一轮先定去向（回话／就地办完／建卡交出去），
    // 要动手的事当轮交出去，不让它一路跑到轮次／时间上限才兜底。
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
    let mut session_route_note: Option<String> = None;
    if let Some(origin) = session_origin.as_ref() {
        if !opts.prompt.trim().is_empty() {
            match super::session_route::classify(config, &opts.prompt, &turns, &open_cards).await
            {
                Some(decision) if decision.route == super::session_route::Route::Handoff => {
                    if let Some(reply) =
                        session_route_handoff(opts, origin, &decision, &open_cards).await
                    {
                        let _ = tx.send(Ev::Replace(reply.clone())).await;
                        return Ok(reply);
                    }
                }
                Some(decision) => {
                    session_route_note = Some(super::session_route::route_note(decision.route));
                }
                None => {}
            }
        }
    }
    // 在跑的 job 都接执行途中的追问：任务线、对话线都在下一次模型调用边界插入。
    let inbox = Arc::new(RigInbox::for_job(opts.source_job_id.clone()));
    let _inbox = TurnInboxGuard(opts.source_job_id.as_deref());
    let ckpt_dir = data.map(checkpoint_dir);
    let checkpoint = OnceCell::new();
    let mut pending_feedback: Option<String> = None;
    let mut delivered_tool_feedback = HashSet::new();
    let shell_timeout = ShellTimeoutSettings::from_config(config);

    let core_tools =
        crate::agent::tools::advertised_rig_for_session(opts, shell_timeout, &policy);
    let mut tool_face = ToolFace::new(core_tools, rmcp.tools, lane);
    let session_progress = opts.source_role == "hub" && opts.kind == "chat";
    let turn_progress = Arc::new(super::rig_hook::TurnProgress::default());

    let mut overflowed = false;
    loop {
        let (tools, prepared_tools) = tool_face
            .prepare()
            .map_err(|error| format!("工具预算编码失败：{error}"))?;
        let tools_advertised = tools.len();
        let mut preamble = system_prompt(config, opts);
        if session_progress {
            preamble.push_str(crate::prompts::runtime::SESSION_PROGRESS);
        }
        preamble.push_str(&crate::agent::channels::preamble_block());
        preamble.push_str(&prepared_tools.deferred_block);
        if let Some(note) = session_route_note.as_deref() {
            preamble.push_str(note);
        }
        let handoff_batch = (lane == Lane::Session).then(|| {
            Arc::new(std::sync::Mutex::new(
                super::rig_hook::HandoffBatch::default(),
            ))
        });
        let builder = AgentBuilder::new(model.clone())
            .preamble(&preamble)
            .additional_params(chat_additional_params(config))
            .dynamic_tools(tools)
            .add_hook(InboxHook::new(
                Arc::clone(&inbox),
                tx.clone(),
                handoff_batch.clone(),
            ))
            .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
                tx.clone(),
                opts.rec.clone(),
                handoff_batch.clone(),
                session_progress,
                Some(Arc::clone(&turn_progress)),
            ))
            .add_hook(crate::agent::rig_hook::ContextBudgetHook::new(
                settings.compact_at_tokens,
                settings.keep_recent_tokens,
                settings.history_trim_at_tokens,
                settings.tool_result_head_chars,
                opts.rec.clone(),
            ));
        let builder = if let Some(state) = &repeat_state {
            builder.add_hook(super::repeat_guard::RepeatFailureHook::new(Arc::clone(state)))
        } else {
            builder
        };
        let agent = builder.build();

        let started = Instant::now();
        let mut prepared = plan_context(
            settings,
            &preamble,
            prepared_tools.budget.tokens,
            &turns,
            &opts.prompt,
            &opts.asker,
            &opts.runner,
            &history_key,
            || {
                checkpoint
                    .get_or_init(|| {
                        ckpt_dir
                            .as_deref()
                            .filter(|_| !opts.history_key.is_empty() || !opts.asker.is_empty())
                            .and_then(|dir| load_checkpoint(dir, &history_key))
                    })
                    .as_ref()
            },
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
        prepared.elapsed_ms = started.elapsed().as_millis() as u64;
        log_memory(
            opts.rec.as_ref(),
            &prepared,
            overflowed,
            tools_advertised,
            prepared_tools.deferred_count,
            prepared_tools.budget.chars,
        );

        let mut run = agent
            .prompt(opts.prompt.as_str())
            .max_turns(session_budget.map_or(RIG_MAX_TURNS, |(turns, _)| turns));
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
                                handoff_allowed,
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
        match result {
            Ok(response) => {
                let answer = final_text(response.output());
                if answer.is_empty() {
                    return Err("Rig loop 返回空回复".into());
                }
                let _ = tx.send(Ev::Replace(answer.clone())).await;
                return Ok(answer);
            }
            Err(error) => {
                if session_budget.is_some() && matches!(error, PromptError::MaxTurns { .. }) {
                    return session_budget_reply(
                        opts,
                        config,
                        handoff_allowed,
                        tx,
                        turn_progress.latest(),
                    )
                    .await;
                }
                if let Some(text) = repeat_failure_receipt(&error, repeat_state.as_ref()) {
                    let _ = tx.send(Ev::Replace(text.clone())).await;
                    return Ok(text);
                }
                let handed_off = match local_session_stop(&error) {
                    Some(SessionStop::Handoff) => handoff_batch.as_ref().is_some_and(|batch| {
                        let batch = batch.lock().unwrap();
                        !batch.ids.is_empty()
                    }),
                    None => false,
                };
                if handed_off {
                    // 卡已建好转出去了，回用户那句也走短推理，不甩固定句式。
                    let receipt = session_budget_short_reply(
                        config,
                        opts,
                        turn_progress.latest().as_deref(),
                        true,
                    )
                    .await
                    .unwrap_or_else(|| user_problem_ack(opts));
                    let _ = tx.send(Ev::Replace(receipt.clone())).await;
                    return Ok(receipt);
                }
                let raw_error = error.to_string();
                let overflow_error = is_context_overflow(&raw_error);
                if !overflowed && overflow_error {
                    overflowed = true;
                    delivered_tool_feedback.clear();
                    continue;
                }
                let hint = context_failure_hint(
                    prepared.tokens_before,
                    prepared.tokens_after,
                    settings,
                    compact_error.as_deref(),
                    overflow_error,
                );
                let message = failure_message(&raw_error, config, hint.as_deref());
                let PromptError::UnknownToolCall { tool_name, .. } = &error else {
                    return Err(message);
                };
                // 会话中途出口：会话轮里点了会话线没授权的工具（权限不够），
                // 当轮建卡交出去，不等轮次／时间上限。
                if let Some(origin) = session_origin.as_ref() {
                    let denied_here = crate::agent::tools::tool_exists_in_system(tool_name)
                        && !crate::security::perm::load(crate::data_dir(), lane).allow(tool_name);
                    if denied_here {
                        let decision = super::session_route::Decision::handoff(None);
                        if let Some(reply) =
                            session_route_handoff(opts, origin, &decision, &open_cards).await
                        {
                            let _ = tx.send(Ev::Replace(reply.clone())).await;
                            return Ok(reply);
                        }
                    }
                }
                let feedback = match tool_face.correct_unknown(tool_name, |name| {
                    crate::security::perm::load(crate::data_dir(), lane).allow(name)
                }) {
                    ToolCorrection::Activated(feedback) => {
                        delivered_tool_feedback.clear();
                        pending_feedback = Some(feedback);
                        continue;
                    }
                    ToolCorrection::Feedback(feedback) => feedback,
                };
                if let Some(delivered) = retry_feedback {
                    delivered_tool_feedback.insert(delivered);
                }
                if delivered_tool_feedback.contains(&feedback) {
                    return Err(message);
                }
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

fn repeat_failure_receipt(
    error: &PromptError,
    state: Option<&Arc<Mutex<super::repeat_guard::RepeatFailureState>>>,
) -> Option<String> {
    state.and_then(|state| super::repeat_guard::receipt(error, state))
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
    deferred_count: usize,
    budget: ToolBudget,
}

struct ToolBudget {
    tokens: u64,
    chars: usize,
}

enum ToolCorrection {
    Activated(String),
    Feedback(String),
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
                let (tokens, chars) = text_tokens_and_chars(&blob);
                Ok((
                    tools,
                    slot.insert(PreparedToolFace {
                        active_mcp,
                        deferred_block: crate::prompts::runtime::deferred_tools_block(&deferred),
                        deferred_count: deferred.len(),
                        budget: ToolBudget { tokens, chars },
                    }),
                ))
            }
        }
    }

    fn correct_unknown(
        &mut self,
        name: &str,
        allow_local: impl FnOnce(&str) -> bool,
    ) -> ToolCorrection {
        // 通道被健康探测标注不可用：第一次点名就直返「不可用 + 替代通道」，不进重试。
        if let Some(feedback) = crate::agent::channels::tool_feedback(name) {
            return ToolCorrection::Feedback(feedback);
        }
        use crate::prompts::runtime::{
            denied_tool_feedback, missing_tool_feedback, renamed_tool_feedback,
            tool_activated_feedback, unavailable_tool_feedback,
        };

        if let Some(canonical) = self.canonical_mcp_name(name) {
            if !self.active.contains(&canonical) {
                // 同一个 MCP 服务器的按需工具一次全部装载：一次首调代价就够，
                // 不按工具逐个吃 unknown or disallowed 往返。
                let group: Vec<String> = match mcp_server_prefix(&canonical) {
                    Some(prefix) => self
                        .mcp
                        .iter()
                        .map(|tool| tool.name().as_str().to_string())
                        .filter(|tool| tool.starts_with(&prefix))
                        .collect(),
                    None => vec![canonical.clone()],
                };
                self.active.extend(group);
                self.prepared = None;
                return ToolCorrection::Activated(tool_activated_feedback(&canonical));
            }
            if canonical != name {
                // 名字写旧了但工具就在手边：告诉规范名让它重发，不说「不可用」。
                return ToolCorrection::Feedback(renamed_tool_feedback(name, &canonical));
            }
            return ToolCorrection::Feedback(unavailable_tool_feedback(&canonical));
        }
        let feedback = if !crate::agent::tools::tool_exists_in_system(name) {
            missing_tool_feedback(name)
        } else if !allow_local(name) {
            denied_tool_feedback(name)
        } else {
            unavailable_tool_feedback(name)
        };
        ToolCorrection::Feedback(feedback)
    }

    /// 调用名 → 已装载的 MCP 工具名。先精确匹配；旧卡／旧提示词里的裸工具名
    /// （`send` 而不是 `mcp_demo_send`）只在唯一命中时认，且不与本机工具抢名字。
    fn canonical_mcp_name(&self, name: &str) -> Option<String> {
        if self.mcp.iter().any(|tool| tool.name().as_str() == name) {
            return Some(name.to_owned());
        }
        if crate::agent::tools::tool_exists_in_system(name) {
            return None;
        }
        let suffix = format!("_{name}");
        let mut hits = self
            .mcp
            .iter()
            .map(|tool| tool.name().as_str())
            .filter(|candidate| candidate.ends_with(&suffix));
        let first = hits.next()?;
        hits.next().is_none().then(|| first.to_owned())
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
    fn one_shot_text_reuses_the_model_buffer() {
        let text = "\u{3000}会话列表\n".to_owned();
        let original = text.as_ptr();
        let answer = one_shot_text(vec![
            AssistantContent::reasoning("不展示"),
            AssistantContent::text(text),
        ])
        .unwrap();
        assert_eq!(answer, "会话列表");
        assert_eq!(answer.as_ptr(), original);
    }

    #[test]
    fn one_shot_text_joins_answer_blocks_but_rejects_embedded_tool_calls() {
        let mut blocks = vec![
            AssistantContent::text("第一段<think>"),
            AssistantContent::text("不展示</think>第二段"),
        ];
        assert_eq!(one_shot_text(blocks.clone()).unwrap(), "第一段第二段");
        blocks.push(AssistantContent::tool_call(
            "fixture",
            ToolName::new("read").unwrap(),
            json!({}),
        ));
        assert_eq!(
            one_shot_text(blocks).unwrap_err(),
            "模型返回了工具调用，而不是正文"
        );
    }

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
        let config = ChatConfig::default();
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
            failure_message(raw, &config, None),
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
            failure_message(raw, &config, Some("会话上下文压缩失败")),
            format!("Rig loop 失败：{raw}｜会话上下文压缩失败")
        );
    }

    #[test]
    fn tool_correction_checks_local_policy_only_for_known_local_tools() {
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
        assert_eq!(initial.deferred_count, 0);
        assert!(initial.deferred_block.is_empty());

        let mut face = ToolFace::new(Vec::new(), mcp, Lane::Task);
        let (tools, initial) = face.prepare().unwrap();
        assert!(tools.is_empty());
        assert_eq!(initial.budget.chars, 2);
        assert_eq!(initial.deferred_count, DEFER_MCP_TOOLS_MIN);
        assert!(initial
            .deferred_block
            .contains("fixture_mcp_0,fixture_mcp_1"));
        assert!(matches!(
            face.correct_unknown("fixture_mcp_0", |_| panic!("MCP policy already checked")),
            ToolCorrection::Activated(_)
        ));
        assert!(face.prepared.is_none());
        let (tools, active) = face.prepare().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name().as_str(), "fixture_mcp_0");
        assert_eq!(active.deferred_count, DEFER_MCP_TOOLS_MIN - 1);
        assert!(!active.deferred_block.contains("fixture_mcp_0"));
        let encoded = compose_tools_blob(&tools).unwrap();
        assert_eq!(
            (active.budget.tokens, active.budget.chars),
            (text_tokens(&encoded), encoded.chars().count())
        );
        assert!(matches!(
            face.correct_unknown("fixture_mcp_0", |_| panic!("MCP policy already checked")),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::unavailable_tool_feedback("fixture_mcp_0")
        ));
        assert!(matches!(
            face.correct_unknown("fixture_missing", |_| panic!("no policy for missing tools")),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::missing_tool_feedback("fixture_missing")
        ));
        assert!(matches!(
            face.correct_unknown("read", |name| { assert_eq!(name, "read"); false }),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::denied_tool_feedback("read")
        ));
        let (retry_tools, retry) = face.prepare().unwrap();
        assert_eq!(compose_tools_blob(&retry_tools).unwrap(), encoded);
        assert!(!retry.deferred_block.contains("fixture_mcp_0"));
    }

    #[test]
    fn correct_unknown_activates_the_whole_mcp_server_group_on_first_call() {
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
        assert!(matches!(
            face.correct_unknown("mcp_aide_tool0", |_| panic!("MCP policy already checked")),
            ToolCorrection::Activated(_)
        ));
        let (tools, active) = face.prepare().unwrap();
        assert!(tools
            .iter()
            .all(|tool| tool.name().as_str().starts_with("mcp_aide_")));
        assert_eq!(tools.len(), DEFER_MCP_TOOLS_MIN);
        assert_eq!(active.deferred_count, 1);
        assert!(active.deferred_block.contains("mcp_demo_send"));
        // 同服务器的其它工具已可直接调用，无需再次激活。
        assert!(matches!(
            face.correct_unknown("mcp_aide_tool1", |_| panic!("MCP policy already checked")),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::unavailable_tool_feedback("mcp_aide_tool1")
        ));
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
        assert!(matches!(
            face.correct_unknown("send", |_| panic!("MCP policy already checked")),
            ToolCorrection::Activated(text)
                if text == crate::prompts::runtime::tool_activated_feedback("mcp_demo_send")
        ));
        let (tools, _) = face.prepare().unwrap();
        assert_eq!(tools[0].name().as_str(), "mcp_demo_send");
        // 已装载后再用裸名：给规范名，不误报「不可用」。
        assert!(matches!(
            face.correct_unknown("send", |_| panic!("MCP policy already checked")),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::renamed_tool_feedback("send", "mcp_demo_send")
        ));

        // 两个服务器都有同名工具时不猜，仍按缺失反馈。
        let mut ambiguous = ToolFace::new(
            Vec::new(),
            vec![fixture("mcp_demo_send"), fixture("mcp_other_send")],
            Lane::Task,
        );
        assert!(matches!(
            ambiguous.correct_unknown("send", |_| panic!("no policy for missing tools")),
            ToolCorrection::Feedback(text)
                if text == crate::prompts::runtime::missing_tool_feedback("send")
        ));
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
                    let mut first = tool_call("rumi_skill", json!({}));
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
            let retries = requests
                .iter()
                .filter(|(request, _)| {
                    request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| {
                            message["role"] == "user"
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
                    .contains("\\\"skills\\\""));
            }
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn session_budget_message_carries_actual_progress_and_no_internal_terms() {
        let first = session_budget_message(Some("查清了轮次上限在 rig_loop.rs"), true);
        let second = session_budget_message(Some("跑通了相关单测"), true);
        assert_ne!(first, second);
        assert!(first.contains("查清了轮次上限在 rig_loop.rs"), "{first}");
        assert!(second.contains("跑通了相关单测"), "{second}");
        for text in [&first, &second] {
            for banned in ["rumi_task", "预算", "卡", "任务", "{id}"] {
                assert!(!text.contains(banned), "{banned} in {text}");
            }
        }
        // 无进展走自然兜底句，与旧模板不同款。
        assert_eq!(session_budget_message(None, false), SESSION_BUDGET_FALLBACK);
        let fallback = session_budget_message(None, true);
        assert!(!fallback.contains("({id})") && !fallback.contains("任务"));
        assert_ne!(fallback, SESSION_BUDGET_FALLBACK);
        // 没转出去但已有进展时，也不暴露内部术语。
        let local = session_budget_message(Some("定位到两个相关文件。"), false);
        assert!(local.contains("定位到两个相关文件"), "{local}");
        assert!(!local.contains("。.") && !local.contains("。。"), "{local}");
    }

    #[test]
    fn session_budget_short_messages_carry_question_and_progress() {
        let handed =
            session_budget_short_messages("帮我看下超限那句回话", Some("查到了 rig_loop.rs"), true)
                .to_string();
        assert!(handed.contains("帮我看下超限那句回话"), "{handed}");
        assert!(handed.contains("查到了 rig_loop.rs"), "{handed}");
        assert!(handed.contains("已经接手继续做"), "{handed}");
        let local = session_budget_short_messages("问一句", None, false).to_string();
        assert!(local.contains("没有能确认的结论"), "{local}");
        assert!(local.contains("用户说一声就能接着做"), "{local}");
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
                        tool_call("rumi_skill", json!({}))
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
        assert_eq!(outcome.as_deref(), Ok(SESSION_BUDGET_FALLBACK));
        assert!(!SESSION_BUDGET_FALLBACK.contains("rumi_task"));
        assert!(!SESSION_BUDGET_FALLBACK.contains("预算"));
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == SESSION_BUDGET_FALLBACK)));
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
                    "rumi_skill",
                    json!({"skill": "demo"}),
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
                        let reply = json!({"choices":[{"index":0,"message":{"role":"assistant",
                            "content":"已经查清轮次上限的位置，剩下的我接着做完。"}}]});
                        return axum::response::Response::builder()
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(reply.to_string()))
                            .unwrap();
                    }
                    let choice = answer_with_tool(
                        "已查清轮次上限在 rig_loop.rs 里",
                        "rumi_skill",
                        json!({"skill": "demo"}),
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
    async fn chat_budget_hands_the_turn_to_a_background_task() {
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
                    if !String::from_utf8_lossy(&body).contains("\"stream\":true") {
                        return axum::response::Response::builder()
                            .status(500)
                            .body(axum::body::Body::from("fixture short reply failure"))
                            .unwrap();
                    }
                    let round = served.fetch_add(1, Ordering::Relaxed);
                    let choice = if round < SESSION_MAX_TURNS {
                        tool_call("rumi_skill", json!({}))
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
                text, from, origin, ..
            } = &request
            {
                *seen.lock().unwrap() = Some((
                    text.clone(),
                    from.clone(),
                    origin.session.clone(),
                    origin.anchor_job.clone(),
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

        let reply = outcome.as_deref().expect("handoff should succeed");
        assert!(!reply.contains("card-auto-1"), "{reply}");
        assert!(!reply.contains("预算") && !reply.contains("rumi_task"), "{reply}");
        assert!(!reply.contains("任务") && !reply.contains("卡"), "{reply}");
        assert_eq!(reply, session_budget_message(None, true));
        let captured = captured.lock().unwrap().clone().expect("create request");
        assert_eq!(captured, (prompt.to_string(), "u1".into(), "room".into(), "job-1".into()));
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 首轮路由：会话第一轮判成建卡就这一轮建卡并回执，不进对话循环、不等到预算上限。
    #[tokio::test]
    async fn session_first_round_hands_a_code_change_to_a_card_without_entering_the_loop() {
        let fixture = session_route_fixture("{\"route\":\"handoff\"}", None).await;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            if let crate::agent::tools::task::TaskToolRequest::Create {
                text, from, origin, ..
            } = &request
            {
                *seen.lock().unwrap() = Some((
                    text.clone(),
                    from.clone(),
                    origin.session.clone(),
                    origin.anchor_job.clone(),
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
        assert_eq!(reply, super::super::session_route::HANDOFF_CREATED_REPLY);
        let captured = captured.lock().unwrap().clone().expect("create request");
        assert_eq!(
            captured,
            (opts.prompt.clone(), "u1".into(), "room".into(), "job-1".into())
        );
        // 进不了对话循环：一条流式请求都没有，只有首轮分类那一次。
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        let bodies = fixture.bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(bodies[0].contains("在办卡"), "{}", bodies[0]);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == reply)));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 首轮路由：普通问句判成就地办完，照常答、不建卡，分类过程不外露。
    #[tokio::test]
    async fn session_first_round_answers_a_plain_question_without_creating_a_card() {
        let fixture = session_route_fixture(
            "{\"route\":\"inline\"}",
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
        // 开场末尾补了首轮去向；用户看得到的回话里没有分类过程。
        assert!(bodies.iter().any(|body| body.contains("【首轮去向】")), "{bodies:?}");
        let answer = outcome.unwrap();
        assert!(!answer.contains("首轮去向") && !answer.contains("route"));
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
            "{\"route\":\"handoff\",\"continue\":\"card-open-1\"}",
            None,
        )
        .await;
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
            Ok(super::super::session_route::HANDOFF_CONTINUED_REPLY)
        );
        assert_eq!(*asked.lock().unwrap(), vec!["continue:card-open-1".to_string()]);
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), 0);
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text.ends_with("接着原来的做，做完把结果送到这里。"))));
        std::fs::remove_dir_all(fixture.data).unwrap();
    }

    /// 中途出口：会话轮里点了会话线没授权的工具，当轮建卡交接，不等轮次／时间上限。
    #[tokio::test]
    async fn session_mid_turn_permission_denial_hands_off_immediately() {
        let fixture = session_route_fixture("{\"route\":\"inline\"}", None).await;
        fixture
            .tools
            .lock()
            .unwrap()
            .push(tool_call("search", json!({"tree": true, "depth": 0})));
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
            Ok(super::super::session_route::HANDOFF_CREATED_REPLY)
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
            "{\"route\":\"inline\"}",
            Some("查清了导出在 src/export.rs。"),
        )
        .await;
        for _ in 0..SESSION_MAX_TURNS {
            fixture
                .tools
                .lock()
                .unwrap()
                .push(tool_call("rumi_skill", json!({})));
        }
        let captured = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&captured);
        let _dispatch_guard = crate::agent::tools::task::hub_dispatch_test_lock()
            .lock()
            .await;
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
        fixture.shutdown();

        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(fixture.rounds.load(Ordering::Relaxed), SESSION_MAX_TURNS);
        assert_eq!(
            captured.lock().unwrap().clone(),
            Some((opts.prompt.clone(), "job-1".to_string()))
        );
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
                                json!({"choices":[{"message":{"role":"assistant","content": content}}]})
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
    async fn task_kind_stops_repeated_identical_tool_failures_and_wraps_up() {
        let data = std::env::temp_dir().join(format!(
            "rumi-task-repeat-{}",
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
            axum::routing::post(move || {
                let round = served.fetch_add(1, Ordering::Relaxed);
                async move {
                    let choice = if round < 5 {
                        tool_call("search", json!({"tree": true, "depth": 0}))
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
        opts.prompt = "retry the same failing tool call".into();
        opts.allow_tools = true;
        opts.source_role = "hub".into();
        let (tx, mut events) = mpsc::channel(256);
        let (_stop, mut stop) = watch::channel(false);
        let outcome =
            tokio::time::timeout(Duration::from_secs(15), run(&opts, &tx, &mut stop, &config))
                .await
                .expect("task repeat replay timed out");
        server.abort();

        assert_eq!(index.load(Ordering::Relaxed), 3);
        let answer = outcome.expect("wrap-up should be a normal reply");
        for expected in [
            "已有结论：",
            "缺什么/阻塞项：",
            "换哪条通道：",
            "search",
            "invalid_args",
            "3 次",
        ] {
            assert!(answer.contains(expected), "missing {expected}: {answer}");
        }
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events
            .iter()
            .any(|event| matches!(event, Ev::Replace(text) if text == &answer)));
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
        let model = OpenAIConfig::new("mock-key")
            .with_base_url(url)
            .client()
            .chat("mock");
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
                None,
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
}
