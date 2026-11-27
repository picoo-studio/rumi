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
        "The only AIDE session tool: list/create/get/bind/history/send/answer/stop using local aide.json, never MCP. Only state what this tool actually returns (especially stage); do not invent missing fields/results. send/answer/stop success means only accepted by server, not finished and not final reply. If last_ai_message is empty/missing, never fabricate reply text. If session_id is absent in return, do not claim it exists. Never echo magic_link/token. get reads state and incremental events once; history returns one raw paginated history page. Bind the session to the task. Do not poll by default. Only when ongoing monitoring is required, yield RUMI_LOOP with kind=task, decision=continue, remaining task, and aide_wait={\"session_id\":\"...\",\"since\":0,\"timeout_ms\":600000,\"intervals_ms\":[5000,10000,30000]}; use the latest last_seq for since. The Hub tracks it asynchronously without occupying an execution slot; do not use watch/unwatch."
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
            action => super::run_async_in_new_thread(
                "AIDE 工具运行时创建失败",
                "AIDE 工具线程异常退出",
                move || async move {
                    let client = Client::configured().map_err(|error| error.to_string())?;
                    execute(&client, action)
                        .await
                        .map_err(|error| error.to_string())
                },
            ),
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
            let session_id = match non_empty(session_id) {
                Some(session_id) => {
                    client.send_prompt(&session_id, &text).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.send_prompt_with_magic_link(&magic_link, &text).await?;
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
                    client.send_answer(&session_id, &text).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client.send_answer_with_magic_link(&magic_link, &text).await?;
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

const CREATED_STAGE: &str =
    "会话已由服务端创建，尚未发送任何提示、暂无 AI 回复；需调用 send 触发执行。";
const SENT_STAGE: &str =
    "服务端已受理该提示，AIDE 尚未产出最终回复；不要据此宣称已完成，需用 get 查询最新状态与正文。";
const ANSWERED_STAGE: &str =
    "回复已由服务端受理，AIDE 将继续执行，尚未产出最终结果，需用 get 查询。";
const STOPPED_STAGE: &str =
    "停止请求已发给服务端受理，尚未回读确认会话已完全停止，需用 get 确认状态。";

const GET_AWAITING_STAGE: &str =
    "会话正在等待人工输入或决策，请将待确认问题如实转达用户后用 answer 回复。";
const GET_RUNNING_STAGE: &str = "会话仍在运行或历史尚未同步完成，暂无最终正文，请勿编造结果。";
const GET_FINAL_WITH_MESSAGE_STAGE: &str =
    "会话已结束并附有最终回复正文，请仅以 last_ai_message 为准汇报。";
const GET_FINAL_WITHOUT_MESSAGE_STAGE: &str =
    "会话处于空闲但暂无 AI 回复正文，严禁推定或编造回复内容。";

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

    #[test]
    fn get_stage_distinguishes_boundaries() {
        assert_eq!(
            get_stage(&json!({
                "effective_state":"IDLE",
                "last_ai_message":"fictional result",
                "history_pending":false
            })),
            GET_FINAL_WITH_MESSAGE_STAGE
        );
        assert_eq!(
            get_stage(&json!({
                "effective_state":"IDLE",
                "last_ai_message":"   ",
                "history_pending":false
            })),
            GET_FINAL_WITHOUT_MESSAGE_STAGE
        );
        assert_eq!(
            get_stage(&json!({
                "effective_state":"IDLE",
                "history_pending":false
            })),
            GET_FINAL_WITHOUT_MESSAGE_STAGE
        );
        assert_eq!(
            get_stage(&json!({
                "effective_state":"IDLE",
                "last_ai_message":"fictional result",
                "history_pending":true
            })),
            GET_RUNNING_STAGE
        );
        assert_eq!(
            get_stage(&json!({
                "effective_state":"STREAMING",
                "last_ai_message":"fictional result",
                "history_pending":false
            })),
            GET_RUNNING_STAGE
        );
        assert_eq!(
            get_stage(&json!({
                "effective_state":"AWAITING_USER",
                "pending_question":{"question":"fictional question"},
                "history_pending":true
            })),
            GET_AWAITING_STAGE
        );
    }

    #[test]
    fn send_answer_stop_results_keep_session_id_optional_and_redacted() {
        let with_session = send_result(Some("fictional-session"));
        assert_eq!(with_session["sent"], true);
        assert_eq!(with_session["session_id"], "fictional-session");
        assert_eq!(with_session["stage"], SENT_STAGE);

        let with_magic_link = send_result(None);
        let with_magic_link_json = with_magic_link.to_string();
        assert_eq!(with_magic_link["sent"], true);
        assert!(with_magic_link.get("session_id").is_none());
        assert!(with_magic_link.get("target").is_none());
        assert!(with_magic_link.get("magic_link").is_none());
        assert!(!with_magic_link_json.contains("ws://"));
        assert!(!with_magic_link_json.contains("wss://"));

        let answered = answer_result(Some("fictional-session"));
        assert_eq!(answered["answered"], true);
        assert_eq!(answered["session_id"], "fictional-session");
        assert_eq!(answered["stage"], ANSWERED_STAGE);

        let stopped = stop_result(Some("fictional-session"));
        assert_eq!(stopped["stopped"], true);
        assert_eq!(stopped["session_id"], "fictional-session");
        assert_eq!(stopped["stage"], STOPPED_STAGE);
    }

    #[test]
    fn description_contains_fact_boundaries() {
        let tool = Aide;
        let description = tool.description();
        assert!(description.contains("Only state what this tool actually returns"));
        assert!(description.contains("send/answer/stop success means only accepted by server"));
        assert!(description.contains("If last_ai_message is empty/missing, never fabricate reply text"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_does_not_panic_inside_multi_thread_runtime_worker() {
        let result = tokio::task::spawn(async move {
            Aide.call(&json!({"action":"fictional-action"}))
        })
        .await
        .unwrap();
        assert!(result.unwrap_err().contains("rumi_aide 参数无效"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_does_not_panic_inside_current_thread_runtime_worker() {
        let result = tokio::task::spawn(async move {
            Aide.call(&json!({"action":"fictional-action"}))
        })
        .await
        .unwrap();
        assert!(result.unwrap_err().contains("rumi_aide 参数无效"));
    }
}
