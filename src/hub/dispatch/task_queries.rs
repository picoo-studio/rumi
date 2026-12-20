//! Hub 侧任务读面：board 裁剪、show 分页与执行器任务分页都只在这里读账本。

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent::tools::task::ShowDetail;
use crate::agent::tools::task_read::{Access, ExecutorTask, NAME, resolve_task_record};
use crate::ledger::task::{self, TaskRecord, TaskStatus};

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
        detail: Option<ShowDetail>,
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

pub(super) fn execute_rpc_with<F>(
    data: &Path,
    access: &Access,
    args: &Value,
    provider: F,
) -> Result<Value, String>
where
    F: FnOnce(Option<String>) -> Result<Vec<ExecutorTask>, String>,
{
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
            show_record(&record, detail, offset)
        }
        Action::Tasks {
            channel,
            task_id,
            page,
            size,
        } => {
            crate::agent::tools::task_read::validate_channel(channel.as_deref())?;
            crate::agent::tools::task_read::validate_page(page, size)?;
            let task = task_id.as_deref().map(resolve).transpose()?;
            let all = provider(channel)?;
            crate::agent::tools::task_read::paginate(all, task.as_ref(), page, size)
                .map(|(tasks, total)| json!({"tasks": tasks, "total": total}))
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

pub(super) fn execute_read(data: &Path, args: &Value) -> Result<Value, String> {
    let args: crate::agent::tools::task::TaskArgs = serde_json::from_value(args.clone())
        .map_err(|error| format!("rumi_task 参数无效：{error}"))?;
    match crate::agent::tools::task::Action::parse(&args.action)? {
        crate::agent::tools::task::Action::List => list_tasks(
            data,
            args.limit,
            args.status.as_deref(),
            args.include_deleted.unwrap_or(false),
        ),
        crate::agent::tools::task::Action::Board => board_tasks(data, args.done_limit),
        crate::agent::tools::task::Action::Show => show_task(data, &args),
        _ => Err("Hub 侧只接受 list/board/show 读动作".into()),
    }
}

fn resolve_task(data: &Path, id: &str) -> Result<String, String> {
    crate::task_ops::resolve_task_id(data, id).ok_or_else(|| format!("找不到任务: {id}"))
}

fn list_tasks(
    data: &Path,
    limit: Option<usize>,
    status: Option<&str>,
    include_deleted: bool,
) -> Result<Value, String> {
    if !data.exists() {
        return Err(format!("数据目录不存在: {}", data.display()));
    }
    // 默认只给活跃任务：已收尾（done）的历史卡不进初始化上下文。
    let want = status
        .map(str::trim)
        .filter(|want| !want.is_empty())
        .map(str::to_ascii_lowercase);
    // task::list / list_open 都先滤掉 deleted，要软删卡得直接从记录取。
    let with_deleted = || crate::ledger::task::matching(data, |_| true);
    let mut records: Vec<crate::ledger::task::TaskRecord> = match &want {
        Some(want) => {
            // 旧状态名（planned/queued/paused/failed…）按核心账本映射到三态再筛。
            let wanted = crate::ledger::task::TaskStatus::from_name(want);
            let base = if include_deleted {
                with_deleted()
            } else {
                crate::ledger::task::list(data)
            };
            base.into_iter()
                .filter(|record| {
                    // 自动收口的卡仍可显式按状态查；只有搬进归档目录的才查不到。
                    !record.archive_moved()
                        && (include_deleted || !record.deleted)
                        && wanted.is_some_and(|status| record.status == status)
                })
                .collect()
        }
        // include_deleted 时只多放一类：软删且未归档的卡（含已完结的），状态取记录原值。
        None if include_deleted => with_deleted()
            .into_iter()
            .filter(|record| {
                !record.archive_moved() && (record.deleted || !record.status.is_closed())
            })
            .collect(),
        None => crate::ledger::task::list_open(data),
    };
    if let Some(limit) = limit {
        records.truncate(limit.max(1));
    }
    let tasks: Vec<_> = records
        .into_iter()
        .map(|record| {
            let mut row = json!({
                "id": record.id,
                "status": record.status.as_str(),
                "title": record.title,
                "headline": list_headline(&record),
                "updated_ms": record.updated_ms,
            });
            if include_deleted {
                row["deleted"] = json!(record.deleted);
            }
            row
        })
        .collect();
    let note = if include_deleted {
        "含软删卡（deleted=true，状态为记录原值）；步骤与结果用 show 取，已收尾须显式传 status=done"
    } else {
        "只含活跃任务；步骤与结果用 show 取，已收尾须显式传 status=done"
    };
    Ok(json!({
        "phase": "listed",
        "tasks": tasks,
        "note": note
    }))
}

/// 列表用的轻量一行摘要：当前步骤标题，退化为结果首行。
fn list_headline(record: &TaskRecord) -> String {
    if let Some(step) = record
        .steps
        .iter()
        .find(|step| step.n == record.cursor && !step.title.trim().is_empty())
    {
        return crate::clip_head(step.title.trim(), 120);
    }
    crate::clip_head(crate::first_line(&record.result), 120)
}

const SHOW_MAX_BYTES: usize = 8 * 1024;
const SHOW_FIELD_BYTES: usize = 1536;
// Each source byte can expand to at most six bytes when encoded in a JSON string.
const SHOW_DETAIL_PAGE_BYTES: usize = 1024;

pub(super) fn show_record(
    record: &TaskRecord,
    detail: Option<ShowDetail>,
    offset: Option<usize>,
) -> Result<Value, String> {
    match (detail, offset) {
        (Some(detail), offset) => show_detail(record, detail, offset.unwrap_or(0)),
        (None, None) => Ok(show_summary(record)),
        (None, Some(_)) => Err("show 的 offset 需要同时指定 detail".into()),
    }
}

fn show_task(data: &Path, args: &crate::agent::tools::task::TaskArgs) -> Result<Value, String> {
    let id = args.task_id.as_deref().map(str::trim).unwrap_or("");
    if id.is_empty() {
        return Err("缺少 task_id".into());
    }
    if args.offset.is_some() && args.detail.is_none() {
        return Err("show 的 offset 需要同时指定 detail".into());
    }
    let task_id = resolve_task(data, id)?;
    let Some(record) = crate::ledger::task::projected(data, &task_id) else {
        return Err(format!("找不到任务: {id}"));
    };
    show_record(&record, args.detail, args.offset)
}

fn show_summary(record: &TaskRecord) -> Value {
    let mut reply = json!({
        "phase":"shown",
        "task_id": record.id,
        "status": record.status.as_str(),
        "truncated_fields": [],
        "detail_hint": "长字段或历史事件用 show + detail 按字段读；续读传 next_offset。",
        "task": {
            "id": record.id,
            "status": record.status.as_str(),
            "runner": record.runner,
            "latest_job_id": record.jobs.last(),
            "last_reassign": record.last_reassign,
            "cursor": record.cursor,
            "step_count": record.steps.len(),
            "event_count": record.events.len(),
            "updated_ms": record.updated_ms
        }
    });
    let mut truncated = Vec::new();
    // Reserve space for the truncation metadata; prefer exact delivery and dispatch fields.
    let mut remaining = (SHOW_MAX_BYTES - 256usize).saturating_sub(reply.to_string().len());
    for detail in [
        ShowDetail::DeliveryState,
        ShowDetail::Dispatch,
        ShowDetail::Title,
        ShowDetail::Goal,
        ShowDetail::Steps,
        ShowDetail::Result,
        ShowDetail::DeliveryResult,
        ShowDetail::Links,
    ] {
        let (key, value) = show_field(detail, record);
        let overhead = key.len() + 4;
        let available = remaining.saturating_sub(overhead);
        let budget = match detail {
            ShowDetail::DeliveryState | ShowDetail::Dispatch => available,
            _ => available.min(SHOW_FIELD_BYTES),
        };
        let full_len = value.to_string().len();
        if full_len <= budget {
            reply["task"][key] = value;
            remaining -= full_len + overhead;
            continue;
        }
        truncated.push(key);
        let preview = match value {
            Value::String(text) => Some(json!(crate::clip_ends(&text, budget / 6))),
            Value::Array(_) if matches!(detail, ShowDetail::Steps) => {
                Some(step_preview(record, budget))
            }
            _ => None,
        };
        if let Some(preview) = preview {
            let len = preview.to_string().len();
            if len <= budget {
                reply["task"][key] = preview;
                remaining -= len + overhead;
            }
        }
    }
    reply["truncated_fields"] = json!(truncated);
    reply
}

fn step_preview(record: &TaskRecord, budget: usize) -> Value {
    use rumi_core::protocol::StepStatus;

    let steps = &record.steps;
    let start = steps
        .iter()
        .position(|step| step.n == record.cursor)
        .or_else(|| {
            steps
                .iter()
                .position(|step| {
                    !matches!(
                        step.status,
                        StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
                    )
                })
        })
        .unwrap_or(steps.len().saturating_sub(1));
    let mut items = Vec::new();
    let mut remaining = budget.saturating_sub(2);
    for step in steps.iter().skip(start).take(3) {
        let row = json!({
            "n": step.n,
            "status": step.status,
            "title": crate::clip_head(&step.title, 120),
        });
        let size = row.to_string().len() + usize::from(!items.is_empty());
        if size > remaining {
            break;
        }
        items.push(row);
        remaining -= size;
    }
    Value::Array(items)
}

fn show_field(detail: ShowDetail, record: &TaskRecord) -> (&'static str, Value) {
    match detail {
        ShowDetail::Title => ("title", json!(record.title)),
        ShowDetail::Goal => ("goal", json!(record.goal)),
        ShowDetail::Steps => ("steps", json!(record.steps)),
        ShowDetail::Events => ("events", json!(record.events)),
        ShowDetail::Links => ("links", json!(crate::task_ops::links_note_first(record))),
        ShowDetail::DeliveryState => ("delivery_state", record.delivery_state()),
        ShowDetail::DeliveryResult => ("delivery_result", json!(record.current_delivery_result())),
        ShowDetail::Dispatch => ("dispatch", json!(record.dispatch_spec)),
        ShowDetail::Result => ("result", json!(record.result)),
    }
}

fn show_detail(record: &TaskRecord, detail: ShowDetail, offset: usize) -> Result<Value, String> {
    let (field, value) = show_field(detail, record);
    let (format, text) = match value {
        Value::String(text) => ("text", text),
        other => ("json", other.to_string()),
    };
    if !text.is_char_boundary(offset) {
        return Err("show 的 offset 无效，请使用上次回执的 next_offset".into());
    }
    let end = text.floor_char_boundary(offset.saturating_add(SHOW_DETAIL_PAGE_BYTES));
    Ok(json!({
        "phase": "detail",
        "task_id": record.id,
        "field": field,
        "format": format,
        "offset": offset,
        "next_offset": (end < text.len()).then_some(end),
        "content": &text[offset..end],
    }))
}

fn board_tasks(data: &Path, done_limit: Option<usize>) -> Result<Value, String> {
    if !data.exists() {
        return Err(format!("数据目录不存在: {}", data.display()));
    }
    let board = crate::task_ops::board_data(data, done_limit);
    Ok(json!({"phase":"board","board":board}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools::task_read::{DENIED, ensure_allowed};
    use crate::security::perm::Policy;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rumi-task-queries-{}-{}",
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

    fn rpc(data: &Path, access: &Access, args: &Value) -> Result<Value, String> {
        execute_rpc_with(data, access, args, |_| {
            Err("当前连接没有 Hub 在途任务查询能力".into())
        })
    }

    fn save(data: &Path, record: &TaskRecord) {
        task::save(data, record).unwrap();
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
            save(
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
            );
        }
        let room = Access::for_session(Scope::Room, "alice").unwrap();
        let board = json!({"action":"board","size":1});
        let first = rpc(&fixture.0, &room, &board).unwrap();
        assert_eq!(first["total"], 2);
        assert_eq!(first["counts_by_status"], json!({"todo":1,"doing":1}));
        let second = json!({"action":"board","page":2,"size":1});
        let second = rpc(&fixture.0, &room, &second).unwrap();
        assert_eq!(second["total"], 2);
        assert_ne!(first["tasks"][0]["task_id"], second["tasks"][0]["task_id"]);

        // 旧状态名按核心账本映射到三态再筛：paused → todo。
        let filtered = json!({"action":"board","query":"订单","statuses":["paused"]});
        let result = rpc(&fixture.0, &room, &filtered).unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["tasks"][0]["task_id"], "waiting");
        let show = json!({"action":"show","task_id":result["tasks"][0]["task_id"]});
        let result = rpc(&fixture.0, &room, &show).unwrap();
        assert_eq!(result["task"]["status"], "todo");
        let bad = json!({"action":"board","statuses":["bogus"]});
        assert!(rpc(&fixture.0, &room, &bad).is_err());

        let dm = Access::for_session(Scope::Dm, "bob").unwrap();
        let result = rpc(&fixture.0, &dm, &board).unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["tasks"][0]["task_id"], "private");
        let denied = Policy::AllowList {
            patterns: vec![],
            shell: Vec::new(),
            reach: None,
        };
        assert!(ensure_allowed(&denied).is_err());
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
            save(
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
            );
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
                req.as_object_mut().unwrap().extend(filter.as_object().unwrap().clone());
                rpc(&fixture.0, room, &req).unwrap()
            }
        };
        assert_eq!(ids(&run(json!({"delivery":"delivered"})).await), ["done-card"]);
        assert_eq!(ids(&run(json!({"delivery":"awaiting"})).await), ["doing-card"]);
        assert_eq!(ids(&run(json!({"delivery":"none"})).await), ["todo-card"]);
        assert_eq!(ids(&run(json!({"completion":true})).await), ["done-card"]);
        assert_eq!(ids(&run(json!({"completion":false})).await).len(), 2);
        let bad = json!({"action":"board","delivery":"bogus"});
        assert!(rpc(&fixture.0, &room, &bad).is_err());
    }

    /// 停止一张在跑的卡：回到待办、不在待回执，在跑卡计数不变。
    #[tokio::test]
    async fn stopped_running_card_shows_as_todo_and_leaves_doing() {
        let fixture = Fixture::new();
        for id in ["stop-me", "still-running"] {
            save(
                &fixture.0,
                &TaskRecord {
                    id: id.into(),
                    title: "在跑".into(),
                    scope: "room".into(),
                    status: TaskStatus::Doing,
                    dispatch_id: format!("job-{id}"),
                    ..Default::default()
                },
            );
        }
        crate::ledger::control::record(
            &fixture.0,
            "stop-me",
            rumi_core::protocol::TaskAction::Stop,
            "alice",
            "stop-me",
            None,
        )
        .unwrap();
        let room = Access::for_session(rumi_core::protocol::Scope::Room, "alice").unwrap();
        let board = rpc(
            &fixture.0,
            &room,
            &json!({"action":"board","size":100,"statuses":["todo","doing","done"]}),
        )
        .unwrap();
        assert_eq!(board["counts_by_status"], json!({"todo":1,"doing":1}));
        let rows = board["tasks"].as_array().unwrap();
        let stopped = rows.iter().find(|row| row["task_id"] == "stop-me").unwrap();
        assert_eq!(stopped["status"], "todo");
        assert_eq!(stopped["delivery"], "none");
        assert_eq!(stopped["complete"], false);
        let awaiting = rpc(
            &fixture.0,
            &room,
            &json!({"action":"board","size":100,"statuses":["todo","doing","done"],"delivery":"awaiting"}),
        )
        .unwrap();
        assert_eq!(awaiting["total"], 1);
        assert_eq!(awaiting["tasks"][0]["task_id"], "still-running");
        // 默认看板也能把停止的卡当待办列出来。
        let default = rpc(&fixture.0, &room, &json!({"action":"board","size":100})).unwrap();
        assert_eq!(default["counts_by_status"], json!({"todo":1,"doing":1}));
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
        save(&fixture.0, &record);
        let alice = Access::for_rpc("alice", false).unwrap();
        let show = json!({"action":"show","task_id":record.id});
        for access in [
            Access::for_rpc("bob", false).unwrap(),
            Access::for_rpc("alice", true).unwrap(),
        ] {
            assert_eq!(rpc(&fixture.0, &access, &show).unwrap_err(), DENIED);
        }
        let denied = Policy::AllowList {
            patterns: vec!["rumi_executor".into()],
            shell: Vec::new(),
            reach: None,
        };
        assert_eq!(
            ensure_allowed(&denied).unwrap_err(),
            format!("工具未获授权: {NAME}")
        );
        let shown = rpc(&fixture.0, &alice, &show).unwrap();
        assert_eq!(shown["task_id"], record.id);
        let send = json!({"action":"send","task_id":record.id,"session_id":"registered"});
        assert!(rpc(&fixture.0, &alice, &send).unwrap_err().contains("参数无效"));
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
        save(&fixture.0, &alias);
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
        save(&external.0, &exact);
        let path = Path::new("log/task/exact-card.json");
        std::fs::rename(external.0.join(path), fixture.0.join(path)).unwrap();

        let room = Access::for_session(rumi_core::protocol::Scope::Room, "alice").unwrap();
        let dm = Access::for_session(rumi_core::protocol::Scope::Dm, "alice").unwrap();
        assert_eq!(resolve_task_record(&fixture.0, &dm, &exact.id).unwrap().id, exact.id);
        assert_eq!(resolve_task_record(&fixture.0, &room, &exact.id).unwrap_err(), DENIED);
        std::fs::remove_file(fixture.0.join(path)).unwrap();
        assert_eq!(
            resolve_task_record(&fixture.0, &room, &exact.id).unwrap().id,
            alias.id
        );
    }

    #[tokio::test]
    async fn reads_receipts_without_an_executor_adapter() {
        let fixture = Fixture::new();
        let room = Access::for_rpc("alice", true).unwrap();
        let model = TaskRecord {
            id: "task-model".into(),
            scope: "room".into(),
            runner: "test-executor".into(),
            result: "model receipt".into(),
            ..Default::default()
        };
        save(&fixture.0, &model);
        let show = json!({"action":"show","task_id":model.id});
        let shown = rpc(&fixture.0, &room, &show).unwrap();
        assert_eq!(shown["task"]["result"], "model receipt");
    }

    #[test]
    fn rpc_read_uses_session_access_and_serves_show() {
        use rumi_core::protocol::Scope;

        let fixture = Fixture::new();
        save(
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
        );
        let access = Access::for_rpc("bob", false).unwrap();
        let shown = rpc(
            &fixture.0,
            &access,
            &json!({"action":"show","task_id":"private"}),
        )
        .unwrap();
        assert_eq!(shown["task_id"], "private");
        let denied = Access::for_rpc("alice", false).unwrap();
        let error = rpc(
            &fixture.0,
            &denied,
            &json!({"action":"show","task_id":"private"}),
        )
        .unwrap_err();
        assert_eq!(error, DENIED);
        assert!(Access::for_rpc("", true).is_err());
        assert!(Access::for_session(Scope::Room, "alice").is_some());
    }

    #[tokio::test]
    async fn executor_tasks_read_custom_channels_only_after_policy_and_card_checks() {
        let fixture = Fixture::new();
        save(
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
        );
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
            reach: None,
        };
        assert!(ensure_allowed(&denied).unwrap_err().contains("未获授权"));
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
            let error = rpc(&fixture.0, &access, &args).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        for args in [list, json!({"action":"tasks"})] {
            let result = crate::agent::tools::task_read::execute_tasks_lookup(&access, &args)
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

    #[test]
    fn read_in_serves_list_and_board_from_hub_data() {
        let fixture = Fixture::new();
        save(
            &fixture.0,
            &TaskRecord {
                id: "card-list".into(),
                title: "列表卡".into(),
                status: TaskStatus::Todo,
                ..Default::default()
            },
        );
        let listed = execute_read(&fixture.0, &json!({"action":"list"})).unwrap();
        assert_eq!(listed["phase"], "listed");
        assert!(listed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == "card-list"));
        let board = execute_read(&fixture.0, &json!({"action":"board"})).unwrap();
        assert_eq!(board["phase"], "board");
        assert!(execute_read(&fixture.0, &json!({"action":"list", "status": "all"})).is_ok());
        assert!(execute_read(&fixture.0, &json!({"action":"create","text":"x"})).is_err());
    }

    #[test]
    fn show_keeps_current_state_without_returning_long_history() {
        use rumi_core::protocol::TaskStep;

        let fixture = Fixture::new();
        let history = "历史\n".repeat(6000);
        let record = TaskRecord {
            id: "show-summary".into(),
            runner: "workerone".into(),
            jobs: vec!["job-summary".into()],
            last_reassign: Some(crate::ledger::task::ReassignReceipt {
                runner: "mac".into(),
                error: Some("请先停止任务再改派".into()),
                at_ms: 1,
            }),
            cursor: 2,
            steps: (1..=20)
                .map(|n| TaskStep {
                    n,
                    title: format!("步骤 {n}"),
                    summary: history.clone(),
                    ..Default::default()
                })
                .collect(),
            events: vec![TaskStep {
                summary: history.clone(),
                ..Default::default()
            }],
            result: history,
            ..Default::default()
        };
        assert!(record.result.len() > 37_000);
        save(&fixture.0, &record);
        let reply = execute_read(&fixture.0, &json!({"action":"show", "task_id":record.id})).unwrap();
        assert!(reply.to_string().len() <= SHOW_MAX_BYTES);
        assert_eq!(reply["phase"], "shown");
        assert_eq!(reply["task"]["runner"], "workerone");
        assert_eq!(reply["task"]["latest_job_id"], "job-summary");
        assert_eq!(
            reply["task"]["last_reassign"]["error"],
            "请先停止任务再改派"
        );
        assert_eq!(reply["task"]["step_count"], 20);
        assert_eq!(reply["task"]["steps"][0]["n"], 2);
        assert_eq!(reply["task"]["event_count"], 1);
        assert!(reply["task"].get("events").is_none());
        assert!(reply["truncated_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("result")));
    }

    #[tokio::test]
    async fn show_detail_pages_round_trip_utf8_and_json() {
        use rumi_core::protocol::TaskStep;

        let fixture = Fixture::new();
        let record = TaskRecord {
            id: "show-detail".into(),
            result: format!("起{}", "终\"\\\n\u{0000}".repeat(800)),
            events: vec![TaskStep {
                summary: "回报".repeat(600),
                ..Default::default()
            }],
            ..Default::default()
        };
        save(&fixture.0, &record);
        for (field, format, expected) in [
            ("result", "text", record.result.clone()),
            ("events", "json", json!(record.events).to_string()),
        ] {
            let mut offset = 0;
            let mut combined = String::new();
            loop {
                let args = json!({
                    "action":"show", "task_id":record.id, "detail":field, "offset":offset,
                });
                let reply = execute_read(&fixture.0, &args).unwrap();
                assert!(reply.to_string().len() <= SHOW_MAX_BYTES);
                assert_eq!(reply["format"], format);
                combined.push_str(reply["content"].as_str().unwrap());
                match reply["next_offset"].as_u64() {
                    Some(next) => {
                        assert!(next > offset);
                        offset = next;
                    }
                    None => break,
                }
            }
            assert_eq!(combined, expected);
        }
        let error = execute_read(
            &fixture.0,
            &json!({"action":"show", "task_id":record.id, "detail":"result", "offset":1}),
        )
        .unwrap_err();
        assert!(error.contains("next_offset"));
    }
}
