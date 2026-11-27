use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::aide::Client;

pub struct Aide;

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
    Get {
        session_id: String,
        #[serde(default)]
        since: u64,
    },
    Bind {
        task_id: String,
        session_id: String,
        #[serde(default)]
        conclusion: String,
        #[serde(default)]
        document_paths: Vec<String>,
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
        text: String,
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

impl Tool for Aide {
    fn name(&self) -> &'static str {
        "rumi_aide"
    }

    fn description(&self) -> &'static str {
        "The only AIDE session tool: list/create/get/bind/history/send/answer/stop using local aide.json, never MCP. get reads state and incremental events once; history returns one raw paginated history page. Bind the session to the task. Do not poll by default. Only when ongoing monitoring is required, yield RUMI_LOOP with kind=task, decision=continue, remaining task, and aide_wait={\"session_id\":\"...\",\"since\":0,\"timeout_ms\":600000,\"intervals_ms\":[5000,10000,30000]}; use the latest last_seq for since. The Hub tracks it asynchronously without occupying an execution slot; do not use watch/unwatch."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "action":{"type":"string","enum":["list","create","get","bind","history","send","answer","stop"]},
                "page":{"type":"integer","minimum":1},
                "size":{"type":"integer","minimum":1,"maximum":200},
                "title":{"type":"string"},
                "session_id":{"type":"string"},
                "since":{"type":"integer","minimum":0},
                "task_id":{"type":"string"},
                "conclusion":{"type":"string"},
                "document_paths":{"type":"array","items":{"type":"string"}},
                "magic_link":{"type":"string","description":"兼容字段：仅接受 ws/wss 发送通道；不要传 AIDE 页面 https 链接。"},
                "text":{"type":"string"}
            },
            "required":["action"],
            "additionalProperties":false,
            "oneOf":[
                {"properties":{"action":{"const":"list"},"size":{"maximum":100}}},
                {"properties":{"action":{"const":"create"}},"required":["title"]},
                {"properties":{"action":{"const":"get"}},"required":["session_id"]},
                {"properties":{"action":{"const":"bind"}},"required":["task_id","session_id"]},
                {"properties":{"action":{"const":"history"}},"required":["session_id"]},
                {"properties":{"action":{"const":"send"}},"required":["session_id","text"]},
                {"properties":{"action":{"const":"send"}},"required":["magic_link","text"]},
                {"properties":{"action":{"const":"answer"}},"required":["session_id","text"]},
                {"properties":{"action":{"const":"answer"}},"required":["magic_link","text"]},
                {"properties":{"action":{"const":"stop"}},"required":["session_id"]},
                {"properties":{"action":{"const":"stop"}},"required":["magic_link"]}
            ]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let action: Action = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_aide 参数无效：{error}"))?;
        match action {
            Action::Bind {
                task_id,
                session_id,
                conclusion,
                document_paths,
            } => bind_session(&task_id, &session_id, &conclusion, &document_paths),
            action => std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("AIDE 工具运行时创建失败：{error}"))?
                    .block_on(async {
                        let client = Client::configured().map_err(|error| error.to_string())?;
                        execute(&client, action)
                            .await
                            .map_err(|error| error.to_string())
                    })
            })
            .join()
            .map_err(|_| "AIDE 工具线程异常退出".to_string())?,
        }
    }
}

pub(crate) async fn call_async(args: &Value) -> Result<Value, String> {
    let action: Action = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_aide 参数无效：{error}"))?;
    match action {
        Action::Bind {
            task_id,
            session_id,
            conclusion,
            document_paths,
        } => bind_session(&task_id, &session_id, &conclusion, &document_paths),
        action => {
            let client = Client::configured().map_err(|error| error.to_string())?;
            execute(&client, action)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

pub(crate) async fn execute(client: &Client, action: Action) -> Result<Value, crate::aide::Error> {
    match action {
        Action::List { page, size } => {
            serde_json::to_value(client.list_workspace_sessions(page, size, None).await?)
                .map_err(|_| crate::aide::Error::Response)
        }
        Action::Create { title } => {
            let session = client.create_session(&title).await?;
            // create 的返回只代表服务端受理过，不代表会话已可发送；回读列表确认它真的存在。
            let confirmed = visible_in_list(client, &session.session_id).await;
            let mut body = json!({
                "session_id": session.session_id,
                "confirmed_in_list": confirmed,
                "stage": create_stage(confirmed),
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
        Action::Bind { .. } => Err(crate::aide::Error::InvalidRequest(
            "bind is a local task action",
        )),
        Action::History {
            session_id,
            page,
            size,
        } => {
            let history = client
                .get_chat_message_history(&session_id, page, size)
                .await?;
            Ok(json!({"messages":history.messages,"total":history.total}))
        }
        Action::Send {
            session_id,
            magic_link,
            text,
        } => {
            let resolved = match non_empty(session_id) {
                Some(session_id) => {
                    client.send_prompt(&session_id, &text).await?;
                    session_id
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.send_prompt_with_magic_link(&magic_link, &text).await?;
                    magic_link
                }
            };
            Ok(json!({
                "sent": true,
                "target": resolved,
                "stage": SENT_STAGE,
            }))
        }
        Action::Answer {
            session_id,
            magic_link,
            text,
        } => {
            let resolved = match non_empty(session_id) {
                Some(session_id) => {
                    client.send_answer(&session_id, &text).await?;
                    session_id
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.send_answer_with_magic_link(&magic_link, &text).await?;
                    magic_link
                }
            };
            Ok(json!({
                "answered": true,
                "target": resolved,
                "stage": ANSWERED_STAGE,
            }))
        }
        Action::Stop {
            session_id,
            magic_link,
        } => {
            let resolved = match non_empty(session_id) {
                Some(session_id) => {
                    client.interrupt(&session_id).await?;
                    session_id
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.interrupt_with_magic_link(&magic_link).await?;
                    magic_link
                }
            };
            Ok(json!({
                "stopped": true,
                "target": resolved,
                "stage": STOPPED_STAGE,
            }))
        }
    }
}

/// create 只说明服务端受理过建会话，不说明会话已可接收内容。
const SENT_STAGE: &'static str = "服务端已受理发送请求，尚未产出结果；不能证明会话已收到此句，需 get 回读确认。";
const ANSWERED_STAGE: &'static str = "回答已受理，尚未产出结果；需 get 回读确认。";
const STOPPED_STAGE: &'static str = "已发出终止请求；未回读会话，未证实已停下。";

/// 把状态翻成一句阶段描述，不给模型留空字段自己脑补。
fn create_stage(confirmed: bool) -> &'static str {
    if confirmed {
        "会话已建立并在列表中可见；尚未发送内容，暂无 AI 回复。"
    } else {
        "建会话请求已返回 session_id，但列表回读未见该会话；不能断定已创建成功，需 list 复核。"
    }
}

fn get_stage(body: &Value) -> &'static str {
    let state = body["effective_state"].as_str().unwrap_or("");
    if body["pending_question"].is_object() {
        return "等待输入：会话已抛出问题，用 answer 回复。";
    }
    match state {
        "IDLE" | "STOPPED" | "ERROR" | "LIMIT_REACHED" => {
            if body["last_ai_message"].is_string() {
                "已结束；last_ai_message 即回复正文。"
            } else {
                "已结束，但没有回复正文；无正文可报，不要推定内容。"
            }
        }
        _ => "进行中；本次没有最终正文，只能报中间事件，需再次 get。",
    }
}

/// 回读列表确认会话真的存在；查不到就如实报 false。
async fn visible_in_list(client: &Client, session_id: &str) -> bool {
    match client.list_workspace_sessions(1, 100, Some(&[session_id.to_owned()])).await {
        Ok(page) => page
            .sessions
            .iter()
            .any(|session| session.session_id == session_id),
        Err(_) => false,
    }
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

fn validated_magic_link(value: Option<String>) -> Result<String, crate::aide::Error> {
    let Some(value) = non_empty(value) else {
        return Err(crate::aide::Error::InvalidRequest(
            "send/answer/stop needs session_id or magic_link",
        ));
    };
    if value.starts_with("http://") || value.starts_with("https://") {
        return Err(crate::aide::Error::InvalidRequest(
            "不要把 AIDE 页面链接当作发送通道，请传 session_id",
        ));
    }
    if !value.starts_with("ws://") && !value.starts_with("wss://") {
        return Err(crate::aide::Error::InvalidRequest(
            "magic_link must be ws/wss",
        ));
    }
    Ok(value)
}

fn bind_session(
    task_id: &str,
    session_id: &str,
    conclusion: &str,
    document_paths: &[String],
) -> Result<Value, String> {
    let data = crate::data_dir().ok_or("缺少数据目录，无法绑定 AIDE 会话")?;
    let session = crate::aide::AideSession {
        session_id: session_id.to_string(),
        conclusion: conclusion.to_string(),
        document_paths: document_paths.to_vec(),
    };
    crate::jobs::task::bind_aide(data, task_id, &[session])
        .map_err(|error| format!("AIDE 会话绑定失败：{error}"))?;
    Ok(json!({"bound":true,"task_id":task_id,"session_id":session_id}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_action_requires_paginated_session_arguments() {
        let action: Action = serde_json::from_value(json!({
            "action":"history","session_id":"fictional-session","page":1,"size":200
        }))
        .unwrap();
        assert!(matches!(
            action,
            Action::History {
                page: 1,
                size: 200,
                ..
            }
        ));
    }

    #[test]
    fn list_get_history_use_defaults() {
        let list: Action = serde_json::from_value(json!({"action":"list"})).unwrap();
        assert!(matches!(
            list,
            Action::List {
                page: 1,
                size: 20
            }
        ));

        let get: Action = serde_json::from_value(json!({
            "action":"get","session_id":"fictional-session"
        }))
        .unwrap();
        assert!(matches!(
            get,
            Action::Get {
                since: 0,
                session_id: _
            }
        ));

        let history: Action = serde_json::from_value(json!({
            "action":"history","session_id":"fictional-session"
        }))
        .unwrap();
        assert!(matches!(
            history,
            Action::History {
                page: 1,
                size: 50,
                session_id: _
            }
        ));
    }

    #[test]
    fn magic_link_rejects_https_page_link() {
        let error = validated_magic_link(Some("https://aide.example.test/session".to_string()))
            .unwrap_err();
        assert_eq!(
            error,
            crate::aide::Error::InvalidRequest("不要把 AIDE 页面链接当作发送通道，请传 session_id")
        );
    }
}
