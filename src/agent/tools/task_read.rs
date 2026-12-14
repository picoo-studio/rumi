mod tasks;

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::ledger::{
    control::pending_confirmation,
    task::{self, TaskRecord, TaskStatus},
};
use crate::prompts::tools::task_read as prompt;
use crate::security::perm::{self, Lane, PermissionPolicy, Policy};

pub(crate) use tasks::{ExecutorTask, TaskLookup};

pub(crate) const NAME: &str = "rumi_task";
const DENIED: &str = "任务不存在，或当前会话无权读取";

#[derive(Clone)]
pub(crate) struct Access {
    asker: String,
    room: bool,
    task_lookup: Option<TaskLookup>,
    online_executors: Option<Vec<String>>,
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
        Self::for_session(scope, &opts.asker).map(|mut access| {
            access.task_lookup = opts.executor_task_lookup.clone();
            access.online_executors = opts.online_executors.clone();
            access
        })
    }

    pub(crate) fn for_session(scope: rumi_core::protocol::Scope, asker: &str) -> Option<Self> {
        (!asker.is_empty()).then(|| Self {
            asker: asker.into(),
            room: scope == rumi_core::protocol::Scope::Room,
            task_lookup: None,
            online_executors: None,
        })
    }

    pub(super) fn online_executors(&self) -> Option<&[String]> {
        self.online_executors.as_deref()
    }

    pub(crate) fn with_task_lookup(mut self, lookup: Option<TaskLookup>) -> Self {
        self.task_lookup = lookup;
        self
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
    Board {
        query: Option<String>,
        statuses: Option<Vec<TaskStatus>>,
        needs_confirmation: Option<bool>,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
    Show {
        task_id: String,
        detail: Option<super::task::ShowDetail>,
        offset: Option<usize>,
    },
    List {
        channel: Option<String>,
        task_id: Option<String>,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
    Tasks {
        channel: Option<String>,
        task_id: Option<String>,
        #[serde(default = "first_page")]
        page: u32,
        #[serde(default = "default_list_size")]
        size: u32,
    },
}

fn first_page() -> u32 {
    1
}

fn default_list_size() -> u32 {
    20
}

pub(crate) fn definition() -> Value {
    let mut parameters = super::task::Task.parameters();
    let properties = parameters["properties"]
        .as_object_mut()
        .expect("task properties");
    let enum_values = properties
        .get_mut("action")
        .and_then(|action| action["enum"].as_array_mut())
        .expect("task actions");
    enum_values.extend(["board", "tasks"].map(|action| json!(action)));
    let read = json!({
                "query": {"type":"string", "description":prompt::QUERY},
                "statuses": {"type":"array", "items":{"enum":["planned","queued","running","paused","blocked","done","failed","not_executed","cancelled"]}, "description":prompt::STATUSES},
                "needs_confirmation": {"type":"boolean", "description":prompt::NEEDS_CONFIRMATION},
                "channel": {"type":"string", "description":prompt::CHANNEL},
                "page": {"type":"integer", "minimum":1},
                "size": {"type":"integer", "minimum":1, "maximum":100}
    });
    properties.extend(read.as_object().expect("read properties").clone());
    json!({"name":NAME,"description":prompt::DESCRIPTION,"parameters":parameters})
}

pub(super) fn is_read(args: &Value) -> bool {
    matches!(
        args.get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("board" | "show" | "tasks" | "list")
    )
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
        Action::Board {
            query,
            statuses,
            needs_confirmation,
            page,
            size,
        } => read_board(
            data,
            access,
            query.as_deref(),
            statuses.as_deref(),
            needs_confirmation,
            page,
            size,
        ),
        Action::Show {
            task_id,
            detail,
            offset,
        } => {
            let record = resolve(&task_id)?;
            super::task::show_record(&record, detail, offset)
        }
        Action::Tasks {
            channel,
            task_id,
            page,
            size,
        }
        | Action::List {
            channel,
            task_id,
            page,
            size,
        } => {
            let task = task_id.as_deref().map(resolve).transpose()?;
            let (tasks, total) = list_tasks(access, channel, task.as_ref(), page, size).await?;
            Ok(json!({"tasks": tasks, "total": total}))
        }
    }
}

fn read_board(
    data: &Path,
    access: &Access,
    query: Option<&str>,
    statuses: Option<&[TaskStatus]>,
    needs_confirmation: Option<bool>,
    page: u32,
    size: u32,
) -> Result<Value, String> {
    let query = query.map(str::trim);
    if query.is_some_and(|query| query.is_empty() || query.chars().count() > 120) {
        return Err("board 的 query 需为 1 到 120 字的任务引用".into());
    }
    if page == 0 || !(1..=100).contains(&size) || statuses.is_some_and(<[_]>::is_empty) {
        return Err("board 需要 page >= 1、size 在 1 到 100 之间，statuses 不能是空数组".into());
    }
    let query = query.map(str::to_ascii_lowercase);
    let records = task::list(data);
    let mut counts = BTreeMap::new();
    let mut confirmation_count = 0;
    let mut total = 0;
    let mut rows = Vec::new();
    let offset = (u64::from(page) - 1) * u64::from(size);
    for record in records.iter().filter(|record| {
        access.can_read(record)
            && !record.archive_moved()
            && statuses.map_or_else(
                || query.is_some() || !record.status.is_closed(),
                |statuses| statuses.contains(&record.status),
            )
            && query.as_ref().is_none_or(|query| {
                [&record.id, &record.title, &record.goal]
                    .iter()
                    .any(|value| value.to_ascii_lowercase().contains(query))
            })
    }) {
        let pending = pending_confirmation(record).is_some();
        if needs_confirmation.is_some_and(|expected| expected != pending) {
            continue;
        }
        *counts.entry(record.status.as_str()).or_insert(0) += 1;
        confirmation_count += usize::from(pending);
        if total >= offset && rows.len() < size as usize {
            rows.push(json!({
                "task_id":record.id, "title":crate::clip_head(&record.title, 120),
                "status":record.status, "runner":record.runner,
                "needs_confirmation":pending, "updated_ms":record.updated_ms,
            }));
        }
        total += 1;
    }
    Ok(json!({
        "tasks":rows, "total":total, "counts_by_status":counts,
        "confirmation_count":confirmation_count, "page":page, "size":size,
    }))
}

async fn list_tasks(
    access: &Access,
    channel: Option<String>,
    task: Option<&TaskRecord>,
    page: u32,
    size: u32,
) -> Result<(Vec<ExecutorTask>, usize), String> {
    use rumi_core::protocol::{device_agent_parts, valid_runner};

    if let Some(channel) = &channel {
        let valid = if channel.contains('/') {
            device_agent_parts(channel).is_some_and(|(_, _, agent)| valid_runner(&agent))
        } else {
            valid_runner(channel) && !channel.chars().any(char::is_control)
        };
        if !valid {
            return Err("channel 须为执行器名或 owner/device/agent".into());
        }
    }
    tasks::list(access.task_lookup.as_ref(), channel, task, page, size).await
}

fn resolve_task_record(data: &Path, access: &Access, task_id: &str) -> Result<TaskRecord, String> {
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

pub(super) fn rig(access: Access, task_id: Option<String>) -> rig_core::tool::DynamicTool {
    use rig_core::tool::{DynamicTool, ToolExecutionError, ToolOutput};

    DynamicTool::new_with_context(
        rig_core::message::ToolName::new(NAME).expect("valid executor read tool name"),
        prompt::DESCRIPTION,
        definition()["parameters"].clone(),
        move |_, args| {
            let access = access.clone();
            let task_id = task_id.clone();
            Box::pin(async move {
                if !is_read(&args) {
                    let reply =
                        super::invoke_builtin_async(NAME, &args, task_id.as_deref(), Lane::Session)
                            .await;
                    return if reply.result_type == "failure" {
                        Err(ToolExecutionError::other(reply.text))
                    } else {
                        Ok(ToolOutput::text(reply.text))
                    };
                }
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

    #[tokio::test]
    async fn board_reads_waiting_and_blocked_tasks_without_exposing_private_cards() {
        use rumi_core::protocol::{Scope, TaskConfirmation, TaskQuestion};

        let fixture = Fixture::new();
        let mut blocked = TaskRecord {
            id: "blocked".into(),
            title: "订单预览".into(),
            scope: "room".into(),
            status: TaskStatus::Blocked,
            updated_ms: 20,
            confirmation: Some(TaskConfirmation {
                withdrawn: false,
                step: 1,
                answer: None,
                question: TaskQuestion {
                    prompt: "要换环境吗？".into(),
                    ..Default::default()
                },
            }),
            ..Default::default()
        };
        task::save(&fixture.0, &blocked).unwrap();
        for (id, scope, status) in [
            ("waiting", "room", TaskStatus::Planned),
            ("private", "dm", TaskStatus::Blocked),
            ("done", "room", TaskStatus::Done),
            ("cancelled", "room", TaskStatus::Cancelled),
            ("failed", "room", TaskStatus::Failed),
            ("skipped", "room", TaskStatus::NotExecuted),
        ] {
            task::save(
                &fixture.0,
                &TaskRecord {
                    id: id.into(),
                    title: "订单修整".into(),
                    scope: scope.into(),
                    status,
                    source: task::TaskSource {
                        from: "bob".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let room = Access::for_session(Scope::Room, "alice").unwrap();
        let board = json!({"action":"board","size":1});
        let first = execute(&fixture.0, &Policy::AllowAll, &room, &board)
            .await
            .unwrap();
        assert_eq!(first["total"], 4);
        assert_eq!(
            first["counts_by_status"],
            json!({"blocked":1,"planned":1,"failed":1,"not_executed":1})
        );
        assert_eq!(first["confirmation_count"], 1);
        assert_eq!(first["tasks"][0]["task_id"], "blocked");
        let second = json!({"action":"board","page":2,"size":1});
        let second = execute(&fixture.0, &Policy::AllowAll, &room, &second)
            .await
            .unwrap();
        assert_eq!(second["tasks"][0]["task_id"], "failed");

        let filtered = json!({"action":"board","query":"订单","statuses":["blocked"],"needs_confirmation":true});
        let result = execute(&fixture.0, &Policy::AllowAll, &room, &filtered)
            .await
            .unwrap();
        assert_eq!(result["total"], 1);
        let show = json!({"action":"show","task_id":result["tasks"][0]["task_id"]});
        let result = execute(&fixture.0, &Policy::AllowAll, &room, &show)
            .await
            .unwrap();
        assert_eq!(
            result["task"]["pending_confirmation"]["prompt"],
            "要换环境吗？"
        );
        for withdrawn in [false, true] {
            let confirmation = blocked.confirmation.as_mut().unwrap();
            confirmation.withdrawn = withdrawn;
            confirmation.answer = (!withdrawn).then(rumi_core::protocol::TaskAnswer::default);
            task::save(&fixture.0, &blocked).unwrap();
            let result = execute(&fixture.0, &Policy::AllowAll, &room, &filtered)
                .await
                .unwrap();
            assert_eq!(result["total"], 0);
            let result = execute(&fixture.0, &Policy::AllowAll, &room, &show)
                .await
                .unwrap();
            assert_eq!(result["task"]["pending_confirmation"], Value::Null);
        }

        let dm = Access::for_session(Scope::Dm, "bob").unwrap();
        let result = execute(&fixture.0, &Policy::AllowAll, &dm, &board)
            .await
            .unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["tasks"][0]["task_id"], "private");
        let denied = Policy::AllowList { patterns: vec![] };
        assert!(execute(&fixture.0, &denied, &dm, &board).await.is_err());
        assert_eq!(task::list(&fixture.0).len(), 7);
    }

    #[tokio::test]
    async fn executor_tasks_read_custom_channels_only_after_policy_and_card_checks() {
        let fixture = Fixture::new();
        task::save(
            &fixture.0,
            &TaskRecord {
                id: "private".into(),
                scope: "dm".into(),
                source: task::TaskSource {
                    from: "bob".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut opts = crate::agent::llm::Opts::for_test();
        opts.allow_tools = true;
        opts.asker = "alice".into();
        opts.history_key = "dm-alice".into();
        opts.executor_task_lookup = Some(std::sync::Arc::new({
            let calls = calls.clone();
            move |channel| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                assert!(matches!(channel.as_deref(), None | Some("custom-runner")));
                Box::pin(async {
                    Ok(vec![ExecutorTask {
                        task_id: "visible".into(),
                        title: "Review".into(),
                        executor: "custom-runner".into(),
                        runner: "custom-runner".into(),
                    }])
                })
            }
        }));
        let access = Access::for_turn(&opts).unwrap();
        let list = json!({"action":"tasks","channel":"custom-runner"});
        let denied = Policy::AllowList {
            patterns: vec!["rumi_executor".into()],
        };
        assert!(execute(&fixture.0, &denied, &access, &list)
            .await
            .unwrap_err()
            .contains("未获授权"));
        for (args, expected) in [
            (
                json!({"action":"tasks","channel":"custom-runner","task_id":"private"}),
                DENIED,
            ),
            (
                json!({"action":"get","channel":"custom-runner","session_id":"any"}),
                "参数无效",
            ),
            (
                json!({"action":"tasks","channel":"custom-runner","size":0}),
                "分页",
            ),
            (
                json!({"action":"tasks","channel":"owner/device"}),
                "owner/device/agent",
            ),
        ] {
            let error = execute(&fixture.0, &Policy::AllowAll, &access, &args)
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        for args in [
            list,
            json!({"action":"tasks"}),
            json!({"action":"list"}),
            json!({"action":"list","channel":"custom-runner"}),
        ] {
            let result = execute(&fixture.0, &Policy::AllowAll, &access, &args)
                .await
                .unwrap();
            assert_eq!(
                result,
                json!({
                    "tasks":[{"task_id":"visible","title":"Review","executor":"custom-runner","runner":"custom-runner"}],
                    "total":1
                })
            );
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn protects_private_cards_on_the_generic_read_path() {
        let fixture = Fixture::new();
        let record = TaskRecord {
            id: "task-private".into(),
            scope: "dm".into(),
            source: task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        task::save(&fixture.0, &record).unwrap();
        let alice = Access {
            asker: "alice".into(),
            room: false,
            task_lookup: None,
            online_executors: None,
        };
        let show = json!({"action":"show","task_id":record.id});
        for access in [
            Access {
                asker: "bob".into(),
                room: false,
                task_lookup: None,
                online_executors: None,
            },
            Access {
                room: true,
                ..alice.clone()
            },
        ] {
            assert_eq!(
                execute(&fixture.0, &Policy::AllowAll, &access, &show)
                    .await
                    .unwrap_err(),
                DENIED
            );
        }
        let denied = Policy::AllowList {
            patterns: vec!["rumi_executor".into()],
        };
        assert_eq!(
            execute(&fixture.0, &denied, &alice, &show)
                .await
                .unwrap_err(),
            format!("工具未获授权: {NAME}")
        );
        let shown = execute(&fixture.0, &Policy::AllowAll, &alice, &show)
            .await
            .unwrap();
        assert_eq!(shown["task_id"], record.id);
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
            resolve_task_record(&fixture.0, &room, &exact.id)
                .unwrap()
                .id,
            alias.id
        );
    }

    #[tokio::test]
    async fn reads_receipts_without_an_executor_adapter() {
        let fixture = Fixture::new();
        let room = Access {
            asker: "alice".into(),
            room: true,
            task_lookup: None,
            online_executors: None,
        };
        let model = TaskRecord {
            id: "task-model".into(),
            scope: "room".into(),
            runner: "test-executor".into(),
            result: "model receipt".into(),
            ..Default::default()
        };
        task::save(&fixture.0, &model).unwrap();
        let show = json!({"action":"show","task_id":model.id});
        let shown = execute(&fixture.0, &Policy::AllowAll, &room, &show)
            .await
            .unwrap();
        assert_eq!(shown["task"]["result"], "model receipt");
    }
}
