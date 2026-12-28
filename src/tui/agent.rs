//! Agent turn spawning, streaming events, and `CallId`-matched tool state updates.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use rig::memory::recent::{TokenBudget, view};
use rig_agent::agent::{Agent, AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, MultiTurnStreamItem, RequestPatch};
use rig_core::message::{DocumentSourceKind, Image, ImageMediaType, Message, Text, ToolCall, ToolResult, UserContent};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;

use super::app::{Entry, UiState};
use super::platform::hhmmss_now;

pub(crate) type SteerQueue = Arc<Mutex<Vec<String>>>;

pub(crate) struct SteerHook(pub(crate) SteerQueue);

impl AgentHook for SteerHook {
    async fn on_completion_call(&self, _ctx: &HookContext, event: CompletionCallEvent<'_>) -> CompletionCallAction {
        let pending: Vec<String> = self.0.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        if pending.is_empty() { return CompletionCallAction::Continue; }
        let mut history = event.history.to_vec();
        for msg in pending { history.push(Arc::new(Message::from(format!("[用户插话] {msg}")))); }
        CompletionCallAction::Patch(RequestPatch::new().history(history))
    }
}

pub(super) enum AgentMsg {
    TextDelta(String),
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    Finished { output: String, messages: Vec<Message> },
    Failed(String),
    UpdateDone(Result<String, String>),
}

const MAX_PROVIDER_RETRIES: usize = 2;

fn strip_historical_images(history: Vec<Message>) -> Vec<Message> {
    history
        .into_iter()
        .map(|msg| match msg {
            Message::User { content } => Message::User {
                content: content
                    .into_iter()
                    .map(|part| match part {
                        UserContent::Image(_) => UserContent::Text(Text::new("[Earlier image omitted]")),
                        other => other,
                    })
                    .collect(),
            },
            other => other,
        })
        .collect()
}

fn is_retryable_provider_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("provider finish_reason: error")
        || lower.contains("stream ended without final response")
}

pub(super) fn spawn_turn(prompt: String, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let attached: Vec<PathBuf> = std::mem::take(&mut ui.pending_images)
        .into_iter()
        .filter(|(tag, _)| prompt.contains(tag.as_str()))
        .map(|(_, path)| path)
        .collect();
    ui.entries.push(Entry::User { text: prompt.clone(), ts: hhmmss_now() });
    ui.streaming.clear(); ui.active_tool = None; ui.scroll_from_bottom = 0; ui.running = true;

    let budget = std::env::var("RUMI_CONTEXT_TOKENS").ok().and_then(|s| s.parse().ok()).unwrap_or(64_000usize);
    let wrapped: Vec<Arc<Message>> = ui.history.iter().cloned().map(Arc::new).collect();
    let history: Vec<Message> = strip_historical_images(
        view(&wrapped, &TokenBudget::new(budget)).iter().map(|m| (**m).clone()).collect(),
    );
    let (agent, tx) = (agent.clone(), tx.clone());
    ui.active_task = Some(tokio::spawn(async move {
        let user_msg: Message = if attached.is_empty() {
            prompt.into()
        } else {
            let mut parts = vec![UserContent::Text(Text::new(prompt))];
            for path in attached {
                if let Ok(bytes) = std::fs::read(&path) {
                    parts.push(UserContent::Image(Image {
                        data: DocumentSourceKind::Raw(bytes),
                        media_type: Some(ImageMediaType::PNG),
                        ..Default::default()
                    }));
                }
            }
            Message::User { content: parts }
        };
        for attempt in 0..=MAX_PROVIDER_RETRIES {
            let mut stream = agent.prompt(user_msg.clone()).history(history.clone()).stream();
            let mut final_seen = false;
            let mut saw_output = false;
            let mut saw_tool = false;
            let mut retry_reason: Option<String> = None;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text, .. }))) => {
                        if !text.is_empty() { saw_output = true; }
                        let _ = tx.send(AgentMsg::TextDelta(text));
                    }
                    Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                        saw_tool = true;
                        let _ = tx.send(AgentMsg::ToolStart(tool_call));
                    }
                    Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                        let _ = tx.send(AgentMsg::ToolDone(tool_result));
                    }
                    Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => { let _ = tx.send(AgentMsg::Retried); }
                    Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                        final_seen = true;
                        let output = resp.output();
                        let _ = tx.send(AgentMsg::Finished { output, messages: resp.messages });
                    }
                    Ok(_) => {}
                    Err(err) => {
                        let err_str = err.to_string();
                        if attempt < MAX_PROVIDER_RETRIES && !saw_output && !saw_tool && is_retryable_provider_error(&err_str) {
                            retry_reason = Some(err_str);
                            break;
                        }
                        let _ = tx.send(AgentMsg::Failed(format_agent_err(&err)));
                        return;
                    }
                }
            }
            if final_seen {
                return;
            }
            if retry_reason.is_none() {
                let msg = "stream ended without final response";
                if attempt < MAX_PROVIDER_RETRIES && !saw_output && !saw_tool {
                    retry_reason = Some(msg.to_string());
                } else {
                    let _ = tx.send(AgentMsg::Failed(msg.into()));
                    return;
                }
            }
            if retry_reason.is_some() {
                let _ = tx.send(AgentMsg::Retried);
                tokio::time::sleep(std::time::Duration::from_millis(400 * (attempt as u64 + 1))).await;
            }
        }
    }));
}

pub(super) fn apply_agent_msg(msg: AgentMsg, ui: &mut UiState) {
    match msg {
        AgentMsg::TextDelta(delta) => ui.streaming.push_str(&delta),
        AgentMsg::ToolStart(call) => {
            ui.flush_streaming();
            let name = call.function.name.to_string(); let hint = tool_arg_hint(&name, &call.function.arguments);
            ui.active_tool = Some(name.clone());
            ui.entries.push(Entry::Tool { call_id: Some(call.id), name, hint, done: false, is_err: false });
        }
        AgentMsg::ToolDone(result) => {
            let name = result.name.to_string();
            let matched = ui.entries.iter()
                .rposition(|e| matches!(e, Entry::Tool { call_id: Some(id), done: false, .. } if id == &result.call))
                .or_else(|| ui.entries.iter().rposition(|e| matches!(e, Entry::Tool { name: n, done: false, .. } if n == &name)));
            if let Some(Entry::Tool { done, is_err, .. }) = matched.and_then(|i| ui.entries.get_mut(i)) { *done = true; *is_err = result.is_error; }
            else { ui.entries.push(Entry::Tool { call_id: Some(result.call), name, hint: String::new(), done: true, is_err: result.is_error }); }
            ui.active_tool = ui.entries.iter().rev().find_map(|e| match e { Entry::Tool { name, done: false, .. } => Some(name.clone()), _ => None });
        }
        AgentMsg::Retried => { ui.streaming.clear(); ui.active_tool = None; }
        AgentMsg::Finished { output, messages } => {
            ui.running = false; ui.active_task = None; ui.active_tool = None; ui.streaming.clear();
            if !output.is_empty() { ui.entries.push(Entry::Assistant { text: output, ts: hhmmss_now() }); }
            ui.history.extend(messages); ui.save_history();
        }
        AgentMsg::Failed(err) => {
            ui.running = false; ui.active_task = None; ui.active_tool = None; ui.flush_streaming();
            ui.entries.push(Entry::Error { text: err }); ui.save_history();
        }
        AgentMsg::UpdateDone(result) => {
            ui.update_running = false;
            match result {
                Ok(msg) => ui.push_notice(msg),
                Err(err) => ui.push_error(err),
            }
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let flat: String = text.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max { trimmed.to_string() }
    else { format!("{}…", trimmed.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

fn tool_arg_hint(name: &str, value: &rig_core::serde_json::Map<String, rig_core::serde_json::Value>) -> String {
    let get = |k| value.get(k).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    match name {
        "read" | "write" | "edit" | "delete" | "list" => get("path").map(|p| {
            let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            if parts.len() <= 2 { truncate_chars(p, 48) }
            else { truncate_chars(&format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]), 48) }
        }).unwrap_or_default(),
        "search" => get("pattern").map(|p| truncate_chars(p, 48)).unwrap_or_default(),
        "shell" => get("command").map(|c| {
            let t = c.trim_start();
            truncate_chars(t.strip_prefix("set -euo pipefail;").or_else(|| t.strip_prefix("set -e;")).or_else(|| t.strip_prefix("set -e\n")).unwrap_or(t), 72)
        }).unwrap_or_default(),
        _ => String::new(),
    }
}

fn format_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !msg.is_empty() && parts.last().map(|s| s.as_str()) != Some(msg.as_str()) {
            parts.push(format!("caused by: {msg}"));
        }
        cur = src.source();
    }
    let log_path = log_agent_err(err);
    let mut out = parts.join(" | ");
    if let Some(path) = log_path {
        out.push_str(&format!(" | log: {}", path.display()));
    }
    out
}

fn log_agent_err<E: std::error::Error + std::fmt::Debug>(err: &E) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join(".rumi").join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("error.log");
    let mut fh = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok()?;
    writeln!(fh, "[{}] {}\n{:#?}\n---", hhmmss_now(), err, err).ok()?;
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{CallId, ToolFunction, ToolName};
    use rig_core::serde_json::Map;

    #[derive(Debug)]
    struct DummyErr { msg: &'static str, src: Option<Box<DummyErr>> }
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.msg) }
    }
    impl std::error::Error for DummyErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { self.src.as_deref().map(|e| e as _) }
    }

    #[test]
    fn strip_historical_images_replaces_only_images() {
        let hist = vec![Message::User {
            content: vec![
                UserContent::Text(Text::new("look at this")),
                UserContent::Image(Image {
                    data: DocumentSourceKind::Raw(vec![1, 2, 3, 4]),
                    media_type: Some(ImageMediaType::PNG),
                    ..Default::default()
                }),
            ],
        }];
        let stripped = strip_historical_images(hist);
        match &stripped[0] {
            Message::User { content } => {
                assert_eq!(content.len(), 2);
                assert!(matches!(&content[0], UserContent::Text(t) if t.text == "look at this"));
                assert!(matches!(&content[1], UserContent::Text(t) if t.text == "[Earlier image omitted]"));
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn retryable_provider_error_matches_finish_reason_error() {
        assert!(is_retryable_provider_error("ResponseError: the provider failed the turn without an answer: Provider finish_reason: error"));
        assert!(is_retryable_provider_error("stream ended without final response"));
        assert!(!is_retryable_provider_error("401 Unauthorized"));
    }

    #[test]
    fn format_agent_err_expands_source_chain() {
        let err = DummyErr { msg: "outer", src: Some(Box::new(DummyErr { msg: "inner root cause", src: None })) };
        let text = format_agent_err(&err);
        assert!(text.contains("outer"));
        assert!(text.contains("caused by: inner root cause"));
    }

    #[test]
    fn tool_done_matches_by_call_id_out_of_order() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.running = true;
        let call = |id: &str| ToolCall {
            id: CallId::from_wire(id),
            function: ToolFunction { name: ToolName::new("read").unwrap(), arguments: Map::new(), invalid_arguments: None },
            native: None,
        };
        let res = |id: &str, is_error| ToolResult {
            call: CallId::from_wire(id), name: ToolName::new("read").unwrap(), content: Vec::new(), is_error,
        };
        apply_agent_msg(AgentMsg::ToolStart(call("c1")), &mut ui);
        apply_agent_msg(AgentMsg::ToolStart(call("c2")), &mut ui);
        apply_agent_msg(AgentMsg::ToolDone(res("c1", true)), &mut ui);
        assert!(matches!(&ui.entries[0], Entry::Tool { done: true, is_err: true, .. }));
        assert!(matches!(&ui.entries[1], Entry::Tool { done: false, is_err: false, .. }));
        assert_eq!(ui.active_tool.as_deref(), Some("read"));
        apply_agent_msg(AgentMsg::ToolDone(res("c2", false)), &mut ui);
        assert!(ui.active_tool.is_none());
    }
}
