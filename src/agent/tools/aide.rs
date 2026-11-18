use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::aide::Client;

pub struct Aide;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    List { page: u32, size: u32 },
    Create { title: String },
    Get { session_id: String, since: u64 },
    Send { magic_link: String, text: String },
    Answer { magic_link: String, text: String },
    Stop { magic_link: String },
}

impl Tool for Aide {
    fn name(&self) -> &'static str {
        "rumi_aide"
    }

    fn description(&self) -> &'static str {
        "Native AIDE list/create/get/send/answer/stop using local aide.json, never MCP. Bind each new session to the current task with rumi evidence put before sending; get returns last_seq for incremental reads. For waiting, yield aide_wait to the existing Hub polling loop. No watch/unwatch; skill and editor tools remain on the bridge."
    }

    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "action":{"type":"string","enum":["list","create","get","send","answer","stop"]},
                "page":{"type":"integer","minimum":1},
                "size":{"type":"integer","minimum":1,"maximum":100},
                "title":{"type":"string"},
                "session_id":{"type":"string"},
                "since":{"type":"integer","minimum":0},
                "magic_link":{"type":"string","description":"Use the exact magic_link returned by create; do not print it in chat."},
                "text":{"type":"string"}
            },
            "required":["action"],
            "additionalProperties":false,
            "oneOf":[
                {"properties":{"action":{"const":"list"}},"required":["page","size"]},
                {"properties":{"action":{"const":"create"}},"required":["title"]},
                {"properties":{"action":{"const":"get"}},"required":["session_id","since"]},
                {"properties":{"action":{"const":"send"}},"required":["magic_link","text"]},
                {"properties":{"action":{"const":"answer"}},"required":["magic_link","text"]},
                {"properties":{"action":{"const":"stop"}},"required":["magic_link"]}
            ]
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let action: Action = serde_json::from_value(args.clone())
            .map_err(|error| format!("rumi_aide 参数无效：{error}"))?;
        std::thread::spawn(move || {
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
        .map_err(|_| "AIDE 工具线程异常退出".to_string())?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aide_native_tool_rejects_bridge_actions_and_overrides_before_execution() {
        for args in [
            json!({"action":"watch","session_id":"fictional"}),
            json!({"action":"unwatch","session_id":"fictional"}),
            json!({"action":"get","session_id":"fictional","since":0,"env":"prod"}),
            json!({"action":"send","magic_link":"fictional"}),
        ] {
            assert!(serde_json::from_value::<Action>(args.clone()).is_err());
            assert!(Aide
                .call(&args)
                .unwrap_err()
                .starts_with("rumi_aide 参数无效"));
        }
        let definitions = super::super::advertised_for(&crate::agent::perm::default_policy());
        assert!(definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "rumi_aide"));
        assert!(!definitions.to_string().contains("max-bridge"));
    }
}
