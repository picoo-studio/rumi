use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::ledger::task::{self, TaskRecord};
use crate::security::perm::{self, Lane, PermissionPolicy, Policy};

pub(crate) const NAME: &str = "rumi_executor";
const DESCRIPTION: &str = "只读查看执行器任务：show 查状态、历史或产物；list/get/history 查任务登记会话，或不带 task_id 直接只读 AIDE 会话。不建卡、不触发执行。";
const DENIED: &str = "任务不存在，或当前会话无权读取";

#[derive(Clone)]
pub(crate) struct Access {
    asker: String,
    room: bool,
}

impl Access {
    pub(crate) fn for_turn(opts: &crate::agent::llm::Opts) -> Option<Self> {
        if !opts.allow_tools || !matches!(opts.kind, "chat" | "foreground") || opts.asker.is_empty()
        {
            return None;
        }
        let scope = match opts.history_key.as_str() {
            "room" => rumi_core::protocol::Scope::Room,
            key if key.starts_with("dm-") => rumi_core::protocol::Scope::Dm,
            _ => return None,
        };
        Self::for_session(scope, &opts.asker)
    }

    pub(crate) fn for_session(scope: rumi_core::protocol::Scope, asker: &str) -> Option<Self> {
        (!asker.is_empty()).then(|| Self {
            asker: asker.into(),
            room: scope == rumi_core::protocol::Scope::Room,
        })
    }

    pub(crate) fn can_read(&self, record: &TaskRecord) -> bool {
        !record.deleted
            && if self.room {
                record.scope == "room"
            } else {
                record.scope == "dm" && record.source.from == self.asker
            }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Show {
        task_id: String,
        detail: Option<super::task::ShowDetail>,
        offset: Option<usize>,
    },
    List {
        task_id: Option<String>,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
    Get {
        task_id: Option<String>,
        session_id: String,
        #[serde(default)]
        since: u64,
    },
    History {
        task_id: Option<String>,
        session_id: String,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_history_size")]
        size: u32,
    },
}

fn first_page() -> u32 {
    1
}

fn default_history_size() -> u32 {
    20
}

fn default_list_size() -> u32 {
    20
}

pub(crate) fn definition() -> Value {
    json!({
        "name": NAME,
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "required": ["action"],
            "additionalProperties": false,
            "properties": {
                "action": {"type":"string", "enum":["show", "list", "get", "history"]},
                "task_id": {"type":"string", "description":"show 必填；list/get/history 可省略（省略时直接读取 AIDE 只读接口）"},
                "detail": super::task::show_detail_schema(),
                "offset": {"type":"integer", "minimum":0},
                "session_id": {"type":"string", "description":"AIDE get/history 必填；先用 list 查登记的 ID"},
                "since": {"type":"integer", "minimum":0},
                "page": {"type":"integer", "minimum":1},
                "size": {"type":"integer", "minimum":1, "maximum":100}
            }
        }
    })
}

pub(crate) async fn call(access: &Access, args: &Value) -> Result<Value, String> {
    let data = crate::data_dir().ok_or("执行器读取缺少数据目录")?;
    call_from(data, access, args).await
}

pub(crate) async fn call_from(data: &Path, access: &Access, args: &Value) -> Result<Value, String> {
    execute(data, &perm::load(Some(data), Lane::Session), access, args).await
}

pub(crate) fn ensure_session_read_allowed(data: &Path) -> Result<(), String> {
    ensure_allowed(&perm::load(Some(data), Lane::Session))
}

pub(crate) fn read_session_task(
    data: &Path,
    access: &Access,
    task_id: &str,
) -> Result<TaskRecord, String> {
    ensure_session_read_allowed(data)?;
    resolve_task_record(data, access, task_id)
}

fn ensure_allowed(policy: &Policy) -> Result<(), String> {
    if !policy.allow(NAME) {
        return Err(format!("工具未获授权: {NAME}"));
    }
    Ok(())
}

async fn execute(
    data: &Path,
    policy: &Policy,
    access: &Access,
    args: &Value,
) -> Result<Value, String> {
    ensure_allowed(policy)?;
    let action: Action = serde_json::from_value(args.clone())
        .map_err(|error| format!("{NAME} 参数无效：{error}"))?;
    let resolve = |id| resolve_task_record(data, access, id);
    match action {
        Action::Show {
            task_id,
            detail,
            offset,
        } => {
            let record = resolve(&task_id)?;
            super::task::show_record(&record, detail, offset)
        }
        Action::List {
            task_id,
            page,
            size,
        } => match task_id.as_deref().map(resolve).transpose()? {
            Some(record) => {
                let sessions: Vec<_> = (!record.aide_execution_session.is_empty())
                    .then(|| json!({"session_id":record.aide_execution_session}))
                    .into_iter()
                    .collect();
                Ok(json!({"task_id": record.id, "sessions": sessions, "total": sessions.len()}))
            }
            None => aide_client(data)?
                .readonly_list_sessions(page, size)
                .await
                .map_err(|error| error.to_string()),
        },
        Action::Get {
            task_id,
            session_id, since, ..
        } => {
            if let Some(id) = task_id.as_deref() {
                ensure_registered_session(&resolve(id)?, &session_id)?;
            }
            aide_client(data)?
                .readonly_get_session(&session_id, since)
                .await
                .map_err(|error| error.to_string())
        }
        Action::History {
            task_id,
            session_id,
            page,
            size,
            ..
        } => {
            if let Some(id) = task_id.as_deref() {
                ensure_registered_session(&resolve(id)?, &session_id)?;
            }
            aide_client(data)?
                .readonly_history(&session_id, page, size)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

fn resolve_task_record(
    data: &Path,
    access: &Access,
    task_id: &str,
) -> Result<TaskRecord, String> {
    let task_id = task_id.trim();
    if task_id.is_empty() {
        return Err("task_id 不能为空".into());
    }
    task::projected_if(
        data,
        task_id,
        || crate::task_ops::resolve_task_alias(data, task_id),
        |record| access.can_read(record),
    )
    .ok_or_else(|| DENIED.to_string())
}

fn ensure_registered_session(record: &TaskRecord, session_id: &str) -> Result<(), String> {
    // Ordinary task links can be supplied by a model; only the runner binding grants access.
    if session_id.is_empty() || record.aide_execution_session != session_id {
        return Err("AIDE 会话不是此任务登记的执行会话".into());
    }
    Ok(())
}

fn aide_client(data: &Path) -> Result<crate::integrations::aide::Client, String> {
    let config = crate::integrations::aide::Config::load_from_dir(data)
        .map_err(|error| error.to_string())?;
    crate::integrations::aide::Client::new(config, std::time::Duration::from_secs(30))
        .map_err(|error| error.to_string())
}

pub(super) fn rig(access: Access) -> rig_core::tool::DynamicTool {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};

    DynamicTool::new_with_context(
        rig_core::message::ToolName::new(NAME).expect("valid executor read tool name"),
        DESCRIPTION,
        definition()["parameters"].clone(),
        move |_, args| {
            let access = access.clone();
            Box::pin(async move {
                call(&access, &args)
                    .await
                    .map(|value| ToolOutput::text(value.to_string()))
                    .map_err(ToolExecutionError::other)
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Path as RoutePath, routing::post, Json, Router};
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rumi-executor-read-{}-{}",
                std::process::id(),
                rumi_core::protocol::nid()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_aide_config(path: &Path, url: &str) {
        std::fs::write(
            path.join(crate::config::CONFIG_FILE),
            json!({
                "aide":{"url":url,"workspace":"workspace","tenant":"tenant","portfolio":"portfolio","key_file":"credentials.json"}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            path.join("credentials.json"),
            r#"{"token":"test","app_key":"test"}"#,
        )
        .unwrap();
    }

    #[test]
    fn session_lane_still_denies_legacy_aide_write_tools() {
        let request = json!({"toolName":"send_aide_message"});
        let denied = perm::reply_in(&Policy::AllowAll, &request, Lane::Session);
        assert!(denied
            .denial
            .as_deref()
            .unwrap_or_default()
            .contains("已拒绝 MCP 工具 send_aide_message"));
    }

    #[tokio::test]
    async fn protects_private_cards_and_does_not_trust_user_supplied_aide_links() {
        let fixture = Fixture::new();
        let record = TaskRecord {
            id: "task-private".into(),
            scope: "dm".into(),
            source: task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            aide_execution_session: "registered".into(),
            aide_sessions: vec![crate::integrations::aide::AideSession {
                session_id: "unverified-link".into(),
                conclusion: String::new(),
                document_paths: vec![],
            }],
            ..Default::default()
        };
        task::save(&fixture.0, &record).unwrap();
        let alice = Access {
            asker: "alice".into(),
            room: false,
        };
        let list = json!({"action":"list","task_id":record.id});
        for access in [
            Access {
                asker: "bob".into(),
                room: false,
            },
            Access {
                room: true,
                ..alice.clone()
            },
        ] {
            assert_eq!(
                execute(&fixture.0, &Policy::AllowAll, &access, &list)
                    .await
                    .unwrap_err(),
                DENIED
            );
        }
        let denied = Policy::AllowList {
            patterns: vec!["rumi_task".into()],
            shell: None,
        };
        assert_eq!(
            execute(&fixture.0, &denied, &alice, &list).await.unwrap_err(),
            format!("工具未获授权: {NAME}")
        );
        let listed = execute(&fixture.0, &Policy::AllowAll, &alice, &list)
            .await
            .unwrap();
        assert_eq!(listed["sessions"], json!([{"session_id":"registered"}]));
        let history =
            json!({"action":"history","task_id":record.id,"session_id":"unverified-link"});
        assert_eq!(
            execute(&fixture.0, &Policy::AllowAll, &alice, &history)
                .await
                .unwrap_err(),
            "AIDE 会话不是此任务登记的执行会话"
        );
        let send = json!({"action":"send","task_id":record.id,"session_id":"registered"});
        assert!(execute(&fixture.0, &Policy::AllowAll, &alice, &send)
            .await
            .unwrap_err()
            .contains("参数无效"));
    }

    #[test]
    fn fresh_exact_card_takes_precedence_over_a_cached_dispatch_alias() {
        let fixture = Fixture::new();
        let alias = TaskRecord {
            id: "other-card".into(),
            dispatch_id: "exact-card".into(),
            scope: "room".into(),
            ..Default::default()
        };
        task::save(&fixture.0, &alias).unwrap();
        crate::ledger::enable_cache(&fixture.0);
        let exact = TaskRecord {
            id: "exact-card".into(),
            scope: "dm".into(),
            source: task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let external = Fixture::new();
        task::save(&external.0, &exact).unwrap();
        let path = Path::new("log/task/exact-card.json");
        std::fs::rename(external.0.join(path), fixture.0.join(path)).unwrap();

        let room = Access::for_session(rumi_core::protocol::Scope::Room, "alice").unwrap();
        let dm = Access::for_session(rumi_core::protocol::Scope::Dm, "alice").unwrap();
        assert_eq!(
            resolve_task_record(&fixture.0, &dm, &exact.id).unwrap().id,
            exact.id
        );
        assert_eq!(
            resolve_task_record(&fixture.0, &room, &exact.id).unwrap_err(),
            DENIED
        );
        std::fs::remove_file(fixture.0.join(path)).unwrap();
        assert_eq!(
            resolve_task_record(&fixture.0, &room, &exact.id).unwrap().id,
            alias.id
        );
    }

    #[tokio::test]
    async fn reads_model_receipts_and_registered_aide_status_and_history() {
        let fixture = Fixture::new();
        let room = Access {
            asker: "alice".into(),
            room: true,
        };
        let model = TaskRecord {
            id: "task-model".into(),
            scope: "room".into(),
            runner: "copilot".into(),
            result: "model receipt".into(),
            ..Default::default()
        };
        task::save(&fixture.0, &model).unwrap();
        let show = json!({"action":"show","task_id":model.id});
        let shown = execute(&fixture.0, &Policy::AllowAll, &room, &show)
            .await
            .unwrap();
        assert_eq!(shown["task"]["result"], "model receipt");

        task::save(
            &fixture.0,
            &TaskRecord {
                id: "task-aide".into(),
                aide_execution_session: "registered".into(),
                ..model
            },
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        write_aide_config(&fixture.0, &url);
        let app = Router::new().route(
            "/v3/max/orca/public/session/:method",
            post(
                |RoutePath(method): RoutePath<String>, Json(body): Json<Value>| async move {
                    let data = match method.as_str() {
                        "listWorkspaceSessions" => {
                            assert_eq!(body["request"]["sessionIds"], json!(["registered"]));
                            json!({"total":2,"sessions":[
                                {"sessionId":"other","status":"RUNNING"},
                                {"sessionId":"registered","status":"IDLE"}
                            ]})
                        }
                        "getChatMessageHistory" => {
                            assert_eq!(body["request"]["sessionId"], "registered");
                            json!({"total":1,"messages":[
                                {"type":"ai_message","timestamp":1,"message":"AIDE result"}
                            ]})
                        }
                        _ => panic!("unexpected operation: {method}"),
                    };
                    Json(json!({"success": true, "data": data}))
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let get = json!({"action":"get","task_id":"task-aide","session_id":"registered"});
        let state = execute(&fixture.0, &Policy::AllowAll, &room, &get)
            .await
            .unwrap();
        assert_eq!(state["effective_state"], "IDLE");
        assert_eq!(state["last_ai_message"], "AIDE result");
        let history = json!({"action":"history","task_id":"task-aide","session_id":"registered"});
        let history = execute(&fixture.0, &Policy::AllowAll, &room, &history)
            .await
            .unwrap();
        assert_eq!(history["messages"][0]["text"], "AIDE result");
        server.abort();
    }

    #[tokio::test]
    async fn reads_aide_sessions_without_task_context() {
        let fixture = Fixture::new();
        let room = Access {
            asker: "alice".into(),
            room: true,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        write_aide_config(&fixture.0, &url);
        let app = Router::new().route(
            "/v3/max/orca/public/session/:method",
            post(
                |RoutePath(method): RoutePath<String>, Json(body): Json<Value>| async move {
                    let data = match method.as_str() {
                        "listWorkspaceSessions" => {
                            if body["request"].get("sessionIds").is_some() {
                                assert_eq!(body["request"]["sessionIds"], json!(["direct"]));
                                json!({"total":1,"sessions":[
                                    {"sessionId":"direct","status":"IDLE"}
                                ]})
                            } else {
                                assert_eq!(body["request"]["page"], 2);
                                assert_eq!(body["request"]["size"], 1);
                                json!({"total":1,"sessions":[
                                    {"sessionId":"direct","status":"IDLE"}
                                ]})
                            }
                        }
                        "getChatMessageHistory" => {
                            assert_eq!(body["request"]["sessionId"], "direct");
                            json!({"total":1,"messages":[
                                {"type":"ai_message","timestamp":2,"message":"direct result"}
                            ]})
                        }
                        _ => panic!("unexpected operation: {method}"),
                    };
                    Json(json!({"success": true, "data": data}))
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let list = json!({"action":"list","page":2,"size":1});
        let listed = execute(&fixture.0, &Policy::AllowAll, &room, &list)
            .await
            .unwrap();
        assert_eq!(listed["sessions"][0]["session_id"], "direct");

        let get = json!({"action":"get","session_id":"direct","since":0});
        let state = execute(&fixture.0, &Policy::AllowAll, &room, &get)
            .await
            .unwrap();
        assert_eq!(state["effective_state"], "IDLE");
        assert_eq!(state["last_ai_message"], "direct result");

        let history = json!({"action":"history","session_id":"direct","page":1,"size":20});
        let history = execute(&fixture.0, &Policy::AllowAll, &room, &history)
            .await
            .unwrap();
        assert_eq!(history["messages"][0]["text"], "direct result");
        server.abort();
    }
}
