//! Agent turn spawning, streaming events, and `CallId`-matched tool state updates.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rig_agent::agent::{Agent, AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, RequestPatch};
use rig_core::message::{DocumentSourceKind, Image, ImageMediaType, Message, Text, UserContent};
use tokio::sync::mpsc;

use crate::turn::{self, AgentMsg};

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

pub(super) fn spawn_turn(prompt: String, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let attached: Vec<PathBuf> = std::mem::take(&mut ui.pending_images)
        .into_iter()
        .filter(|(tag, _)| prompt.contains(tag.as_str()))
        .map(|(_, path)| path)
        .collect();
    start_turn(prompt, attached, ui, agent, tx);
}

pub(super) fn start_turn(prompt: String, attached: Vec<PathBuf>, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    ui.entries.push(Entry::User { text: prompt.clone(), ts: hhmmss_now() });
    ui.streaming.clear(); ui.active_tool = None; ui.scroll_from_bottom = 0; ui.running = true;

    let history = turn::request_history(&ui.history);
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
        turn::run(&agent, user_msg, history, &tx).await;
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
        AgentMsg::BrowserOpenFailed(err) => ui.push_notice(format!("无法打开浏览器：{err}")),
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

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{CallId, ToolCall, ToolFunction, ToolName, ToolResult};
    use rig_core::serde_json::Map;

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
