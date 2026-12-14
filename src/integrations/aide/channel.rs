use std::{path::Path, time::Duration};

use serde::Deserialize;
use serde_json::{json, Value};

use super::{is_session_id, Client, Config, PromptAttachment};
use crate::prompts::aide::{
    ANSWERED_STAGE, CREATED_STAGE, GET_AWAITING_STAGE, GET_FINAL_WITHOUT_MESSAGE_STAGE,
    GET_FINAL_WITH_MESSAGE_STAGE, GET_RUNNING_STAGE, SENT_STAGE, STOPPED_STAGE,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    List {
        #[serde(default = "default_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
    Create {
        title: String,
    },
    Upload {
        local_path: std::path::PathBuf,
    },
    Get {
        session_id: String,
        #[serde(default)]
        since: u64,
    },
    History {
        session_id: String,
        #[serde(default = "default_page")]
        page: u32,
        #[serde(default = "default_history_size")]
        size: u32,
    },
    Send {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        magic_link: Option<String>,
        #[serde(default)]
        text: String,
        #[serde(default)]
        attachments: Vec<PromptAttachment>,
    },
    Answer {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        magic_link: Option<String>,
        text: String,
    },
    Stop {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        magic_link: Option<String>,
    },
}

pub(crate) fn is_session_command(text: &str) -> bool {
    session_command(text).is_some()
}

pub(crate) fn session_command(text: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = command_word(text);
    let args = match prefix {
        "/aide" => rest,
        "!rumi" => match command_word(rest) {
            ("aide", args) => args,
            ("aide-reply", args) => return Some(("send", args)),
            _ => return None,
        },
        _ => return None,
    };
    Some(command_word(args))
}

fn command_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    text.split_once(char::is_whitespace).unwrap_or((text, ""))
}

#[cfg(test)]
mod session_command_tests {
    use super::*;

    #[test]
    fn aide_aliases_share_command_boundaries_and_keep_raw_arguments() {
        for prefix in ["/aide send", "!rumi  aide\tsend", "!rumi aide-reply"] {
            let input = format!("{prefix}\tSES_123456  原文\n第二行 ");
            assert_eq!(
                session_command(&input),
                Some(("send", "SES_123456  原文\n第二行 "))
            );
        }
        assert_eq!(session_command("/aide"), Some(("", "")));
        assert!(!is_session_command("/aide-other"));
        assert!(!is_session_command("!rumi aide-sessions"));
    }
}

pub(crate) async fn call(args: Value, data: &Path) -> Result<Value, String> {
    let action: Action =
        serde_json::from_value(args).map_err(|error| format!("AIDE 通道参数无效：{error}"))?;
    let client = Config::load_from_dir(data)
        .and_then(|config| Client::new(config, Duration::from_secs(30)))
        .map_err(|error| error.to_string())?;
    execute(&client, action, data, None)
        .await
        .map_err(|error| error.to_string())
}

impl Action {
    pub(crate) async fn run_in_session(
        self,
        data: &Path,
        workspace: &Path,
    ) -> Result<Value, String> {
        let target = match &self {
            Self::Send {
                session_id,
                magic_link,
                ..
            }
            | Self::Answer {
                session_id,
                magic_link,
                ..
            } => Some((session_id, magic_link, None)),
            Self::Stop {
                session_id,
                magic_link,
            } => Some((session_id, magic_link, Some("stop"))),
            _ => None,
        };
        if let Some((id, link, operation)) = target {
            let id = id
                .as_deref()
                .filter(|id| link.is_none() && is_session_id(id))
                .ok_or("请使用 SES_<会话号>，不要粘贴链接")?;
            if let Some(operation) = operation {
                refuse_interaction_if_bound(data, id, operation)
                    .map_err(|error| error.to_string())?;
            }
        }
        let timeout = Duration::from_secs(30);
        let client = Config::load_from_dir(data)
            .and_then(|config| Client::new(config, timeout))
            .map_err(|error| error.to_string())?;
        let delivery = target.is_some();
        let read = matches!(
            self,
            Self::List { .. } | Self::Get { .. } | Self::History { .. }
        );
        let result = tokio::time::timeout(timeout, execute(&client, self, data, Some(workspace)))
            .await
            .map_err(|_| {
                if delivery {
                    "等待 AIDE 回执超时；请先查原会话，勿直接重发"
                } else if read {
                    "AIDE 查询超时"
                } else {
                    "等待 AIDE 回执超时；请先核对 AIDE 状态，勿直接重试写入"
                }
            })?;
        result.map_err(|error| {
            if delivery {
                format!("未确认送达：{error}；请先查原会话，勿直接重发")
            } else {
                error.to_string()
            }
        })
    }
}

async fn execute(
    client: &Client,
    action: Action,
    data: &Path,
    session_workspace: Option<&Path>,
) -> Result<Value, crate::integrations::aide::Error> {
    match action {
        Action::List { page, size } => {
            if session_workspace.is_some() {
                return client.readonly_list_sessions(page, size).await;
            }
            serde_json::to_value(client.list_workspace_sessions(page, size, None).await?)
                .map_err(|_| crate::integrations::aide::Error::Response)
        }
        Action::Create { title } => {
            let session = client.create_session(&title).await?;
            let mut body = json!({
                "session_id": session.session_id,
                "stage": CREATED_STAGE,
            });
            if session.magic_link.is_some() {
                body["has_magic_link"] = json!(true);
            }
            Ok(body)
        }
        Action::Get { session_id, since } => {
            let mut body = client.get_aide_session(&session_id, since).await?;
            body["stage"] = json!(get_stage(&body));
            Ok(body)
        }
        Action::Upload { local_path } => {
            let cwd = match session_workspace {
                Some(workspace) => workspace.to_path_buf(),
                None => std::env::current_dir().map_err(|_| {
                    crate::integrations::aide::Error::InvalidRequest("无法取得 Rumi 当前工作目录")
                })?,
            };
            let receipt = client
                .upload_attachment(&cwd, &local_path, session_workspace.map(|_| data))
                .await?;
            serde_json::to_value(receipt).map_err(|_| crate::integrations::aide::Error::Response)
        }
        Action::History {
            session_id,
            page,
            size,
        } => {
            if session_workspace.is_some() {
                client.readonly_history(&session_id, page, size).await
            } else {
                client.condensed_history(&session_id, page, size).await
            }
        }
        Action::Send {
            session_id,
            magic_link,
            text,
            attachments,
        } => {
            if let Some(session_id) = non_empty(session_id.clone()) {
                // 人工 CLI 可初始化挂卡会话；会话 lane 不代任务发信。
                if let Some(task_id) = bound_task_or_refuse(data, &session_id, "send")? {
                    if session_workspace.is_some() {
                        return Err(bound_refusal(&task_id, "send"));
                    }
                    let claim = FirstPromptClaim::take(&session_id)
                        .ok_or_else(|| bound_refusal(&task_id, "send"))?;
                    let sent = client.has_user_message(&session_id).await.map_err(|error| {
                        crate::integrations::aide::Error::Rejected(format!(
                            "无法确认 AIDE 会话里是否已发过指令：{error}；拒绝 send"
                        ))
                    });
                    match sent {
                        Ok(false) => {
                            client.send_prompt(&session_id, &text, &attachments).await?;
                            claim.keep();
                            return Ok(send_result(Some(&session_id)));
                        }
                        Ok(true) => {
                            claim.keep();
                            return Err(bound_refusal(&task_id, "send"));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            let session_id = match non_empty(session_id) {
                Some(session_id) => {
                    client.send_prompt(&session_id, &text, &attachments).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client
                        .send_prompt_with_magic_link(&magic_link, &text, &attachments)
                        .await?;
                    None
                }
            };
            Ok(send_result(session_id.as_deref()))
        }
        Action::Answer {
            session_id,
            magic_link,
            text,
        } => {
            let session_id = match non_empty(session_id) {
                Some(session_id) => {
                    refuse_interaction_if_bound(data, &session_id, "answer")?;
                    client.send_answer(&session_id, &text).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client
                        .send_answer_with_magic_link(&magic_link, &text)
                        .await?;
                    None
                }
            };
            Ok(answer_result(session_id.as_deref()))
        }
        Action::Stop {
            session_id,
            magic_link,
        } => {
            let session_id = match non_empty(session_id) {
                Some(session_id) => {
                    client.interrupt(&session_id).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.interrupt_with_magic_link(&magic_link).await?;
                    None
                }
            };
            Ok(stop_result(session_id.as_deref()))
        }
    }
}

/// 本进程内每个挂任务的会话只放行一次首条指令；发送失败或查不清时释放，允许重试。
struct FirstPromptClaim {
    session_id: String,
    keep: bool,
}

fn first_prompt_claims() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static CLAIMS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}

impl FirstPromptClaim {
    fn take(session_id: &str) -> Option<Self> {
        let mut claims = first_prompt_claims()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        claims.insert(session_id.to_string()).then(|| Self {
            session_id: session_id.to_string(),
            keep: false,
        })
    }

    fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for FirstPromptClaim {
    fn drop(&mut self) {
        if !self.keep {
            first_prompt_claims()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.session_id);
        }
    }
}

fn refuse_interaction_if_bound(
    data: &Path,
    session_id: &str,
    action: &str,
) -> Result<(), crate::integrations::aide::Error> {
    match bound_task_or_refuse(data, session_id, action)? {
        Some(task_id) => Err(bound_refusal(&task_id, action)),
        None => Ok(()),
    }
}

/// 会话挂在哪个任务上；查不清时直接拒绝，避免误放行。
fn bound_task_or_refuse(
    data: &Path,
    session_id: &str,
    action: &str,
) -> Result<Option<String>, crate::integrations::aide::Error> {
    crate::ledger::task::aide_bound_task(data, session_id).map_err(|error| {
        crate::integrations::aide::Error::Rejected(format!(
            "无法确认 AIDE 会话是否已挂任务：{error}；拒绝 {action}，请在 Ruminations 确认任务关联状态"
        ))
    })
}

fn bound_refusal(task_id: &str, action: &str) -> crate::integrations::aide::Error {
    crate::integrations::aide::Error::Rejected(format!(
        "AIDE 会话已挂到任务 {task_id}，不能用 {action}；请在 Ruminations 的原任务中操作"
    ))
}

fn get_stage(body: &Value) -> &'static str {
    let state = body["effective_state"].as_str().unwrap_or("");
    if state.starts_with("AWAITING_") || has_pending_question(&body["pending_question"]) {
        return GET_AWAITING_STAGE;
    }

    if state == "STREAMING" || body["history_pending"].as_bool().unwrap_or(false) {
        return GET_RUNNING_STAGE;
    }

    if is_terminal_state(state) {
        return if has_non_empty_string(&body["last_ai_message"]) {
            GET_FINAL_WITH_MESSAGE_STAGE
        } else {
            GET_FINAL_WITHOUT_MESSAGE_STAGE
        };
    }

    GET_RUNNING_STAGE
}

fn is_terminal_state(state: &str) -> bool {
    matches!(state, "IDLE" | "STOPPED" | "ERROR" | "LIMIT_REACHED")
}

fn has_non_empty_string(value: &Value) -> bool {
    value
        .as_str()
        .map(|text| !text.trim().is_empty())
        .unwrap_or(false)
}

fn has_pending_question(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Bool(flag) => *flag,
        Value::Number(_) => true,
    }
}

fn send_result(session_id: Option<&str>) -> Value {
    let mut body = json!({
        "sent": true,
        "stage": SENT_STAGE,
    });
    if let Some(session_id) = session_id {
        body["session_id"] = json!(session_id);
    }
    body
}

fn answer_result(session_id: Option<&str>) -> Value {
    let mut body = json!({
        "answered": true,
        "stage": ANSWERED_STAGE,
    });
    if let Some(session_id) = session_id {
        body["session_id"] = json!(session_id);
    }
    body
}

fn stop_result(session_id: Option<&str>) -> Value {
    let mut body = json!({
        "stopped": true,
        "stage": STOPPED_STAGE,
    });
    if let Some(session_id) = session_id {
        body["session_id"] = json!(session_id);
    }
    body
}

fn default_page() -> u32 {
    1
}

fn default_list_size() -> u32 {
    20
}

fn default_history_size() -> u32 {
    50
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn validated_magic_link(value: Option<String>) -> Result<String, crate::integrations::aide::Error> {
    let Some(value) = non_empty(value) else {
        return Err(crate::integrations::aide::Error::InvalidRequest(
            "send/answer/stop needs session_id or magic_link",
        ));
    };
    if value.starts_with("http://") || value.starts_with("https://") {
        return Err(crate::integrations::aide::Error::InvalidRequest(
            "不要把 AIDE 页面链接当作发送通道，请传 session_id",
        ));
    }
    if !value.starts_with("ws://") && !value.starts_with("wss://") {
        return Err(crate::integrations::aide::Error::InvalidRequest(
            "magic_link must be ws/wss",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_arguments_accept_an_attachment_without_text() {
        let action: Action = serde_json::from_value(json!({
            "action":"send",
            "session_id":"SES_123456",
            "attachments":[{"type":"file","path":"docs/report.csv"}]
        }))
        .unwrap();
        assert!(matches!(
            action,
            Action::Send { text, attachments, .. }
                if text.is_empty() && matches!(attachments.as_slice(), [PromptAttachment::File { path, .. }] if path == "docs/report.csv")
        ));
    }
}
