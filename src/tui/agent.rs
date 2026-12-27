//! Agent turn spawning, streaming events, and `CallId`-matched tool state updates.

use std::path::PathBuf;

use futures::StreamExt;
use rig_agent::agent::{Agent, MultiTurnStreamItem};
use rig_core::message::{
    DocumentSourceKind, Image, ImageMediaType, Message, Text, ToolCall, ToolResult, UserContent,
};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;

use super::app::{Entry, UiState};
use super::platform::hhmmss_now;

pub(super) enum AgentMsg {
    TextDelta(String),
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    Finished {
        output: String,
        messages: Vec<Message>,
    },
    Failed(String),
    UpdateDone(Result<String, String>),
}

pub(super) fn spawn_turn(
    prompt: String,
    ui: &mut UiState,
    agent: &Agent,
    tx: &mpsc::UnboundedSender<AgentMsg>,
) {
    let attached: Vec<PathBuf> = std::mem::take(&mut ui.pending_images)
        .into_iter()
        .filter(|(tag, _)| prompt.contains(tag.as_str()))
        .map(|(_, path)| path)
        .collect();
    ui.entries.push(Entry::User {
        text: prompt.clone(),
        ts: hhmmss_now(),
    });
    ui.streaming.clear();
    ui.active_tool = None;
    ui.scroll_from_bottom = 0;
    ui.running = true;

    let agent = agent.clone();
    let history = ui.history.clone();
    let tx = tx.clone();

    let handle = tokio::spawn(async move {
        let user_msg: Message = if attached.is_empty() {
            prompt.into()
        } else {
            let mut parts: Vec<UserContent> = vec![UserContent::Text(Text::new(prompt))];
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
        let mut stream = agent.prompt(user_msg).history(history).stream();
        let mut final_seen = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text {
                    text,
                    ..
                }))) => {
                    let _ = tx.send(AgentMsg::TextDelta(text));
                }
                Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                    let _ = tx.send(AgentMsg::ToolStart(tool_call));
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                    let _ = tx.send(AgentMsg::ToolDone(tool_result));
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let _ = tx.send(AgentMsg::Retried);
                }
                Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                    final_seen = true;
                    let output = resp.output();
                    let _ = tx.send(AgentMsg::Finished {
                        output,
                        messages: resp.messages,
                    });
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = tx.send(AgentMsg::Failed(err.to_string()));
                    return;
                }
            }
        }
        if !final_seen {
            let _ = tx.send(AgentMsg::Failed(
                "stream ended without final response".to_string(),
            ));
        }
    });

    ui.active_task = Some(handle);
}

pub(super) fn apply_agent_msg(msg: AgentMsg, ui: &mut UiState) {
    match msg {
        AgentMsg::TextDelta(delta) => {
            ui.streaming.push_str(&delta);
        }
        AgentMsg::ToolStart(call) => {
            if !ui.streaming.trim().is_empty() {
                let text = std::mem::take(&mut ui.streaming);
                ui.entries.push(Entry::Assistant {
                    text,
                    ts: hhmmss_now(),
                });
            } else {
                ui.streaming.clear();
            }
            let name = call.function.name.to_string();
            let hint = tool_arg_hint(&name, &call.function.arguments);
            ui.active_tool = Some(name.clone());
            ui.entries.push(Entry::Tool {
                call_id: Some(call.id),
                name,
                hint,
                done: false,
                is_err: false,
            });
        }
        AgentMsg::ToolDone(result) => {
            let name = result.name.to_string();
            let matched_idx = ui
                .entries
                .iter()
                .rposition(|e| {
                    matches!(
                        e,
                        Entry::Tool {
                            call_id: Some(id),
                            done: false,
                            ..
                        } if id == &result.call
                    )
                })
                .or_else(|| {
                    ui.entries.iter().rposition(|e| {
                        matches!(e, Entry::Tool { name: n, done: false, .. } if n == &name)
                    })
                });

            if let Some(Entry::Tool { done, is_err, .. }) =
                matched_idx.and_then(|idx| ui.entries.get_mut(idx))
            {
                *done = true;
                *is_err = result.is_error;
            } else {
                ui.entries.push(Entry::Tool {
                    call_id: Some(result.call),
                    name,
                    hint: String::new(),
                    done: true,
                    is_err: result.is_error,
                });
            }

            // Keep active_tool pointed at the latest still-running tool, if any.
            ui.active_tool = ui.entries.iter().rev().find_map(|e| match e {
                Entry::Tool {
                    name, done: false, ..
                } => Some(name.clone()),
                _ => None,
            });
        }
        AgentMsg::Retried => {
            ui.streaming.clear();
            ui.active_tool = None;
        }
        AgentMsg::Finished { output, messages } => {
            ui.running = false;
            ui.active_task = None;
            ui.active_tool = None;
            ui.streaming.clear();
            if !output.is_empty() {
                ui.entries.push(Entry::Assistant {
                    text: output,
                    ts: hhmmss_now(),
                });
            }
            ui.history.extend(messages);
            ui.save_history();
        }
        AgentMsg::Failed(err) => {
            ui.running = false;
            ui.active_task = None;
            ui.active_tool = None;
            if !ui.streaming.trim().is_empty() {
                let partial = std::mem::take(&mut ui.streaming);
                ui.entries.push(Entry::Assistant {
                    text: partial,
                    ts: hhmmss_now(),
                });
            } else {
                ui.streaming.clear();
            }
            ui.entries.push(Entry::Error(err));
            ui.save_history();
        }
        AgentMsg::UpdateDone(result) => {
            ui.update_running = false;
            match result {
                Ok(msg) => {
                    ui.set_toast(msg.clone());
                    ui.entries.push(Entry::System(msg));
                }
                Err(err) => {
                    ui.set_toast(err.clone());
                    ui.entries.push(Entry::Error(err));
                }
            }
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        truncate_chars(path, 32)
    } else {
        truncate_chars(
            &format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]),
            32,
        )
    }
}

fn tool_arg_hint(
    name: &str,
    value: &rig_core::serde_json::Map<String, rig_core::serde_json::Value>,
) -> String {
    let get_str = |k: &str| {
        value
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    };
    match name {
        "read" | "write" | "edit" | "delete" | "list" => {
            get_str("path").map(short_path).unwrap_or_default()
        }
        "search" => get_str("pattern")
            .map(|p| truncate_chars(p, 24))
            .unwrap_or_default(),
        "shell" => get_str("command")
            .map(|c| truncate_chars(c, 32))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{CallId, ToolFunction, ToolName};
    use rig_core::serde_json::Map;

    fn bare_ui() -> UiState {
        UiState::new(
            crate::theme::load(),
            "tester".to_string(),
            PathBuf::from("."),
        )
    }

    fn make_call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: CallId::from_wire(id),
            function: ToolFunction {
                name: ToolName::new(name).unwrap(),
                arguments: Map::new(),
                invalid_arguments: None,
            },
            native: None,
        }
    }

    fn make_result(id: &str, name: &str, is_error: bool) -> ToolResult {
        ToolResult {
            call: CallId::from_wire(id),
            name: ToolName::new(name).unwrap(),
            content: Vec::new(),
            is_error,
        }
    }

    #[test]
    fn tool_done_matches_by_call_id_out_of_order() {
        let mut ui = bare_ui();
        ui.running = true;

        apply_agent_msg(AgentMsg::ToolStart(make_call("c1", "read")), &mut ui);
        apply_agent_msg(AgentMsg::ToolStart(make_call("c2", "read")), &mut ui);
        // c1 finishes first even though c2 was pushed last.
        apply_agent_msg(AgentMsg::ToolDone(make_result("c1", "read", true)), &mut ui);

        match (&ui.entries[0], &ui.entries[1]) {
            (
                Entry::Tool {
                    done: d1,
                    is_err: e1,
                    ..
                },
                Entry::Tool {
                    done: d2,
                    is_err: e2,
                    ..
                },
            ) => {
                assert!(*d1 && *e1, "c1 should be marked done with error");
                assert!(!*d2 && !*e2, "c2 should still be running");
            }
            _ => panic!("expected two tool entries"),
        }
        assert_eq!(ui.active_tool.as_deref(), Some("read"));

        apply_agent_msg(
            AgentMsg::ToolDone(make_result("c2", "read", false)),
            &mut ui,
        );
        assert!(ui.active_tool.is_none());
    }
}
