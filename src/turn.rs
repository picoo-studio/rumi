//! Shared Rig turn streaming for TUI and headless execution.

use std::{io::Write, path::PathBuf, sync::Arc};

use futures::StreamExt;
use rig::memory::recent::{TokenBudget, view};
use rig_agent::agent::{Agent, MultiTurnStreamItem};
use rig_core::message::{Message, Text, ToolCall, ToolResult, UserContent};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;

pub(crate) enum AgentMsg {
    TextDelta(String),
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    Finished { output: String, messages: Vec<Message> },
    Failed(String),
    UpdateDone(Result<String, String>),
    BrowserOpenFailed(String),
}

const MAX_PROVIDER_RETRIES: usize = 2;

pub(crate) fn strip_historical_images(history: Vec<Message>) -> Vec<Message> {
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
    lower.contains("provider finish_reason: error") || lower.contains("stream ended without final response")
}

pub(crate) fn request_history(messages: &[Message]) -> Vec<Message> {
    let budget = std::env::var("RUMI_CONTEXT_TOKENS").ok().and_then(|s| s.parse().ok()).unwrap_or(64_000usize);
    let wrapped: Vec<Arc<Message>> = messages.iter().cloned().map(Arc::new).collect();
    strip_historical_images(view(&wrapped, &TokenBudget::new(budget)).iter().map(|m| (**m).clone()).collect())
}

pub(crate) async fn run(agent: &Agent, user_msg: Message, history: Vec<Message>, tx: &mpsc::UnboundedSender<AgentMsg>) {
    for attempt in 0..=MAX_PROVIDER_RETRIES {
        let mut stream = agent.prompt(user_msg.clone()).history(history.clone()).stream();
        let mut saw_output = false;
        let mut saw_tool = false;
        let mut retry_reason: Option<String> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text { text, .. }))) => {
                    if !text.is_empty() {
                        saw_output = true;
                    }
                    let _ = tx.send(AgentMsg::TextDelta(text));
                }
                Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                    saw_tool = true;
                    let _ = tx.send(AgentMsg::ToolStart(tool_call));
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                    let _ = tx.send(AgentMsg::ToolDone(tool_result));
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let _ = tx.send(AgentMsg::Retried);
                }
                Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                    let output = resp.output();
                    let _ = tx.send(AgentMsg::Finished { output, messages: resp.messages });
                    return;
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
    writeln!(fh, "[{}] {}\n{:#?}\n---", chrono_free_timestamp(), err, err).ok()?;
    Some(path)
}

fn chrono_free_timestamp() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::{DocumentSourceKind, Image, ImageMediaType};

    #[derive(Debug)]
    struct DummyErr {
        msg: &'static str,
        src: Option<Box<DummyErr>>,
    }
    impl std::fmt::Display for DummyErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.msg)
        }
    }
    impl std::error::Error for DummyErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.src.as_deref().map(|e| e as _)
        }
    }

    #[test]
    fn strip_historical_images_replaces_only_images() {
        let hist = vec![Message::User {
            content: vec![
                UserContent::Text(Text::new("look at this")),
                UserContent::Image(Image { data: DocumentSourceKind::Raw(vec![1, 2, 3, 4]), media_type: Some(ImageMediaType::PNG), ..Default::default() }),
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
        assert!(is_retryable_provider_error(
            "ResponseError: the provider failed the turn without an answer: Provider finish_reason: error"
        ));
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
}
