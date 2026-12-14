use std::{collections::BTreeSet, path::PathBuf, process::Stdio, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

use super::Tool;

pub(super) const NAME: &str = "rumi_langfuse";
const PAGE_SIZE: &str = "20";
const OUTPUT_LIMIT: u64 = 64 * 1024;

pub(super) struct Langfuse {
    env_file: PathBuf,
}

impl Langfuse {
    pub(super) fn configured() -> Option<Self> {
        let env_file = crate::data_dir()?.join("integrations/langfuse.env");
        env_file.is_file().then_some(Self { env_file })
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    ListSessions {
        user_id: String,
        from_start_time: String,
        to_start_time: Option<String>,
        cursor: Option<String>,
    },
    GetSession {
        session_id: String,
        #[serde(default)]
        include_io: bool,
        cursor: Option<String>,
    },
}

impl Query {
    fn flags(&self) -> Result<Vec<String>, String> {
        let mut flags = Vec::new();
        let mut push = |name: &str, value: &str| {
            if value.trim().is_empty() || value.len() > 4096 || value.chars().any(char::is_control)
            {
                return Err(format!("Invalid Langfuse query value: {name}"));
            }
            flags.push(format!("--{name}={value}"));
            Ok(())
        };
        let (fields, cursor) = match self {
            Self::ListSessions {
                user_id,
                from_start_time,
                to_start_time,
                cursor,
            } => {
                push("user-id", user_id)?;
                push("from-start-time", from_start_time)?;
                if let Some(to_start_time) = to_start_time {
                    push("to-start-time", to_start_time)?;
                }
                ("core,basic", cursor)
            }
            Self::GetSession {
                session_id,
                include_io,
                cursor,
            } => {
                push("session-id", session_id)?;
                (
                    if *include_io {
                        "core,basic,io"
                    } else {
                        "core,basic"
                    },
                    cursor,
                )
            }
        };
        if let Some(cursor) = cursor {
            push("cursor", cursor)?;
        }
        push("fields", fields)?;
        Ok(flags)
    }

    fn project(&self, bytes: &[u8]) -> Result<Value, String> {
        let envelope: Value =
            serde_json::from_slice(bytes).map_err(|_| "Langfuse CLI returned invalid JSON")?;
        if envelope["status"].as_u64() != Some(200) {
            return Err("Langfuse did not return HTTP 200".into());
        }
        let data = envelope["body"]["data"]
            .as_array()
            .ok_or("Langfuse response is missing observations")?;
        let cursor = match &envelope["body"]["meta"]["cursor"] {
            Value::Null => None,
            Value::String(cursor) if !cursor.is_empty() => Some(cursor),
            _ => return Err("Langfuse response contains an invalid cursor".into()),
        };
        match self {
            Self::ListSessions { .. } => {
                let ids: BTreeSet<_> = data
                    .iter()
                    .filter_map(|row| row["sessionId"].as_str())
                    .filter(|id| !id.is_empty())
                    .collect();
                Ok(json!({ "session_ids": ids, "next_cursor": cursor }))
            }
            Self::GetSession {
                session_id,
                include_io,
                ..
            } => {
                let mut observations = Vec::with_capacity(data.len());
                for row in data {
                    if row["sessionId"].as_str() != Some(session_id.as_str()) {
                        return Err(
                            "Langfuse returned an observation outside the requested session".into(),
                        );
                    }
                    let mut observation = json!({
                        "id": row["id"],
                        "trace_id": row["traceId"],
                        "name": row["name"],
                        "type": row["type"],
                        "level": row["level"],
                        "start_time": row["startTime"],
                        "end_time": row["endTime"],
                    });
                    if *include_io {
                        observation["input"] = row["input"].clone();
                        observation["output"] = row["output"].clone();
                    }
                    observations.push(observation);
                }
                Ok(json!({
                    "session_id": session_id, "observations": observations, "next_cursor": cursor
                }))
            }
        }
    }
}

impl Tool for Langfuse {
    fn name(&self) -> &'static str {
        NAME
    }

    fn description(&self) -> &'static str {
        "Read Langfuse sessions. List IDs by user and time or get observations by session ID. Fetch input/output only when explicitly requested. Follow next_cursor even on an empty page."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "required": ["action"],
            "additionalProperties": false,
            "properties": {
                "action": {"enum": ["list_sessions", "get_session"]},
                "user_id": {"type": "string", "description": "Required for list_sessions."},
                "from_start_time": {"type": "string", "description": "Required for list_sessions; ISO 8601 with timezone."},
                "to_start_time": {"type": "string", "description": "Optional exclusive end, ISO 8601 with timezone."},
                "session_id": {"type": "string", "description": "Required for get_session."},
                "include_io": {"type": "boolean", "description": "get_session only; false unless explicitly requested."},
                "cursor": {"type": "string", "description": "next_cursor from a previous page of the same query."}
            }
        })
    }

    fn call(&self, args: &Value) -> Result<Value, String> {
        let query: Query = serde_json::from_value(args.clone())
            .map_err(|_| "Invalid Langfuse query: use list_sessions or get_session with their required fields")?;
        let flags = query.flags()?;
        let env_file = self.env_file.clone();
        super::run_async_in_new_thread(
            "Cannot create Langfuse runtime",
            "Langfuse worker failed",
            || async move {
                let bytes = tokio::time::timeout(Duration::from_secs(10), execute(env_file, flags))
                    .await
                    .map_err(|_| "Langfuse query timed out")??;
                query.project(&bytes)
            },
        )
    }
}

async fn execute(env_file: PathBuf, flags: Vec<String>) -> Result<Vec<u8>, String> {
    let path = std::env::var_os("PATH").ok_or("Runner PATH is not set")?;
    let mut child = Command::new("langfuse")
        .env_clear()
        .env("PATH", path)
        .arg("--env")
        .arg(env_file)
        .args([
            "--timeout",
            "8000",
            "api",
            "observations",
            "list",
            "--limit",
            PAGE_SIZE,
            "--json",
        ])
        .args(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Cannot start Langfuse CLI on this runner: {error}"))?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .ok_or("Langfuse CLI stdout is unavailable")?
        .take(OUTPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("Cannot read Langfuse CLI output: {error}"))?;
    if bytes.len() as u64 > OUTPUT_LIMIT {
        return Err("Langfuse output exceeded 64 KiB; retry without input/output".into());
    }
    let status = child
        .wait()
        .await
        .map_err(|error| format!("Cannot wait for Langfuse CLI: {error}"))?;
    if !status.success() {
        return Err(format!(
            "Langfuse CLI failed ({status}); check runner configuration, credentials or deployment"
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent::tools::Registry, security::perm::Policy};

    #[test]
    fn configured_tool_requires_an_explicit_allowlist_entry() {
        let mut registry = Registry::new();
        registry.register(Langfuse {
            env_file: "unused".into(),
        });
        for policy in [
            Policy::AllowAll,
            Policy::AllowList {
                patterns: vec!["rumi_*".into()],
            },
        ] {
            assert!(registry.definitions(&policy).is_empty());
            let result = super::super::invoke(&registry, &policy, NAME, &json!({}), None);
            assert_eq!(result.text, format!("工具未获授权: {NAME}"));
        }
        let policy = Policy::AllowList {
            patterns: vec![NAME.into()],
        };
        assert_eq!(registry.definitions(&policy)[0]["name"], NAME);
    }

    #[test]
    fn only_structured_read_queries_are_accepted() {
        for args in [
            json!({"action":"delete"}),
            json!({"action":"list_sessions","user_id":"alice"}),
            json!({"action":"get_session","session_id":"one","host":"https://example.com"}),
            json!({"action":"list_sessions","user_id":"alice","from_start_time":"2026-12-14T00:00:00+08:00","include_io":true}),
        ] {
            assert!(serde_json::from_value::<Query>(args).is_err());
        }
        let query: Query =
            serde_json::from_value(json!({"action":"get_session","session_id":"--curl"})).unwrap();
        assert_eq!(
            query.flags().unwrap(),
            ["--session-id=--curl", "--fields=core,basic"]
        );
    }

    #[test]
    fn list_projects_session_ids_without_payloads_and_preserves_cursor() {
        let query = Query::ListSessions {
            user_id: "alice".into(),
            from_start_time: "2026-12-14T00:00:00+08:00".into(),
            to_start_time: None,
            cursor: None,
        };
        let response = br#"{"status":200,"body":{"data":[{"sessionId":"one","input":"private"},{"sessionId":"one"},{"sessionId":null}],"meta":{"cursor":"next"}}}"#;
        assert_eq!(
            query.project(response).unwrap(),
            json!({"session_ids":["one"],"next_cursor":"next"})
        );
    }

    #[test]
    fn get_omits_io_by_default_and_rejects_mismatched_sessions() {
        let response = br#"{"status":200,"body":{"data":[{"sessionId":"one","input":"private"}]}}"#;
        let get = |id: &str, include_io| Query::GetSession {
            session_id: id.into(),
            include_io,
            cursor: None,
        };
        let result = get("one", false).project(response).unwrap();
        assert!(result["observations"][0].get("input").is_none());
        let result = get("one", true).project(response).unwrap();
        assert_eq!(result["observations"][0]["input"], "private");
        assert!(get("other", false).project(response).is_err());
    }
}
