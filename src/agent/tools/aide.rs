use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::aide::Client;

pub struct Aide;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    List {
        page: u32,
        size: u32,
    },
    Create {
        title: String,
    },
    Get {
        session_id: String,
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
        page: u32,
        size: u32,
    },
    Send {
        magic_link: String,
        text: String,
    },
    Answer {
        magic_link: String,
        text: String,
    },
    Stop {
        magic_link: String,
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
                "magic_link":{"type":"string","description":"Use the exact magic_link returned by create; do not print it in chat."},
                "text":{"type":"string"}
            },
            "required":["action"],
            "additionalProperties":false,
            "oneOf":[
                {"properties":{"action":{"const":"list"},"size":{"maximum":100}},"required":["page","size"]},
                {"properties":{"action":{"const":"create"}},"required":["title"]},
                {"properties":{"action":{"const":"get"}},"required":["session_id","since"]},
                {"properties":{"action":{"const":"bind"}},"required":["task_id","session_id"]},
                {"properties":{"action":{"const":"history"}},"required":["session_id","page","size"]},
                {"properties":{"action":{"const":"send"}},"required":["magic_link","text"]},
                {"properties":{"action":{"const":"answer"}},"required":["magic_link","text"]},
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
            Ok(json!({"session_id":session.session_id,"magic_link":session.magic_link}))
        }
        Action::Get { session_id, since } => client.get_aide_session(&session_id, since).await,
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
        Action::Send { magic_link, text } => {
            client.send_prompt(&magic_link, &text).await?;
            Ok(json!({"sent":true}))
        }
        Action::Answer { magic_link, text } => {
            client.send_answer(&magic_link, &text).await?;
            Ok(json!({"answered":true}))
        }
        Action::Stop { magic_link } => {
            client.interrupt(&magic_link).await?;
            Ok(json!({"stopped":true}))
        }
    }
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
        assert!(serde_json::from_value::<Action>(json!({
            "action":"history","session_id":"fictional-session","page":1
        }))
        .is_err());
    }
}
