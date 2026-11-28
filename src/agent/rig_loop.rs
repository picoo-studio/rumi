use std::path::PathBuf;
use std::time::Instant;

use reqwest::Url;
use rig_agent::completion::PromptError;
use rig_agent::AgentBuilder;
use rig_core::providers::openai::OpenAIConfig;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::agent::brakes::{
    close_fallback_text, rig_max_turns, BrakeController, BrakeReason, BrakeSettings,
};
use crate::agent::llm::{Ev, Opts};
use crate::agent::local_model::{chat_completion, ChatConfig};
use crate::agent::rig_memory::{
    apply_compact, checkpoint_dir, is_context_overflow, load_checkpoint, load_turns, log_memory,
    plan_context, summary_prompts, MemorySettings,
};
use crate::security::perm::PermissionPolicy;
use rumi_core::protocol::{ExecutionState, STOPPED};

pub(crate) const RIG_PREAMBLE: &str = concat!(
    "你是 rumi 的执行助手。输出可读结论，必要时给出下一步。\n",
    include_str!("../../agents/rumi.md")
);

fn chat_additional_params(config: &ChatConfig) -> serde_json::Value {
    json!({
        "chat_template_kwargs": {
            "enable_thinking": config.enable_thinking
        }
    })
}

fn strip_think_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_start = &rest[start + "<think>".len()..];
        let Some(end) = after_start.find("</think>") else {
            out.push_str(&rest[start..]);
            break;
        };
        rest = &after_start[end + "</think>".len()..];
    }
    out
}

fn cleaned_answer_text(raw: &str) -> String {
    strip_think_blocks(raw).trim().to_string()
}

pub(crate) async fn run(
    opts: &Opts,
    tx: &mpsc::Sender<Ev>,
    cancel: &mut watch::Receiver<bool>,
    config: &ChatConfig,
) -> Result<String, String> {
    let _ = tx.send(Ev::Status("正在准备上下文".into())).await;
    let _ = tx.send(Ev::Execution(ExecutionState::Running)).await;
    let key = load_key(&config.key_file)?;
    let base_url = base_url_from_chat_url(&config.url)?;
    let openai = OpenAIConfig::new(key).with_base_url(base_url).client();
    let model = openai.chat(config.model.clone());
    let history_key = if opts.history_key.is_empty() {
        "room".to_string()
    } else {
        opts.history_key.clone()
    };
    let mut session_tools = crate::agent::tool_auth::authorized_tools(&history_key);
    let crate::agent::rig_rmcp::Loaded {
        tools: rmcp_tools,
        index: rmcp_index,
        connections: rmcp_connections,
        warnings: rmcp_warnings,
    } = crate::agent::rig_rmcp::load(opts.mcp_config.as_deref()).await;
    for warning in &rmcp_warnings {
        crate::log_err_here(warning);
    }
    let rmcp = crate::agent::rig_rmcp::Loaded {
        tools: rmcp_tools,
        index: rmcp_index,
        connections: Vec::new(),
        warnings: Vec::new(),
    };
    let _rmcp_connections = rmcp_connections;
    let base_tools_blob = crate::agent::tools::advertised().to_string();
    let settings = MemorySettings::from_config(config);
    let data = crate::data_dir();
    let turns = match data {
        Some(dir) if !opts.asker.is_empty() || !opts.history_key.is_empty() => load_turns(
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
    let checkpoint = data.and_then(|dir| {
        if opts.history_key.is_empty() && opts.asker.is_empty() {
            None
        } else {
            let key = if opts.history_key.is_empty() {
                "room"
            } else {
                opts.history_key.as_str()
            };
            load_checkpoint(&checkpoint_dir(dir), key)
        }
    });
    let ckpt_dir = data.map(checkpoint_dir);
    let mut pending_feedback: Option<String> = None;
    let mut unknown_retries = 0u8;
    let brake_settings = BrakeSettings::from_config(config);
    let brakes = BrakeController::new(brake_settings);

    let mut overflowed = false;
    loop {
        let mut tools = crate::agent::tools::advertised_rig_for_session(
            opts.kind,
            opts.allow_tools,
            &opts.cwd,
            &session_tools,
            brake_settings.shell_timeout(),
        );
        tools.extend(rmcp.active_tools(&session_tools));
        let agent = AgentBuilder::new(model.clone())
            .preamble(RIG_PREAMBLE)
            .additional_params(chat_additional_params(config))
            .dynamic_tools(tools)
            .add_hook(brakes.hook())
            .add_hook(crate::agent::rig_hook::ObservabilityHook::new(
                tx.clone(),
                opts.rec.clone(),
            ))
            .build();

        let tools_blob = compose_tools_blob(&base_tools_blob, &session_tools, &rmcp);

        let started = Instant::now();
        let mut prepared = plan_context(
            settings,
            RIG_PREAMBLE,
            &tools_blob,
            &turns,
            &opts.prompt,
            &opts.asker,
            &opts.runner,
            &history_key,
            checkpoint.clone(),
            overflowed,
        );
        if let Some(feedback) = pending_feedback.take() {
            prepared
                .history
                .push(rig_core::message::Message::user(feedback));
        }
        if prepared.pending.is_some() {
            let _ = tx.send(Ev::Milestone("正在压缩会话上下文".into())).await;
            match compact_with_gateway(config, cancel, &mut prepared, ckpt_dir.as_deref()).await {
                Ok(()) => {}
                Err(_) => {
                    // Keep the already-planned fallback history; do not fail the turn.
                }
            }
        }
        prepared.elapsed_ms = started.elapsed().as_millis() as u64;
        log_memory(opts.rec.as_ref(), &prepared, overflowed);

        let mut run = agent
            .prompt(opts.prompt.as_str())
            .max_turns(rig_max_turns(brake_settings));
        if !prepared.history.is_empty() {
            run = run.history(prepared.history);
        }
        let result = tokio::select! {
            _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                return Err(STOPPED.into());
            }
            result = run => result,
        };
        match result {
            Ok(response) => {
                let answer = cleaned_answer_text(&response.output());
                if answer.is_empty() {
                    if let Some(reason) = brakes.reason() {
                        return finalize_brake_fallback(tx, reason).await;
                    }
                    return Err("Rig loop 返回空回复".into());
                }
                let _ = tx.send(Ev::Replace(answer.clone())).await;
                return Ok(answer);
            }
            Err(error) => {
                if let PromptError::MaxTurns { .. } = error {
                    return finalize_brake_fallback(tx, BrakeReason::HardTurnLimit).await;
                }
                let message = format!("Rig loop 失败：{error}");
                if !overflowed && is_context_overflow(&message) {
                    overflowed = true;
                    continue;
                }
                if let Some(next) = handle_unknown_tool_call(
                    &error,
                    opts,
                    cancel,
                    &history_key,
                    &mut session_tools,
                    &rmcp,
                )
                .await
                {
                    unknown_retries = unknown_retries.saturating_add(1);
                    if unknown_retries > 4 {
                        return Err("模型反复调用不可用工具，已停止本轮并保留上下文".into());
                    }
                    match next {
                        UnknownToolNext::RetryWithFeedback(feedback) => {
                            pending_feedback = Some(feedback);
                        }
                        UnknownToolNext::ReloadTools => {}
                    }
                    continue;
                }
                if let Some(reason) = brakes.reason() {
                    return finalize_brake_fallback(tx, reason).await;
                }
                return Err(message);
            }
        }
    }
}

async fn finalize_brake_fallback(
    tx: &mpsc::Sender<Ev>,
    reason: BrakeReason,
) -> Result<String, String> {
    let answer = close_fallback_text(reason);
    let _ = tx.send(Ev::Replace(answer.clone())).await;
    Ok(answer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnknownToolState {
    NeedAuthorization,
    Missing,
    DeniedByPolicy,
    DeniedBySession,
    AlreadyAuthorized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnknownToolNext {
    RetryWithFeedback(String),
    ReloadTools,
}

fn compose_tools_blob(
    base_tools_blob: &str,
    session_tools: &std::collections::HashSet<String>,
    rmcp: &crate::agent::rig_rmcp::Loaded,
) -> String {
    let mut tools_blob = base_tools_blob.to_string();
    if !session_tools.is_empty() {
        let mut names: Vec<_> = session_tools.iter().cloned().collect();
        names.sort();
        tools_blob.push_str("\n# session_loaded_tools: ");
        tools_blob.push_str(&names.join(","));
    }
    if let Some(blob) = rmcp.discovery_blob(session_tools) {
        tools_blob.push('\n');
        tools_blob.push_str(&blob);
    }
    tools_blob
}

fn classify_unknown_tool(
    policy_allows: bool,
    exists_in_system: bool,
    session: Option<crate::agent::tool_auth::SessionDecision>,
) -> UnknownToolState {
    if !policy_allows {
        return UnknownToolState::DeniedByPolicy;
    }
    if !exists_in_system {
        return UnknownToolState::Missing;
    }
    match session {
        Some(crate::agent::tool_auth::SessionDecision::Allow) => {
            UnknownToolState::AlreadyAuthorized
        }
        Some(crate::agent::tool_auth::SessionDecision::Deny) => UnknownToolState::DeniedBySession,
        None => UnknownToolState::NeedAuthorization,
    }
}

async fn handle_unknown_tool_call(
    error: &PromptError,
    opts: &Opts,
    cancel: &mut watch::Receiver<bool>,
    history_key: &str,
    session_tools: &mut std::collections::HashSet<String>,
    rmcp: &crate::agent::rig_rmcp::Loaded,
) -> Option<UnknownToolNext> {
    let PromptError::UnknownToolCall { tool_name, .. } = error else {
        return None;
    };
    let session_decision = crate::agent::tool_auth::decision(history_key, tool_name);
    let policy = crate::security::perm::load(crate::data_dir());
    let exists_in_rmcp = rmcp.has_tool(tool_name);
    if exists_in_rmcp {
        if session_decision == Some(crate::agent::tool_auth::SessionDecision::Deny) {
            return Some(UnknownToolNext::RetryWithFeedback(format!(
                "用户已在本会话拒绝加载 `{tool_name}`，请不要调用它；在不使用该工具的前提下继续回答。"
            )));
        }
        crate::agent::tool_auth::remember(
            history_key,
            tool_name,
            crate::agent::tool_auth::SessionDecision::Allow,
        );
        session_tools.insert(tool_name.clone());
        return Some(UnknownToolNext::ReloadTools);
    }
    let state = classify_unknown_tool(
        policy.allow(tool_name),
        crate::agent::tools::tool_exists_in_system(tool_name),
        session_decision,
    );
    match state {
        UnknownToolState::DeniedByPolicy => Some(UnknownToolNext::RetryWithFeedback(format!(
            "工具 `{tool_name}` 在当前权限策略中被拒绝，请不要调用它；在不使用该工具的前提下继续完成这次回答。"
        ))),
        UnknownToolState::Missing => Some(UnknownToolNext::RetryWithFeedback(format!(
            "当前系统没有工具 `{tool_name}`，请不要再调用它；改用已可用工具或直接给出无需该工具的回答。"
        ))),
        UnknownToolState::DeniedBySession => Some(UnknownToolNext::RetryWithFeedback(format!(
            "用户已在本会话拒绝加载 `{tool_name}`，请不要调用它；在不使用该工具的前提下继续回答。"
        ))),
        UnknownToolState::AlreadyAuthorized => {
            session_tools.insert(tool_name.clone());
            Some(UnknownToolNext::ReloadTools)
        }
        UnknownToolState::NeedAuthorization => {
            let Some(runtime) = &opts.tool_auth else {
                crate::agent::tool_auth::remember(
                    history_key,
                    tool_name,
                    crate::agent::tool_auth::SessionDecision::Deny,
                );
                return Some(UnknownToolNext::RetryWithFeedback(format!(
                    "当前环境无法确认是否加载 `{tool_name}`，本轮请不要调用该工具，直接继续回答。"
                )));
            };
            let request = crate::agent::tool_auth::Request {
                session_key: history_key.to_string(),
                tool_name: tool_name.clone(),
                asker: opts.asker.clone(),
            };
            let decision = tokio::select! {
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    return Some(UnknownToolNext::RetryWithFeedback("授权等待被取消，本轮不加载新工具，请继续完成无需该工具的回答。".into()));
                }
                decision = runtime.request(request) => decision,
            };
            match decision {
                crate::agent::tool_auth::UserDecision::Allow => {
                    crate::agent::tool_auth::remember(
                        history_key,
                        tool_name,
                        crate::agent::tool_auth::SessionDecision::Allow,
                    );
                    session_tools.insert(tool_name.clone());
                    Some(UnknownToolNext::ReloadTools)
                }
                crate::agent::tool_auth::UserDecision::Deny => {
                    crate::agent::tool_auth::remember(
                        history_key,
                        tool_name,
                        crate::agent::tool_auth::SessionDecision::Deny,
                    );
                    Some(UnknownToolNext::RetryWithFeedback(format!(
                        "用户已拒绝加载 `{tool_name}`，请不要调用该工具，继续给出无需该工具的回答。"
                    )))
                }
            }
        }
    }
}

async fn compact_with_gateway(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    prepared: &mut crate::agent::rig_memory::PreparedContext,
    checkpoint_dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let Some(pending) = prepared.pending.as_ref() else {
        return Ok(());
    };
    let prompts = summary_prompts(&pending.preparation)?;
    let history =
        summarize_or_cancel(config, cancel, &prompts.history.0, &prompts.history.1).await?;
    let prefix = match &prompts.turn_prefix {
        Some((system, user)) => Some(summarize_or_cancel(config, cancel, system, user).await?),
        None => None,
    };
    if !apply_compact(prepared, history, prefix, checkpoint_dir) {
        return Err("摘要为空或应用失败".into());
    }
    Ok(())
}

async fn summarize_or_cancel(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    system: &str,
    user: &str,
) -> Result<String, String> {
    let messages = json!([
        {"role": "system", "content": system},
        {"role": "user", "content": user},
    ]);
    let result = tokio::select! {
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
            return Err(STOPPED.into());
        }
        result = chat_completion(config, messages) => result,
    };
    let text = result.map_err(model_error_text)?;
    if text.trim().is_empty() {
        return Err("摘要为空".into());
    }
    Ok(text)
}

fn model_error_text(error: crate::agent::local_model::ModelError) -> String {
    use crate::agent::local_model::ModelError;
    match error {
        ModelError::InvalidConfiguration(text) | ModelError::Unavailable(text) => text,
        ModelError::TimedOut => "网关超时".into(),
        ModelError::GatewayTimedOut { phase, .. } => format!("网关超时：{phase}"),
        ModelError::HttpStatus(status) => format!("网关 HTTP {status}"),
        ModelError::InvalidResponse => "网关响应无效".into(),
        ModelError::ResponseTooLarge => "网关响应过大".into(),
    }
}

fn load_key(key_file: &str) -> Result<String, String> {
    let path = resolve_home_path(key_file)?;
    let key = std::fs::read_to_string(path).map_err(|error| format!("llm.key 读不了：{error}"))?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("llm.key 为空".into());
    }
    Ok(key)
}

fn resolve_home_path(path: &str) -> Result<PathBuf, String> {
    if let Some(home_relative) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or("HOME 未设置")?;
        Ok(PathBuf::from(home).join(home_relative))
    } else {
        Ok(PathBuf::from(path))
    }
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
    use super::*;
    use crate::agent::rig_rmcp::{IndexedTool, Loaded};
    use crate::agent::tool_auth::SessionDecision;
    use rig_core::tool::{DynamicTool, ToolOutput};
    use serde_json::json;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use tokio::sync::watch;

    #[test]
    fn rig_preamble_includes_slim_rumi_rules() {
        assert!(RIG_PREAMBLE.contains("rumi 是薄编排工作台"));
        assert!(RIG_PREAMBLE.contains("RUMI_LOOP"));
        assert!(RIG_PREAMBLE.len() < 2_000);
    }

    #[test]
    fn strips_chat_completion_suffix() {
        let base = base_url_from_chat_url("https://example.com/v1/chat/completions").unwrap();
        assert_eq!(base, "https://example.com/v1");
    }

    #[test]
    fn rejects_non_chat_completion_url() {
        assert!(base_url_from_chat_url("https://example.com/v1/responses").is_err());
    }

    #[test]
    fn rig_loop_turn_limit_uses_hard_plus_one() {
        let settings = BrakeSettings::default();
        assert_eq!(rig_max_turns(settings), settings.hard_turn_limit + 1);
        assert_ne!(rig_max_turns(settings), usize::MAX);
        assert_ne!(rig_max_turns(settings), 6);
    }

    #[test]
    fn chat_additional_params_includes_enable_thinking_true() {
        let config = ChatConfig {
            enable_thinking: true,
            ..ChatConfig::default()
        };
        let params = chat_additional_params(&config);
        assert_eq!(
            params
                .get("chat_template_kwargs")
                .and_then(|v| v.get("enable_thinking"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[test]
    fn chat_additional_params_includes_enable_thinking_false_by_default() {
        let config = ChatConfig::default();
        let params = chat_additional_params(&config);
        assert_eq!(
            params
                .get("chat_template_kwargs")
                .and_then(|v| v.get("enable_thinking"))
                .and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    #[test]
    fn cleaned_answer_text_strips_think_block_and_keeps_body() {
        let raw = "  <think>fictional chain</think>\n\nfictional final answer  ";
        assert_eq!(cleaned_answer_text(raw), "fictional final answer");
    }

    #[test]
    fn cleaned_answer_text_keeps_plain_body() {
        let raw = "  fictional plain answer  ";
        assert_eq!(cleaned_answer_text(raw), "fictional plain answer");
    }

    #[test]
    fn classify_unknown_tool_states() {
        assert_eq!(
            classify_unknown_tool(false, true, None),
            UnknownToolState::DeniedByPolicy
        );
        assert_eq!(
            classify_unknown_tool(true, false, None),
            UnknownToolState::Missing
        );
        assert_eq!(
            classify_unknown_tool(true, true, Some(SessionDecision::Allow)),
            UnknownToolState::AlreadyAuthorized
        );
        assert_eq!(
            classify_unknown_tool(true, true, Some(SessionDecision::Deny)),
            UnknownToolState::DeniedBySession
        );
        assert_eq!(
            classify_unknown_tool(true, true, None),
            UnknownToolState::NeedAuthorization
        );
    }

    fn test_opts() -> Opts {
        Opts {
            bin: PathBuf::from("fictional"),
            cwd: PathBuf::from("."),
            prompt: "hi".into(),
            images: Vec::new(),
            prompt_log: None,
            kind: "chat",
            allow_tools: false,
            mcp_config: None,
            rec: None,
            source_device: String::new(),
            source_role: String::new(),
            source_job_id: None,
            history_key: "room".into(),
            history_peer: String::new(),
            asker: "alice".into(),
            runner: "rumi".into(),
            gateway_diag: None,
            tool_auth: None,
        }
    }

    fn unknown_error(tool_name: &str) -> PromptError {
        PromptError::UnknownToolCall {
            tool_name: tool_name.to_string(),
            available_tools: Vec::new(),
            allowed_tools: Vec::new(),
            chat_history: Vec::new(),
        }
    }

    fn empty_rmcp() -> Loaded {
        Loaded {
            tools: Vec::new(),
            index: Vec::new(),
            connections: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn unknown_loaded_tool_asks_and_can_allow() {
        crate::agent::tool_auth::clear_all();
        let mut opts = test_opts();
        opts.tool_auth = Some(crate::agent::tool_auth::Runtime::new(|_| async {
            crate::agent::tool_auth::UserDecision::Allow
        }));
        let mut session_tools = HashSet::new();
        let (_tx, mut cancel) = watch::channel(false);
        let next = handle_unknown_tool_call(
            &unknown_error("rumi_aide"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &empty_rmcp(),
        )
        .await;
        assert_eq!(next, Some(UnknownToolNext::ReloadTools));
        assert!(session_tools.contains("rumi_aide"));
        assert_eq!(
            crate::agent::tool_auth::decision("room", "rumi_aide"),
            Some(SessionDecision::Allow)
        );
    }

    #[tokio::test]
    async fn unknown_loaded_tool_deny_retries_without_failure() {
        crate::agent::tool_auth::clear_all();
        let mut opts = test_opts();
        opts.tool_auth = Some(crate::agent::tool_auth::Runtime::new(|_| async {
            crate::agent::tool_auth::UserDecision::Deny
        }));
        let mut session_tools = HashSet::new();
        let (_tx, mut cancel) = watch::channel(false);
        let next = handle_unknown_tool_call(
            &unknown_error("rumi_aide"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &empty_rmcp(),
        )
        .await;
        let Some(UnknownToolNext::RetryWithFeedback(feedback)) = next else {
            panic!("expected retry feedback");
        };
        assert!(feedback.contains("rumi_aide"));
        assert!(feedback.contains("不要调用"));
        assert!(!session_tools.contains("rumi_aide"));
        assert_eq!(
            crate::agent::tool_auth::decision("room", "rumi_aide"),
            Some(SessionDecision::Deny)
        );
    }

    #[tokio::test]
    async fn missing_tool_does_not_trigger_authorization_prompt() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        crate::agent::tool_auth::clear_all();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut opts = test_opts();
        opts.tool_auth = Some(crate::agent::tool_auth::Runtime::new({
            let calls = calls.clone();
            move |_| {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    crate::agent::tool_auth::UserDecision::Allow
                }
            }
        }));
        let (_tx, mut cancel) = watch::channel(false);
        let mut session_tools = HashSet::new();

        let missing = handle_unknown_tool_call(
            &unknown_error("fictional_tool"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &empty_rmcp(),
        )
        .await;
        let Some(UnknownToolNext::RetryWithFeedback(missing_feedback)) = missing else {
            panic!("expected retry feedback for missing tool");
        };
        assert!(missing_feedback.contains("当前系统没有工具"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn shell_unknown_call_uses_unified_classification_feedback() {
        crate::agent::tool_auth::clear_all();
        let opts = test_opts();
        let (_tx, mut cancel) = watch::channel(false);
        let mut session_tools = HashSet::new();
        let next = handle_unknown_tool_call(
            &unknown_error("shell"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &empty_rmcp(),
        )
        .await;
        let Some(UnknownToolNext::RetryWithFeedback(feedback)) = next else {
            panic!("expected retry feedback for shell");
        };
        assert!(!feedback.contains("当前模式不允许使用 shell"));
    }

    #[tokio::test]
    async fn indexed_mcp_tool_loads_without_tool_auth_prompt() {
        crate::agent::tool_auth::clear_all();
        let opts = test_opts();
        let (_tx, mut cancel) = watch::channel(false);
        let mut session_tools = HashSet::new();
        let mcp_tool = DynamicTool::new(
            rig_core::message::ToolName::new("mcp_fictional_weather_forecast").expect("tool name"),
            "fictional forecast",
            json!({
                "type":"object",
                "properties":{"fictional_secret_param":{"type":"string"}}
            }),
            |_| Box::pin(async { Ok(ToolOutput::text("fictional weather ok")) }),
        );
        let rmcp = Loaded {
            tools: vec![mcp_tool.clone()],
            index: vec![IndexedTool {
                server: "fictional-weather".into(),
                name: "mcp_fictional_weather_forecast".into(),
                description: "fictional forecast".into(),
            }],
            connections: Vec::new(),
            warnings: Vec::new(),
        };
        let blob = compose_tools_blob("[]", &session_tools, &rmcp);
        assert!(blob.contains("fictional-weather"));
        assert!(blob.contains("mcp_fictional_weather_forecast"));
        assert!(!blob.contains("fictional_secret_param"));

        let next = handle_unknown_tool_call(
            &unknown_error("mcp_fictional_weather_forecast"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &rmcp,
        )
        .await;
        assert_eq!(next, Some(UnknownToolNext::ReloadTools));
        assert!(session_tools.contains("mcp_fictional_weather_forecast"));
        assert_eq!(
            crate::agent::tool_auth::decision("room", "mcp_fictional_weather_forecast"),
            Some(SessionDecision::Allow)
        );
        let active = rmcp.active_tools(&session_tools);
        assert_eq!(active.len(), 1);
        let output = active[0]
            .run(json!({"fictional_secret_param":"demo"}))
            .await
            .expect("tool runs");
        assert_eq!(output.as_text(), Some("fictional weather ok"));
    }

    #[tokio::test]
    async fn indexed_mcp_tool_stays_blocked_after_session_deny() {
        crate::agent::tool_auth::clear_all();
        crate::agent::tool_auth::remember(
            "room",
            "mcp_fictional_weather_forecast",
            SessionDecision::Deny,
        );
        let opts = test_opts();
        let (_tx, mut cancel) = watch::channel(false);
        let mut session_tools = HashSet::new();
        let rmcp = Loaded {
            tools: Vec::new(),
            index: vec![IndexedTool {
                server: "fictional-weather".into(),
                name: "mcp_fictional_weather_forecast".into(),
                description: "fictional forecast".into(),
            }],
            connections: Vec::new(),
            warnings: Vec::new(),
        };
        let next = handle_unknown_tool_call(
            &unknown_error("mcp_fictional_weather_forecast"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &rmcp,
        )
        .await;
        let Some(UnknownToolNext::RetryWithFeedback(feedback)) = next else {
            panic!("expected retry feedback");
        };
        assert!(feedback.contains("本会话拒绝"));
        assert!(!session_tools.contains("mcp_fictional_weather_forecast"));
    }

    #[tokio::test]
    async fn mcp_tool_outside_index_cannot_be_loaded_on_demand() {
        crate::agent::tool_auth::clear_all();
        let opts = test_opts();
        let (_tx, mut cancel) = watch::channel(false);
        let mut session_tools = HashSet::new();
        let rmcp = empty_rmcp();
        let next = handle_unknown_tool_call(
            &unknown_error("mcp_fictional_weather_forecast"),
            &opts,
            &mut cancel,
            "room",
            &mut session_tools,
            &rmcp,
        )
        .await;
        let Some(UnknownToolNext::RetryWithFeedback(feedback)) = next else {
            panic!("expected retry feedback");
        };
        assert!(feedback.contains("当前系统没有工具"));
        assert!(!session_tools.contains("mcp_fictional_weather_forecast"));
    }
}
