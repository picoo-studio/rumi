mod tasks;

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use serde_json::{json, Value};

use super::Tool;
use crate::ledger::task::{self, TaskRecord, TaskStatus};
use crate::prompts::task::task_read as prompt;
use crate::security::perm::{self, Lane, PermissionPolicy, Policy};

pub(crate) use tasks::{ExecutorTask, TaskLookup};

pub(crate) const NAME: &str = "rumi_task";
const DENIED: &str = "任务不存在，或当前会话无权读取";

#[derive(Clone)]
pub(crate) struct Access {
    asker: String,
    room: bool,
    task_lookup: Option<TaskLookup>,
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
            access
        })
    }

    pub(crate) fn for_session(scope: rumi_core::protocol::Scope, asker: &str) -> Option<Self> {
        (!asker.is_empty()).then(|| Self {
            asker: asker.into(),
            room: scope == rumi_core::protocol::Scope::Room,
            task_lookup: None,
        })
    }

    pub(crate) fn for_rpc(asker: &str, room: bool) -> Result<Self, String> {
        let asker = asker.trim();
        if asker.is_empty() {
            return Err("任务读请求缺少 asker".into());
        }
        let scope = if room {
            rumi_core::protocol::Scope::Room
        } else {
            rumi_core::protocol::Scope::Dm
        };
        Self::for_session(scope, asker).ok_or_else(|| "任务读请求身份无效".into())
    }

    pub(crate) fn asker(&self) -> &str {
        &self.asker
    }

    pub(crate) fn room(&self) -> bool {
        self.room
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
        /// 状态名按核心账本口径收：三态规范名与旧状态名都映射到三态再筛。
        statuses: Option<Vec<String>>,
        delivery: Option<String>,
        completion: Option<bool>,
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

fn parameters() -> Value {
    let mut parameters = super::task::Task.parameters();
    let properties = parameters["properties"]
        .as_object_mut()
        .expect("task properties");
    let enum_values = properties
        .get_mut("action")
        .and_then(|action| action["enum"].as_array_mut())
        .expect("task actions");
    for action in ["board", "tasks"] {
        if !enum_values.iter().any(|value| value == action) {
            enum_values.push(json!(action));
        }
    }
    let status_enum: Vec<Value> = TaskStatus::all()
        .iter()
        .map(|status| json!(status.as_str()))
        .collect();
    let read = json!({
                "query": {"type":"string", "description":prompt::QUERY},
                "statuses": {"type":"array", "items":{"enum":status_enum}, "description":prompt::STATUSES},
                "delivery": {"type":"string", "enum":["delivered","awaiting","none"], "description":prompt::DELIVERY},
                "completion": {"type":"boolean", "description":prompt::COMPLETION},
                "channel": {"type":"string", "description":prompt::CHANNEL},
                "page": {"type":"integer", "minimum":1},
                "size": {"type":"integer", "minimum":1, "maximum":100}
    });
    properties.extend(read.as_object().expect("read properties").clone());
    parameters
}

pub(crate) fn definition() -> Value {
    super::headless_definition(NAME, prompt::DESCRIPTION, parameters())
}

pub(super) async fn call_if_read(access: &Access, args: &Value) -> Option<Result<Value, String>> {
    let action = args.get("action")?.as_str()?.trim();
    if !["board", "show", "tasks"]
        .iter()
        .any(|read| action.eq_ignore_ascii_case(read))
    {
        return None;
    }
    if super::task::configured_hub().is_some() {
        if let Some(data) = crate::data_dir() {
            if let Err(error) = ensure_allowed(&perm::load(Some(&data), Lane::Session)) {
                return Some(Err(error));
            }
        }
        return Some(call_remote(access, action, args).await);
    }
    let Some(data) = crate::data_dir() else {
        return Some(Err("执行器读取缺少数据目录".into()));
    };
    Some(call_from(data, access, args).await)
}

const RPC_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn call_remote(access: &Access, action: &str, args: &Value) -> Result<Value, String> {
    let hub = super::task::configured_hub().ok_or("当前进程没有 Rumi 连接")?;
    let id = rumi_core::protocol::nid();
    tokio::time::timeout(RPC_WAIT, async {
        let mut client =
            rumi_core::client::Client::connect_silent(&hub.host, hub.port, &hub.token)
                .await
                .map_err(|error| format!("连接 Hub 失败：{error}"))?;
        match client.recv().await {
            Some(Ok(rumi_core::protocol::ServerMsg::Ok { .. })) => {}
            Some(Ok(rumi_core::protocol::ServerMsg::Err { message })) => return Err(message),
            Some(Ok(_)) => return Err("Hub 未确认 rumi_task 读请求登录".into()),
            Some(Err(error)) => return Err(format!("Hub 登录读取失败：{error}")),
            None => return Err("Hub 已断开，未取得登录回执".into()),
        }
        client
            .send(rumi_core::protocol::ClientMsg::TaskRead {
                id: id.clone(),
                action: action.to_string(),
                args: args.clone(),
                asker: access.asker().to_string(),
                room: access.room(),
            })
            .await
            .map_err(|error| format!("任务读请求写出失败：{error}"))?;
        loop {
            match client.recv().await {
                Some(Ok(rumi_core::protocol::ServerMsg::TaskReadResult {
                    id: rid,
                    result,
                    error,
                })) if rid == id => {
                    if let Some(message) = error {
                        return Err(message);
                    }
                    return Ok(result.unwrap_or_else(|| json!({})));
                }
                Some(Ok(rumi_core::protocol::ServerMsg::Err { message })) => {
                    return Err(message)
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("任务读回执读取失败：{error}")),
                None => return Err("Hub 已断开，未取得任务读回执".into()),
            }
        }
    })
    .await
    .map_err(|_| "任务读请求超时；请先 show/board 核对，不要重发".to_string())?
}

pub(crate) fn execute_rpc(
    data: &Path,
    access: &Access,
    args: &Value,
) -> Result<Value, String> {
    let action = Action::deserialize(args).map_err(|error| format!("{NAME} 参数无效：{error}"))?;
    let resolve = |id| resolve_task_record(data, access, id);
    match action {
        Action::Board {
            query,
            statuses,
            delivery,
            completion,
            page,
            size,
        } => read_board(
            data,
            access,
            query.as_deref(),
            statuses.as_deref(),
            delivery.as_deref(),
            completion,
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
        Action::Tasks { .. } => Err("Hub 侧任务读不提供执行器任务列表".into()),
    }
}

pub(crate) async fn call_from(data: &Path, access: &Access, args: &Value) -> Result<Value, String> {
    execute(data, &perm::load(Some(data), Lane::Session), access, args).await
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
    let action = Action::deserialize(args).map_err(|error| format!("{NAME} 参数无效：{error}"))?;
    let resolve = |id| resolve_task_record(data, access, id);
    match action {
        Action::Board {
            query,
            statuses,
            delivery,
            completion,
            page,
            size,
        } => read_board(
            data,
            access,
            query.as_deref(),
            statuses.as_deref(),
            delivery.as_deref(),
            completion,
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
    statuses: Option<&[String]>,
    delivery: Option<&str>,
    completion: Option<bool>,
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
    let statuses = statuses
        .map(|statuses| {
            statuses
                .iter()
                .map(|status| {
                    TaskStatus::from_name(&status.trim().to_ascii_lowercase())
                        .ok_or_else(|| format!("board 的 statuses 含未知状态: {status}"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    if let Some(value) = delivery {
        if !matches!(value, "delivered" | "awaiting" | "none") {
            return Err("board 的 delivery 须为 delivered/awaiting/none".into());
        }
    }
    let query = query.map(str::to_ascii_lowercase);
    let records = task::list(data);
    let mut counts = BTreeMap::new();
    let mut total = 0;
    let mut rows = Vec::new();
    let offset = (u64::from(page) - 1) * u64::from(size);
    for record in records.iter().filter(|record| {
        access.can_read(record)
            && !record.archive_moved()
            && statuses.as_ref().map_or_else(
                || query.is_some() || !record.is_inactive_for_session(),
                |statuses| statuses.contains(&record.status),
            )
            && query.as_ref().is_none_or(|query| {
                [&record.id, &record.title, &record.goal]
                    .iter()
                    .any(|value| value.to_ascii_lowercase().contains(query))
            })
    }) {
        let delivery_label = record.delivery_label();
        if delivery.is_some_and(|expected| expected != delivery_label) {
            continue;
        }
        // 完成定论：done 为完成，其余仍在 todo/doing。
        let complete = record.status == TaskStatus::Done;
        if completion.is_some_and(|expected| expected != complete) {
            continue;
        }
        *counts.entry(record.status.as_str()).or_insert(0) += 1;
        if total >= offset && rows.len() < size as usize {
            rows.push(json!({
                "task_id":record.id, "title":crate::clip_head(&record.title, 120),
                "status":record.status,
                "runner":record.runner,
                "updated_ms":record.updated_ms, "delivery":delivery_label,
                "complete":complete,
            }));
        }
        total += 1;
    }
    Ok(json!({
        "tasks":rows, "total":total, "counts_by_status":counts,
        "page":page, "size":size,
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
        parameters(),
        move |_, args| {
            let access = access.clone();
            let task_id = task_id.clone();
            Box::pin(async move {
                if let Some(result) = call_if_read(&access, &args).await {
                    return result
                        .map(|value| ToolOutput::text(value.to_string()))
                        .map_err(ToolExecutionError::other);
                }
                let reply =
                    super::invoke_builtin_async(NAME, &args, task_id.as_deref(), Lane::Session)
                        .await;
                if reply.result_type == "failure" {
                    Err(ToolExecutionError::other(reply.text))
                } else {
                    Ok(ToolOutput::text(reply.text))
                }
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
    async fn board_reads_open_tasks_without_exposing_private_cards() {
        use rumi_core::protocol::Scope;

        let fixture = Fixture::new();
        for (id, scope, status) in [
            ("waiting", "room", TaskStatus::Todo),
            ("running", "room", TaskStatus::Doing),
            ("private", "dm", TaskStatus::Todo),
            ("done", "room", TaskStatus::Done),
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
        assert_eq!(first["total"], 2);
        assert_eq!(first["counts_by_status"], json!({"todo":1,"doing":1}));
        let second = json!({"action":"board","page":2,"size":1});
        let second = execute(&fixture.0, &Policy::AllowAll, &room, &second)
            .await
            .unwrap();
        assert_eq!(second["total"], 2);
        assert_ne!(first["tasks"][0]["task_id"], second["tasks"][0]["task_id"]);

        // 旧状态名按核心账本映射到三态再筛：paused → todo。
        let filtered = json!({"action":"board","query":"订单","statuses":["paused"]});
        let result = execute(&fixture.0, &Policy::AllowAll, &room, &filtered)
            .await
            .unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["tasks"][0]["task_id"], "waiting");
        let show = json!({"action":"show","task_id":result["tasks"][0]["task_id"]});
        let result = execute(&fixture.0, &Policy::AllowAll, &room, &show)
            .await
            .unwrap();
        assert_eq!(result["task"]["status"], "todo");
        let bad = json!({"action":"board","statuses":["bogus"]});
        assert!(execute(&fixture.0, &Policy::AllowAll, &room, &bad)
            .await
            .is_err());

        let dm = Access::for_session(Scope::Dm, "bob").unwrap();
        let result = execute(&fixture.0, &Policy::AllowAll, &dm, &board)
            .await
            .unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["tasks"][0]["task_id"], "private");
        let denied = Policy::AllowList {
            patterns: vec![],
            shell: Vec::new(),
        };
        assert!(execute(&fixture.0, &denied, &dm, &board).await.is_err());
        assert_eq!(task::list(&fixture.0).len(), 4);
    }

    #[tokio::test]
    async fn board_filters_by_delivery_and_completion() {
        use rumi_core::protocol::Scope;

        let fixture = Fixture::new();
        for (id, status, dispatch, delivery_job, delivery_result) in [
            ("done-card", TaskStatus::Done, "d0", "job-0", "回执"),
            ("doing-card", TaskStatus::Doing, "d1", "", ""),
            ("todo-card", TaskStatus::Todo, "", "", ""),
        ] {
            task::save(
                &fixture.0,
                &TaskRecord {
                    id: id.into(),
                    title: "筛选".into(),
                    scope: "room".into(),
                    status,
                    dispatch_id: dispatch.into(),
                    delivery_job: delivery_job.into(),
                    delivery_result: delivery_result.into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let room = Access::for_session(Scope::Room, "alice").unwrap();
        let ids = |value: &Value| -> Vec<String> {
            value["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["task_id"].as_str().unwrap().to_string())
                .collect()
        };
        let run = |filter: Value| {
            let fixture = &fixture;
            let room = &room;
            async move {
                let mut req = json!({
                    "action":"board","size":100,
                    "statuses":["todo","doing","done"]
                });
                req.as_object_mut().unwrap().extend(
                    filter.as_object().unwrap().clone(),
                );
                execute(&fixture.0, &Policy::AllowAll, room, &req).await.unwrap()
            }
        };
        assert_eq!(ids(&run(json!({"delivery":"delivered"})).await), ["done-card"]);
        assert_eq!(ids(&run(json!({"delivery":"awaiting"})).await), ["doing-card"]);
        assert_eq!(ids(&run(json!({"delivery":"none"})).await), ["todo-card"]);
        assert_eq!(ids(&run(json!({"completion":true})).await), ["done-card"]);
        assert_eq!(ids(&run(json!({"completion":false})).await).len(), 2);
        let bad = json!({"action":"board","delivery":"bogus"});
        assert!(execute(&fixture.0, &Policy::AllowAll, &room, &bad).await.is_err());
    }

    /// 读侧 schema 只广告三态；待决/验收筛选键已随链路删除。
    #[test]
    fn advertised_schema_uses_three_state_statuses_only() {
        let params = parameters();
        let props = &params["properties"];
        assert_eq!(
            props["statuses"]["items"]["enum"],
            json!(["todo", "doing", "done"])
        );
        assert!(props.get("acceptance_state").is_none());
        assert!(props.get("needs_confirmation").is_none());
        assert!(props.get("acceptance").is_none());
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
            shell: Vec::new(),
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
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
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
        };
        let show = json!({"action":"show","task_id":record.id});
        for access in [
            Access {
                asker: "bob".into(),
                room: false,
                task_lookup: None,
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
            shell: Vec::new(),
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
    #[test]
    fn rpc_read_uses_session_access_and_serves_show() {
        use rumi_core::protocol::Scope;

        let fixture = Fixture::new();
        task::save(
            &fixture.0,
            &TaskRecord {
                id: "private".into(),
                title: "私聊卡".into(),
                scope: "dm".into(),
                source: task::TaskSource {
                    from: "bob".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let access = Access::for_rpc("bob", false).unwrap();
        let shown = execute_rpc(
            &fixture.0,
            &access,
            &json!({"action":"show","task_id":"private"}),
        )
        .unwrap();
        assert_eq!(shown["task_id"], "private");
        let denied = Access::for_rpc("alice", false).unwrap();
        let error = execute_rpc(
            &fixture.0,
            &denied,
            &json!({"action":"show","task_id":"private"}),
        )
        .unwrap_err();
        assert_eq!(error, DENIED);
        assert!(Access::for_rpc("", true).is_err());
        assert!(Access::for_session(Scope::Room, "alice").is_some());
    }

}
