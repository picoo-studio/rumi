//! Read models for the task board and legacy dispatches.

use super::*;
use crate::ledger;

/// 展示用步骤：没有计划步骤时回落到工具事件窗口。折写过的卡不回落——
/// 已完成项折进 result 之后，步骤区突然冒出一堆工具事件行反而看不清还差什么。
pub fn display_steps(rec: &TaskRecord) -> &[TaskStep] {
    if rec.steps.is_empty() && !ledger::task_fold::has_done_section(&rec.result) {
        &rec.events
    } else {
        &rec.steps
    }
}

/// 列表/推送用的步骤：没有计划步骤时只回退事件窗口，并压掉长摘要。
/// 卡片详情和事件面板仍读完整记录，列表不该为一段旧工具输出付整包体积。
const LIST_STEP_SUMMARY_CHARS: usize = 240;
const LIST_STEP_TITLE_CHARS: usize = 120;

fn list_steps(rec: &TaskRecord) -> Vec<TaskStep> {
    if !rec.steps.is_empty() || ledger::task_fold::has_done_section(&rec.result) {
        return rec.steps.clone();
    }
    rec.events
        .iter()
        .map(|step| {
            let mut step = step.clone();
            step.title = crate::clip_head(&step.title, LIST_STEP_TITLE_CHARS);
            step.summary = crate::clip_head(&step.summary, LIST_STEP_SUMMARY_CHARS);
            step
        })
        .collect()
}

pub fn merge_sources(data: &Path, id: &str) -> std::collections::HashSet<String> {
    let mut sources = std::collections::HashSet::new();
    let mut pending = vec![id.to_string()];
    while let Some(id) = pending.pop() {
        if let Some(merged_from) = super::inspect(data, &id, |record| record.merged_from.clone()) {
            for source in merged_from {
                if sources.insert(source.clone()) {
                    pending.push(source);
                }
            }
        }
    }
    sources
}

/// 全部可读的未删除任务记录，沿用快照顺序（更新时间倒序，同时间按 ID 升序）。
/// 终态复用任务视图投影；读取不改写快照。
pub fn list(data: &Path) -> Vec<TaskRecord> {
    project_list(data, snapshots(data))
}

pub(crate) fn project_list(data: &Path, mut records: Vec<TaskRecord>) -> Vec<TaskRecord> {
    for record in &mut records {
        project_dependency(data, record);
    }
    records
}

/// 活跃任务（未删除、未归档、未关闭）。初始化与默认列表只该看到这些。
pub fn list_open(data: &Path) -> Vec<TaskRecord> {
    let records: Vec<TaskRecord> = snapshots(data)
        .into_iter()
        .filter(|record| record.archived.is_empty() && !record.status.is_closed())
        .collect();
    project_list(data, records)
}

/// 详情与列表共用事件投影，但不为单卡查询重算所有提出人的视图。
///
/// 单卡读取按盘上时间戳回读：外部进程落终态后同进程的 `show` 立刻能看到，
/// 不必等后台刷新；只读，不回灌缓存。
pub fn projected(data: &Path, id: &str) -> Option<TaskRecord> {
    projected_if(data, id, || None, |_| true)
}

pub(crate) fn projected_if(
    data: &Path,
    id: &str,
    resolve_alias: impl FnOnce() -> Option<String>,
    include: impl FnOnce(&TaskRecord) -> bool,
) -> Option<TaskRecord> {
    let mut record = load_current(data, id).or_else(|| {
        let alias = resolve_alias()?;
        load_current(data, &alias)
    })?;
    if !include(&record) {
        return None;
    }
    // 快照即写侧投影：单卡读取直接回读落盘状态，不再按 job 行重算。
    project_dependency(data, &mut record);
    Some(record)
}

fn project_dependency(data: &Path, record: &mut TaskRecord) {
    if let Some((status, result)) =
        queued_dependency_projection(data, record.status.as_str(), &record.depends_on)
    {
        record.dependency_blocked = status == TaskStatus::Paused;
        record.status = status;
        record.result = result;
    }
}

fn queued_dependency_projection(
    data: &Path,
    status: &str,
    depends_on: &[String],
) -> Option<(TaskStatus, String)> {
    if status != TaskStatus::Queued.as_str() || depends_on.is_empty() {
        return None;
    }
    Some(match dependency_wait(data, depends_on)? {
        // 前置终态失败：卡停止等待外部条件，归入 paused（阻塞细分由 result 说明）。
        DependencyWait::Blocked(reason) => (TaskStatus::Paused, reason),
        DependencyWait::Pending(reason) => (TaskStatus::Queued, reason),
    })
}

/// 无任务记录的旧对话行：没有快照可读，按链 phase 归一显示状态。
/// 有记录的卡一律读快照（写侧投影），不走这里。
fn legacy_row_status(status: &str, result: &str) -> String {
    match (status, result) {
        ("error", rumi_core::protocol::STOPPED) => "cancelled".into(),
        ("cleared" | "blocked" | "continue" | "handoff", _) => "paused".into(),
        _ => status.to_string(),
    }
}

fn kind_str(k: TaskKind) -> &'static str {
    match k {
        TaskKind::Simple => "simple",
        TaskKind::Planned => "planned",
    }
}

/// tasks 页数据：有记录的卡读快照（写侧投影），叠上步骤等字段；
/// 再补上 kind 为空、仍在排队或执行的普通派发，让进行中的任务可见。
pub fn view(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: &str,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo(data, rows, Some(person), None, |_| true)
}

/// 单张卡的完整投影：列表快照对已结束的卡只带摘要，详情按需取这一份。
/// 软删卡也在内（`view` 会剔掉它们），最近删除里点开还能看全。
pub fn view_one(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: &str,
    id: &str,
) -> Option<rumi_core::protocol::Task> {
    view_in_repo(data, rows, Some(person), None, |candidate| {
        candidate == id
    })
    .into_iter()
    .find(|task| task.id == id)
    .or_else(|| {
        view_with_deleted(data, rows, person)
            .into_iter()
            .find(|task| task.id == id)
    })
}

pub(crate) fn paused_recovery_views(
    data: &Path,
    rows: &[ledger::JobRecord],
    selected: impl Fn(&str) -> bool,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo(data, rows, None, None, selected)
}

pub(crate) fn dependencies_visible(
    data: &Path,
    person: &str,
    ids: &std::collections::HashSet<String>,
    needs_board: bool,
) -> bool {
    if ids.is_empty() {
        return true;
    }
    // Modern room cards have their own board row. Preserve the legacy/DM
    // origin rules and the board's merge-source exclusion.
    if !needs_board {
        let blocks = |record: &TaskRecord| record.merged_from.iter().any(|id| ids.contains(id));
        if let Some(hidden) = ledger::cache::with(data, |state| state.records.values().any(blocks))
        {
            return !hidden;
        }
    }
    let rows = ledger::query(
        data,
        &ledger::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    let visible: std::collections::HashSet<_> = view(data, &rows, person)
        .into_iter()
        .map(|task| task.id)
        .collect();
    ids.is_subset(&visible)
}

/// 变更动作用的任务查找：默认视图 + 软删卡按记录投影补进来。
///
/// 软删卡的 job 行常跟着一起没了，`view` 里又被 `deleted` 集合剔掉，于是
/// 任何按 id 找不到的报错都会落到「任务不存在或不可见」。这里按记录直接投影，
/// 状态取记录原值。软删卡的 `source.from` 常为空串，这批不按提出人过滤，
/// 否则这些卡永远改不动。
pub fn view_with_deleted(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: &str,
) -> Vec<rumi_core::protocol::Task> {
    let mut tasks = view(data, rows, person);
    let known: std::collections::HashSet<String> =
        tasks.iter().map(|task| task.id.clone()).collect();
    let deleted = matching(data, |record| record.deleted && !known.contains(&record.id));
    tasks.extend(deleted.into_iter().map(task_from_record));
    tasks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_snapshot_survives_stale_job_rows() {
        let data =
            std::env::temp_dir().join(format!("rumi-card-dispatch-{}", rumi_core::protocol::nid()));
        let record = TaskRecord {
            id: "card".into(),
            goal: "Current dispatch".into(),
            scope: "room".into(),
            source: TaskSource {
                from: "owner".into(),
                ..Default::default()
            },
            jobs: vec!["card".into(), "current".into()],
            dispatch_id: "current-dispatch".into(),
            status: TaskStatus::Queued,
            result: "Current snapshot".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        save(
            &data,
            &TaskRecord {
                id: "legacy".into(),
                jobs: vec!["legacy".into()],
                dispatch_id: String::new(),
                status: TaskStatus::Done,
                ..record.clone()
            },
        )
        .unwrap();
        ledger::persist_meta(
            &data,
            "card",
            "owner",
            "runner",
            "done",
            "Old goal",
            "Old receipt",
            1,
            "",
            "task",
            "room",
            "",
        );
        ledger::persist_meta(
            &data, "old-job", "owner", "runner", "cleared", "Old job", "", 2, "card", "task",
            "room", "",
        );
        ledger::persist_meta(
            &data,
            "legacy",
            "owner",
            "runner",
            "done",
            "Legacy goal",
            "Legacy receipt",
            3,
            "",
            "task",
            "room",
            "",
        );
        let rows = ledger::query(
            &data,
            &ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let shown = view(&data, &rows, "owner")
            .into_iter()
            .find(|task| task.id == "card")
            .unwrap();
        assert_eq!(
            (
                shown.status.as_str(),
                shown.job_id.as_str(),
                shown.result.as_str()
            ),
            ("queued", "current", "Current snapshot")
        );
        assert_eq!(load(&data, "card").unwrap().status, TaskStatus::Queued);
        assert_eq!(load(&data, "legacy").unwrap().status, TaskStatus::Done);
        assert_eq!(projected(&data, "card").unwrap().status, TaskStatus::Queued);
        assert_eq!(projected(&data, "legacy").unwrap().status, TaskStatus::Done);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn list_and_single_card_read_snapshot_without_folding_job_rows() {
        let data =
            std::env::temp_dir().join(format!("rumi-card-noscan-{}", rumi_core::protocol::nid()));
        // 旧链卡：快照已收口为 done，但 log/jobs 末行是 error。
        // 读时重算会按末行把状态翻成 failed；统一读投影后必须仍是 done。
        let record = TaskRecord {
            id: "card".into(),
            goal: "Settled".into(),
            scope: "room".into(),
            source: TaskSource {
                from: "owner".into(),
                ..Default::default()
            },
            jobs: vec!["job-x".into()],
            dispatch_id: String::new(),
            status: TaskStatus::Done,
            result: "已结案".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        ledger::persist_meta(
            &data, "job-x", "owner", "runner", "error", "Goal", "执行失败", 1, "", "task",
            "room", "",
        );
        let rows = ledger::query(
            &data,
            &ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        assert_eq!(rows.iter().find(|r| r.id == "job-x").unwrap().phase, "error");
        let listed = list(&data).into_iter().find(|r| r.id == "card").unwrap();
        assert_eq!(listed.status, TaskStatus::Done);
        assert_eq!(projected(&data, "card").unwrap().status, TaskStatus::Done);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn list_projection_clips_legacy_event_text() {
        let record = TaskRecord {
            id: "legacy-long".into(),
            goal: "Goal".into(),
            status: TaskStatus::Running,
            events: vec![TaskStep {
                n: 1,
                title: "t".repeat(400),
                summary: "s".repeat(2000),
                ..Default::default()
            }],
            ..Default::default()
        };
        let task = task_from_record(record);
        assert_eq!(task.steps.len(), 1);
        assert_eq!(task.steps[0].title.chars().count(), 120);
        assert_eq!(task.steps[0].summary.chars().count(), 240);
    }

    #[test]
    fn single_card_projection_keeps_its_latest_job_without_building_other_cards() {
        let data =
            std::env::temp_dir().join(format!("rumi-card-projection-{}", std::process::id()));
        for id in ["card-a", "card-b"] {
            save(
                &data,
                &TaskRecord {
                    id: id.into(),
                    goal: format!("Goal for {id}"),
                    status: TaskStatus::Running,
                    scope: "room".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            ledger::persist_meta(
                &data, id, "owner", "runner", "inflight", "Goal", "", 1, "", "task", "room", "",
            );
        }
        ledger::persist_meta(
            &data,
            "follow-up",
            "owner",
            "runner",
            "error",
            "Follow-up",
            "Failed",
            2,
            "card-a",
            "task",
            "room",
            "",
        );
        let rows = ledger::query(
            &data,
            &ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let board = view(&data, &rows, "owner");
        assert_eq!(board.len(), 2);

        let record = load(&data, "card-a").unwrap();
        let selected = std::collections::HashMap::from([(record.id.as_str(), &record)]);
        let views = view_in_repo(&data, &rows, None, Some(&selected), |_| true);
        let [card] = views.as_slice() else {
            panic!("expected only card-a, built {} views", views.len());
        };
        // 单卡视图只建卡-a，job_id 取最新一行；状态读快照（写侧投影），
        // 不再因 follow-up 的 error 行在读时把 Running 翻成 Failed。
        assert_eq!(card.job_id, "follow-up");
        assert_eq!(card.status, "running");
        assert_eq!(
            card.status,
            board.iter().find(|row| row.id == card.id).unwrap().status
        );
        assert_eq!(
            projected(&data, "card-a").unwrap().status,
            TaskStatus::Running
        );
        let is_running = |snapshot: &TaskRecord| snapshot.status == TaskStatus::Running;
        assert_eq!(
            projected_if(&data, "card-a", || None, is_running)
                .unwrap()
                .status,
            TaskStatus::Running
        );
        assert!(projected_if(&data, "card-a", || None, |snapshot| !is_running(snapshot)).is_none());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn single_card_projection_ignores_review_rows_for_legacy_status() {
        let data = std::env::temp_dir().join(format!(
            "rumi-card-projection-review-{}",
            rumi_core::protocol::nid()
        ));
        save(
            &data,
            &TaskRecord {
                id: "legacy-card".into(),
                goal: "Legacy card".into(),
                status: TaskStatus::Running,
                scope: "room".into(),
                source: TaskSource {
                    from: "owner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        ledger::persist_meta(
            &data,
            "legacy-card",
            "owner",
            "runner",
            "inflight",
            "Legacy card",
            "",
            1,
            "",
            "task",
            "room",
            "",
        );
        ledger::persist_meta(
            &data,
            "legacy-card-review",
            "owner",
            "runner",
            "error",
            "Review receipt",
            "Review failed",
            2,
            "legacy-card",
            "review",
            "room",
            "",
        );

        assert_eq!(
            projected(&data, "legacy-card").unwrap().status,
            TaskStatus::Running
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn single_card_projection_keeps_paused_legacy_snapshot_on_error_row() {
        let data = std::env::temp_dir().join(format!(
            "rumi-card-projection-legacy-paused-{}",
            rumi_core::protocol::nid()
        ));
        save(
            &data,
            &TaskRecord {
                id: "legacy-paused".into(),
                goal: "Legacy paused".into(),
                status: TaskStatus::Paused,
                scope: "room".into(),
                source: TaskSource {
                    from: "owner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        ledger::persist_meta(
            &data,
            "legacy-paused",
            "owner",
            "runner",
            "error",
            "Legacy paused",
            "Execution failed",
            1,
            "",
            "task",
            "room",
            "",
        );

        assert_eq!(
            projected(&data, "legacy-paused").unwrap().status,
            TaskStatus::Paused
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn single_card_projection_ignores_cross_card_jobs_in_legacy_snapshot() {
        let data = std::env::temp_dir().join(format!(
            "rumi-card-projection-cross-card-{}",
            rumi_core::protocol::nid()
        ));
        save(
            &data,
            &TaskRecord {
                id: "legacy-a".into(),
                goal: "Legacy A".into(),
                status: TaskStatus::Running,
                scope: "room".into(),
                source: TaskSource {
                    from: "owner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        ledger::persist_meta(
            &data, "legacy-a", "owner", "runner", "inflight", "Legacy A", "", 1, "", "task",
            "room", "",
        );
        ledger::persist_meta(
            &data, "b-root", "owner", "runner", "inflight", "B root", "", 2, "", "task", "room",
            "",
        );
        ledger::persist_meta(
            &data, "b-job", "owner", "runner", "error", "B child", "B failed", 3, "b-root",
            "task", "room", "",
        );
        let mut record = load(&data, "legacy-a").unwrap();
        record.jobs.push("b-job".into());
        save(&data, &record).unwrap();

        assert_eq!(projected(&data, "legacy-a").unwrap().status, TaskStatus::Running);
        std::fs::remove_dir_all(&data).unwrap();
    }
}

/// 「最近删除」：被软删的任务，按最后改动时间新的在前。
///
/// 与 [`view`] 分开取数：已删任务的 job 行可能一起没了，按记录直接投影，
/// 只带列表与详情读得懂的字段。`person` 为空表示不限提出人。
pub fn view_deleted(data: &Path, person: &str, limit: usize) -> Vec<rumi_core::protocol::Task> {
    let mut records: Vec<TaskRecord> = matching(data, |record| {
        record.deleted && (person.is_empty() || record.source.from == person)
    });
    records.truncate(limit);
    records.into_iter().map(task_from_record).collect()
}

fn task_from_record(record: TaskRecord) -> rumi_core::protocol::Task {
    use rumi_core::protocol::{Scope, Task};
    let title = if record.requirement_updates.is_empty() || record.title.trim().is_empty() {
        record.goal.trim()
    } else {
        record.title.trim()
    };
    let title = if title.is_empty() {
        record.title.trim()
    } else {
        title
    };
    let title = if title.is_empty() {
        record.id.clone()
    } else {
        crate::clip_head(title.lines().next().unwrap_or_default(), 200)
    };
    Task {
        title,
        id: record.id.clone(),
        job_id: record
            .jobs
            .last()
            .cloned()
            .unwrap_or_else(|| record.id.clone()),
        jobs: record.jobs.clone(),
        scope: Scope::Room,
        peer: None,
        from: record.source.from.clone(),
        runner: record.runner.clone(),
        execution_device: record.execution_device.clone(),
        context_bytes: None,
        status: record.display_status().into(),
        result: crate::clip_ends(&record.result, 2000),
        delivery_result: delivery_preview(&record),
        created_ms: record.created_ms,
        updated_ms: record.updated_ms,
        priority: record.priority,
        resources: record.resources.clone(),
        depends_on: record.depends_on.clone(),
        queue_order: 0,
        todos: Vec::new(),
        kind: kind_str(record.kind).into(),
        source: record.source.kind.as_str().into(),
        cursor: record.cursor,
        steps: list_steps(&record),
        goal: record.goal.clone(),
        scope_note: record.scope_note.clone(),
        no_go: record.no_go.clone(),
        acceptance: record.acceptance.clone(),
        acceptance_result: record.acceptance_result.clone(),
        external_links: record.external_links.clone(),
        cron: cron_of(&record.source.submission_id)
            .unwrap_or_default()
            .to_string(),
        confirmation: record.confirmation.clone(),
    }
}

fn delivery_preview(record: &TaskRecord) -> String {
    match record.status {
        TaskStatus::Paused | TaskStatus::Failed => {
            crate::clip_ends(record.current_delivery_result(), 4000)
        }
        _ => String::new(),
    }
}

fn view_in_repo(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: Option<&str>,
    projected_records: Option<&std::collections::HashMap<&str, &TaskRecord>>,
    selected: impl Fn(&str) -> bool,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo_recs(data, rows, person, projected_records, selected)
}

fn view_in_repo_recs(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: Option<&str>,
    projected_records: Option<&std::collections::HashMap<&str, &TaskRecord>>,
    selected: impl Fn(&str) -> bool,
) -> Vec<rumi_core::protocol::Task> {
    use rumi_core::protocol::{Scope, Task};
    use std::collections::{HashMap, HashSet};
    let mut recs: HashMap<String, TaskRecord> =
        all(data).into_iter().map(|r| (r.id.clone(), r)).collect();
    if ledger::cache::with(data, |_| ()).is_some() {
        // `recs` 按任务 id 建键，job 行里只有 job id：先经 `log/task/job/{job}`
        // 的归属换成任务 id，再喂 `fresh_record`。直接拿 `row.id` 会让记录文件永远
        // 查不到（`log/task/{job_id}.json` 不存在），刷新循环整体空转。
        let task_ids: HashSet<String> =
            rows.iter().filter_map(|row| owner(data, &row.id)).collect();
        for id in task_ids {
            let refreshed =
                ledger::cache::fresh_record(data, &id).unwrap_or_else(|| load_disk(data, &id));
            match refreshed {
                Some(record) => {
                    recs.insert(id, record);
                }
                None => {
                    recs.remove(&id);
                }
            }
        }
    }
    let cleared: HashSet<_> = rows
        .iter()
        .filter(|row| row.phase == "cleared")
        .map(|row| row.id.as_str())
        .collect();
    let reviews: HashSet<_> = rows
        .iter()
        .filter(|row| row.kind == "review")
        .map(|row| row.id.as_str())
        .collect();
    // A persisted task is its own control boundary, even if its first job
    // references an older conversation or another task.
    let mut rows = rows.to_vec();
    let indexed: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
    for rec in recs.values().filter(|rec| {
        !rec.deleted
            && !rec.source.from.is_empty()
            && !rec.goal.is_empty()
            && matches!(rec.scope.as_str(), "room" | "dm")
            && !indexed.contains(&rec.id)
    }) {
        rows.push(ledger::JobRecord {
            id: rec.id.clone(),
            from: rec.source.from.clone(),
            runner: rec.runner.clone(),
            phase: rec.display_status().into(),
            task: rec.goal.clone(),
            result: rec.result.clone(),
            snippet: String::new(),
            submission_id: rec.source.submission_id.clone(),
            parent: String::new(),
            kind: "managed_task".into(),
            scope: rec.scope.clone(),
            created_ms: rec.created_ms,
            updated_ms: rec.updated_ms,
        });
    }
    for row in &mut rows {
        if let Some(rec) = recs.get(&row.id) {
            row.parent.clear();
            row.kind = "managed_task".into();
            if !rec.scope.is_empty() {
                row.scope = rec.scope.clone();
            }
            if !rec.source.from.is_empty() {
                row.from = rec.source.from.clone();
            }
        }
        // cleared 只隐藏无任务记录的旧对话；有记录的任务仍可查看和续跑。
        // 状态以快照（写侧投影）为准，不再按 cleared 链重算。
        if row.phase == "cleared" {
            if let Some(rec) = recs.values().find(|rec| {
                rec.dispatch_id.is_empty() && (rec.id == row.id || rec.jobs.contains(&row.id))
            }) {
                row.phase = rec.status.as_str().into();
            }
        }
    }
    // Keep the full lineage and merge index, but only build views that the caller uses.
    let includes =
        |id: &str| selected(id) && projected_records.is_none_or(|records| records.contains_key(id));
    let mut tasks = ledger::task_list(&rows, person, &includes);
    let deleted: HashSet<String> = recs
        .values()
        .filter(|rec| rec.deleted)
        .map(|rec| rec.id.clone())
        .collect();
    let merged: HashSet<String> = recs
        .values()
        .flat_map(|rec| rec.merged_from.iter().cloned())
        .collect();
    tasks.retain(|task| {
        !deleted.contains(&task.id)
            && !merged.contains(&task.id)
            && (task.status != "cleared"
                || recs
                    .get(&task.id)
                    .is_some_and(|rec| !rec.dispatch_id.is_empty()))
    });
    for task in &mut tasks {
        if task.status == "accepted" {
            task.status = "done".into();
        }
        if let Some(rec) = recs.get(&task.id) {
            let projected =
                projected_records.and_then(|records| records.get(task.id.as_str()).copied());
            let mut current = std::borrow::Cow::Borrowed(projected.unwrap_or(rec));
            let legacy = rec.dispatch_id.is_empty();
            let cleared_legacy = legacy && cleared.contains(task.job_id.as_str());
            if cleared_legacy && !current.pending.is_empty() {
                current.to_mut().pending.clear();
            }
            let rec = current.as_ref();
            for job in &rec.jobs {
                if !task.jobs.contains(job) {
                    task.jobs.push(job.clone());
                }
            }
            // 旧记录的 goal 可能已更新，而 title 仍是最初请求；续派记录则保留完整 goal。
            let title = if rec.requirement_updates.is_empty() || rec.title.trim().is_empty() {
                rec.goal.trim()
            } else {
                rec.title.trim()
            };
            let title = if title.is_empty() {
                rec.title.trim()
            } else {
                title
            };
            if !title.is_empty() {
                task.title = crate::clip_head(title.lines().next().unwrap_or_default(), 200);
            }
            task.kind = kind_str(rec.kind).into();
            task.source = rec.source.kind.as_str().into();
            task.cron = cron_of(&rec.source.submission_id)
                .unwrap_or_default()
                .to_string();
            task.cursor = rec.cursor;
            task.steps = list_steps(rec);
            task.goal = rec.goal.clone();
            task.scope_note = rec.scope_note.clone();
            task.no_go = rec.no_go.clone();
            task.acceptance = rec.acceptance.clone();
            task.acceptance_result = rec.acceptance_result.clone();
            task.delivery_result = delivery_preview(rec);
            task.external_links = rec.external_links.clone();
            task.confirmation = rec.confirmation.clone();
            task.execution_device = rec.execution_device.clone();
            if projected_records.is_none() {
                task.context_bytes =
                    Some(if cleared_legacy && !recs[&task.id].pending.is_empty() {
                        ledger::context::measured_bytes(rec)
                    } else {
                        ledger::cache::with(data, |state| state.context_bytes(&rec.id))
                            .flatten()
                            .unwrap_or_else(|| ledger::context::measured_bytes(rec))
                    });
            }
            if ledger::control::pending_confirmation(rec).is_some()
                || rec.result.contains(WRITEBACK_ERROR_NOTE_PREFIX)
                || rec.awaiting_receipt_review()
            {
                task.runner = rec.runner.clone();
                task.result = crate::clip_ends(&rec.result, 2000);
            }
            task.priority = rec.priority;
            task.created_ms = rec.created_ms;
            task.resources = rec.resources.clone();
            task.depends_on = rec.depends_on.clone();
            // 快照即写侧投影：旧链卡与续派卡都直接回读落盘状态。
            task.status = rec.status.as_str().into();
            if !legacy {
                task.status = rec.display_status().into();
                task.runner.clone_from(&rec.runner);
                task.result = crate::clip_ends(&rec.result, 2000);
                if let Some(job) = rec
                    .jobs
                    .iter()
                    .rev()
                    .find(|job| !reviews.contains(job.as_str()))
                {
                    task.job_id.clone_from(job);
                }
            }
            if legacy
                && task.status == "paused"
                && (rec.status == TaskStatus::Paused || task.result.is_empty())
            {
                task.result = crate::clip_ends(&rec.result, 2000);
            }
            // 依赖等待叠在快照状态之上。
            if let Some((status, reason)) =
                queued_dependency_projection(data, &task.status, &rec.depends_on)
            {
                task.status = if status == TaskStatus::Paused {
                    "blocked".into()
                } else {
                    status.as_str().into()
                };
                task.result = reason;
            }
        } else {
            let origin = ledger::root(&rows, &task.job_id).expect("task has an origin row");
            let latest = rows.iter().find(|row| row.id == task.job_id).unwrap();
            task.context_bytes = Some(ledger::context::measured_bytes(&TaskRecord {
                goal: origin.task.clone(),
                result: latest.result.clone(),
                ..Default::default()
            }));
            task.status = legacy_row_status(&task.status, &task.result);
        }
    }
    let known: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
    for row in &rows {
        if !includes(&row.id)
            || !row.kind.is_empty()
            || !row.parent.is_empty()
            || !matches!(row.phase.as_str(), "queued" | "inflight")
            || known.contains(&row.id)
            || deleted.contains(&row.id)
            || merged.contains(&row.id)
        {
            continue;
        }
        let (scope, peer) = match row.scope.as_str() {
            "room" => (Scope::Room, None),
            "dm" if person.is_none_or(|person| row.from == person) => {
                (Scope::Dm, Some(row.runner.clone()))
            }
            "dm" if person == Some(row.runner.as_str()) => (Scope::Dm, Some(row.from.clone())),
            _ => continue,
        };
        let title = if row.task.starts_with("[WIP]") {
            crate::clip_head(&row.task, 600)
        } else {
            crate::clip_head(&format!("[WIP] {}", row.task), 600)
        };
        tasks.push(Task {
            id: row.id.clone(),
            job_id: row.id.clone(),
            jobs: vec![row.id.clone()],
            scope,
            peer,
            from: row.from.clone(),
            runner: row.runner.clone(),
            execution_device: String::new(),
            context_bytes: Some(ledger::context::measured_bytes(&TaskRecord {
                goal: row.task.clone(),
                result: row.result.clone(),
                ..Default::default()
            })),
            title,
            status: row.phase.clone(),
            result: crate::clip_ends(&row.result, 2000),
            created_ms: row.created_ms,
            updated_ms: row.updated_ms,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: "simple".into(),
            source: "chat".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            delivery_result: String::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        });
    }
    tasks.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    tasks
}
