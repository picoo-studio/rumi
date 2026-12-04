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
        "管理 AIDE 会话和消息。绑定任务的会话只在还没发过消息时允许 send 一次，之后 send／answer 会被拒；任务卡的待确认项走 rumi_task.answer。create 只收 title；answer 自动带 question_id，不在待确认状态或与选项不符时直接报错，别重试。工具返回不代表工作已完成。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "action":{"type":"string","enum":["list","create","get","history","send","answer","stop"]},
                "page":{"type":"integer","minimum":1},
                "size":{"type":"integer","minimum":1,"maximum":200},
                "title":{"type":"string"},
                "session_id":{"type":"string"},
                "since":{"type":"integer","minimum":0},
                "text":{"type":"string"}
            },
            "required":["action"],
            "additionalProperties":false,
            "oneOf":[
                {"properties":{"action":{"const":"list"},"size":{"maximum":100}}},
                {"properties":{"action":{"const":"create"}},"required":["title"]},
                {"properties":{"action":{"const":"get"}},"required":["session_id"]},
                {"properties":{"action":{"const":"history"}},"required":["session_id"]},
                {"properties":{"action":{"const":"send"}},"required":["session_id","text"]},
                {"properties":{"action":{"const":"answer"}},"required":["session_id","text"]},
                {"properties":{"action":{"const":"stop"}},"required":["session_id"]}
            ]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        self.call_task(args, None)
    }

    fn call_task(&self, args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
        let action: Action = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_aide 参数无效：{error}"))?;
        let task_ctx = task_ctx.map(str::to_string);
        super::run_async_in_new_thread(
            "AIDE 工具运行时创建失败",
            "AIDE 工具线程异常退出",
            move || async move {
                let client = Client::configured().map_err(|error| error.to_string())?;
                execute_with_task(&client, action, task_ctx.as_deref(), crate::data_dir())
                    .await
                    .map_err(|error| error.to_string())
            },
        )
    }
}

pub(crate) async fn call_async(args: &Value) -> Result<Value, String> {
    call_async_task(args, None).await
}

pub(crate) async fn call_async_task(args: &Value, task_ctx: Option<&str>) -> Result<Value, String> {
    let action: Action = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_aide 参数无效：{error}"))?;
    let client = Client::configured().map_err(|error| error.to_string())?;
    execute_with_task(&client, action, task_ctx, crate::data_dir())
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn execute_with_task(
    client: &Client,
    action: Action,
    task_ctx: Option<&str>,
    data: Option<&std::path::Path>,
) -> Result<Value, crate::aide::Error> {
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
            if let Some(task_id) = task_ctx.map(str::trim).filter(|id| !id.is_empty()) {
                if let Some(data) = data {
                    attach_created_session_to_task(data, task_id, &session.session_id, &mut body);
                }
            }
            Ok(body)
        }
        Action::Get { session_id, since } => {
            let mut body = client.get_aide_session(&session_id, since).await?;
            body["stage"] = json!(get_stage(&body));
            Ok(body)
        }
        Action::History {
            session_id,
            page,
            size,
        } => {
            let history = client
                .get_chat_message_history(&session_id, page, size)
                .await?;
            let mut body =
                crate::aide::condense_history(&history.messages, crate::aide::HISTORY_MAX_CHARS);
            body["total"] = json!(history.total);
            body["page"] = json!(page);
            body["size"] = json!(size);
            Ok(body)
        }
        Action::Send {
            session_id,
            magic_link,
            text,
        } => {
            if let Some(session_id) = non_empty(session_id.clone()) {
                // 挂到任务的会话只放行第一条指令：我们这边还没发过消息，且本进程没放行过。
                if let Some(task_id) = bound_task_or_refuse(data, &session_id, "send")? {
                    let claim = FirstPromptClaim::take(&session_id)
                        .ok_or_else(|| bound_refusal(&task_id, "send"))?;
                    let sent = client.has_user_message(&session_id).await.map_err(|error| {
                        crate::aide::Error::Rejected(format!(
                            "无法确认 AIDE 会话里是否已发过指令：{error}；拒绝 rumi_aide.send"
                        ))
                    });
                    match sent {
                        Ok(false) => {
                            client.send_prompt(&session_id, &text).await?;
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
                    client.send_prompt(&session_id, &text).await?;
                    Some(session_id)
                }
                None => {
                    let magic_link = validated_magic_link(magic_link)?;
                    client
                        .send_prompt_with_magic_link(&magic_link, &text)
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
    data: Option<&std::path::Path>,
    session_id: &str,
    action: &str,
) -> Result<(), crate::aide::Error> {
    match bound_task_or_refuse(data, session_id, action)? {
        Some(task_id) => Err(bound_refusal(&task_id, action)),
        None => Ok(()),
    }
}

/// 会话挂在哪个任务上；查不清时直接拒绝，避免误放行。
fn bound_task_or_refuse(
    data: Option<&std::path::Path>,
    session_id: &str,
    action: &str,
) -> Result<Option<String>, crate::aide::Error> {
    let Some(data) = data else {
        return Ok(None);
    };
    crate::dispatch_log::task::aide_bound_task(data, session_id).map_err(|error| {
        crate::aide::Error::Rejected(format!(
            "无法确认 AIDE 会话是否已挂任务：{error}；拒绝 rumi_aide.{action}，请在 Ruminations 确认任务关联状态"
        ))
    })
}

fn bound_refusal(task_id: &str, action: &str) -> crate::aide::Error {
    crate::aide::Error::Rejected(format!(
        "AIDE 会话已挂到任务 {task_id}，不能用 rumi_aide.{action}；第一条指令已发出后，任务待确认项用 rumi_task.answer，AIDE 追问请由用户在 Ruminations 回复"
    ))
}

fn attach_created_session_to_task(
    data: &std::path::Path,
    task_id: &str,
    session_id: &str,
    body: &mut Value,
) {
    let bound = crate::dispatch_log::task::bind_aide(
        data,
        task_id,
        &[crate::aide::AideSession {
            session_id: session_id.to_string(),
            conclusion: String::new(),
            document_paths: Vec::new(),
        }],
    );
    match bound {
        Ok(()) => {
            body["bound_task_id"] = json!(task_id);
        }
        Err(error) => {
            body["bind_warning"] = json!(format!("自动绑定任务 {task_id} 失败：{error}"));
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
        assert!(matches!(list, Action::List { page: 1, size: 20 }));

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
        // 描述可以改措辞，但事实边界（被拒条件、返回不代表完成）不能丢。
        assert!(description.contains("send 一次"), "{description}");
        assert!(description.contains("会被拒"), "{description}");
        assert!(description.contains("不代表工作已完成"), "{description}");
        let schema = tool.parameters().to_string();
        assert!(!schema.contains("magic_link"), "{schema}");
        assert!(schema.contains("session_id"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_does_not_panic_inside_multi_thread_runtime_worker() {
        let result =
            tokio::task::spawn(async move { Aide.call(&json!({"action":"fictional-action"})) })
                .await
                .unwrap();
        assert!(result.unwrap_err().contains("rumi_aide 参数无效"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn call_does_not_panic_inside_current_thread_runtime_worker() {
        let result =
            tokio::task::spawn(async move { Aide.call(&json!({"action":"fictional-action"})) })
                .await
                .unwrap();
        assert!(result.unwrap_err().contains("rumi_aide 参数无效"));
    }

    #[test]
    fn attach_created_session_binds_task_and_warns_on_missing_task() {
        let data = crate::test_util::scratch();
        let record = crate::dispatch_log::task::TaskRecord {
            id: "fictional-task".into(),
            ..Default::default()
        };
        crate::dispatch_log::task::save(&data, &record).unwrap();

        let mut ok_body = json!({"session_id": "aide-sess-1"});
        attach_created_session_to_task(&data, "fictional-task", "aide-sess-1", &mut ok_body);
        assert_eq!(ok_body["bound_task_id"], "fictional-task");
        assert!(ok_body.get("bind_warning").is_none());
        let reloaded = crate::dispatch_log::task::load(&data, "fictional-task").unwrap();
        assert!(reloaded
            .aide_sessions
            .iter()
            .any(|s| s.session_id == "aide-sess-1"));

        let mut warn_body = json!({"session_id": "aide-sess-2"});
        attach_created_session_to_task(&data, "missing-task", "aide-sess-2", &mut warn_body);
        assert_eq!(warn_body["session_id"], "aide-sess-2");
        assert!(warn_body.get("bound_task_id").is_none());
        assert!(warn_body["bind_warning"]
            .as_str()
            .unwrap_or("")
            .contains("自动绑定任务 missing-task 失败"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn send_refuses_when_session_is_bound_to_a_task() {
        let data = crate::test_util::scratch();
        let record = crate::dispatch_log::task::TaskRecord {
            id: "fictional-task".into(),
            aide_sessions: vec![crate::aide::AideSession {
                session_id: "fictional-aide-session".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::dispatch_log::task::save(&data, &record).unwrap();
        for action in ["send", "answer"] {
            let error =
                refuse_interaction_if_bound(Some(data.as_path()), "fictional-aide-session", action)
                    .unwrap_err();
            let message = error.to_string();
            assert!(message.contains("fictional-task"), "{message}");
            assert!(
                message.contains(&format!("rumi_aide.{action}")),
                "{message}"
            );
        }
        assert!(
            refuse_interaction_if_bound(Some(data.as_path()), "unbound-session", "send").is_ok()
        );
        assert!(
            refuse_interaction_if_bound(Some(data.as_path()), "unbound-session", "answer").is_ok()
        );
        std::fs::remove_dir_all(data).unwrap();
    }
}
