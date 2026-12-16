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

pub(crate) fn project_list(data: &Path, records: Vec<TaskRecord>) -> Vec<TaskRecord> {
    let mut records = project_records(data, records, None);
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
    // Dispatch-bound cards only accept state changes at ledger write time.
    if !record.dispatch_id.is_empty() {
        project_dependency(data, &mut record);
        return Some(record);
    }
    project_single_record(data, &mut record, None);
    project_dependency(data, &mut record);
    Some(record)
}

fn project_dependency(data: &Path, record: &mut TaskRecord) {
    if let Some((status, result)) =
        queued_dependency_projection(data, record.status.as_str(), &record.depends_on)
    {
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
        DependencyWait::Blocked(reason) => (TaskStatus::Blocked, reason),
        DependencyWait::Pending(reason) => (TaskStatus::Queued, reason),
    })
}

fn project_records(
    data: &Path,
    mut records: Vec<TaskRecord>,
    repo: Option<&Path>,
) -> Vec<TaskRecord> {
    if records.iter().all(|record| !record.dispatch_id.is_empty()) {
        return records;
    }
    if records.len() == 1 {
        if let Some(record) = records.first_mut() {
            project_single_record(data, record, repo);
        }
        return records;
    }
    let rows = ledger::query(
        data,
        &ledger::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    let by_id: std::collections::HashMap<_, _> =
        rows.iter().map(|row| (row.id.as_str(), row)).collect();
    for record in records
        .iter_mut()
        .filter(|record| record.dispatch_id.is_empty())
    {
        project_accepted(data, record, |id| by_id.get(id).copied(), repo);
    }
    let projected_records: std::collections::HashMap<_, _> = records
        .iter()
        .filter(|record| record.dispatch_id.is_empty())
        .map(|record| (record.id.as_str(), record))
        .collect();
    let projected: std::collections::HashMap<_, _> =
        view_in_repo(data, &rows, None, repo, Some(&projected_records), |_| true)
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
    for record in records
        .iter_mut()
        .filter(|record| record.dispatch_id.is_empty())
    {
        let Some(task) = projected.get(&record.id) else {
            continue;
        };
        if task.status == "blocked" && record.awaiting_receipt_review() {
            record.status = TaskStatus::Blocked;
            continue;
        }
        let Some(row) = by_id.get(task.job_id.as_str()) else {
            continue;
        };
        if matches!(
            row.phase.as_str(),
            "done"
                | "accepted"
                | "error"
                | "failed"
                | "cleared"
                | "paused"
                | "cancelled"
                | "not_executed"
        ) {
            if let Some(status) = TaskStatus::from_phase(&task.status, &task.result) {
                record.status = status;
            }
            if row.phase == "cleared" {
                record.pending.clear();
            }
        }
    }
    records
}

fn project_single_record(data: &Path, record: &mut TaskRecord, repo: Option<&Path>) {
    let rows = ledger::related_rows(data, record);
    let by_id: std::collections::HashMap<_, _> =
        rows.iter().map(|row| (row.id.as_str(), row)).collect();
    project_accepted(data, record, |id| by_id.get(id).copied(), repo);
    let projected_records: std::collections::HashMap<_, _> =
        std::collections::HashMap::from([(record.id.as_str(), &*record)]);
    let scoped_records: std::collections::HashMap<_, _> =
        std::collections::HashMap::from([(record.id.clone(), record.clone())]);
    let Some(task) = view_in_repo_recs(
        data,
        &rows,
        None,
        repo,
        Some(&projected_records),
        |_| true,
        Some(scoped_records),
    )
    .into_iter()
    .find(|task| task.id == record.id)
    else {
        return;
    };
    if task.status == "blocked" && record.awaiting_receipt_review() {
        record.status = TaskStatus::Blocked;
        return;
    }
    let Some(row) = by_id.get(task.job_id.as_str()).copied() else {
        return;
    };
    if matches!(
        row.phase.as_str(),
        "done"
            | "accepted"
            | "error"
            | "failed"
            | "cleared"
            | "paused"
            | "cancelled"
            | "not_executed"
    ) {
        if let Some(status) = TaskStatus::from_phase(&task.status, &task.result) {
            record.status = status;
        }
        if row.phase == "cleared" {
            record.pending.clear();
        }
    }
}

/// 启动时修复旧快照；列表投影本身不写盘。
/// 已验收的断线暂停仅在提交位于 origin/main 后收口。
pub fn reconcile(data: &Path) -> std::io::Result<()> {
    reconcile_with_repo(data, || {
        Ok(crate::client::device::resolved_update_repo(
            &std::env::current_dir()?,
        ))
    })
}

fn reconcile_with_repo(
    data: &Path,
    resolve_repo: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
) -> std::io::Result<()> {
    let legacy = matching(data, |record| {
        !record.deleted && record.dispatch_id.is_empty()
    });
    if legacy.is_empty() {
        return Ok(());
    }
    let repo = resolve_repo()?;
    for record in project_records(data, legacy, Some(&repo)) {
        if inspect(data, &record.id, |current| current == &record) != Some(true) {
            save(data, &record)?;
        }
    }
    Ok(())
}

fn project_accepted<'a>(
    data: &Path,
    record: &mut TaskRecord,
    find_job: impl FnOnce(&str) -> Option<&'a ledger::JobRecord>,
    repo: Option<&Path>,
) {
    if record.status != TaskStatus::Paused || record.pause_req {
        return;
    }
    let Some(latest) = record
        .jobs
        .last()
        .and_then(|id| find_job(id))
        .filter(|row| row.phase == "accepted" && row.kind != "review")
    else {
        return;
    };
    let mut completed = record.clone();
    completed.pending.clear();
    if completion_error(&completed).is_some()
        || !(7..=64).contains(&completed.commit_sha.len())
        || !completed
            .commit_sha
            .bytes()
            .all(|ch| ch.is_ascii_hexdigit())
    {
        return;
    }
    let resolved;
    let repo = match repo {
        Some(repo) => repo,
        None => match std::env::current_dir() {
            Ok(cwd) => {
                resolved = crate::client::device::resolved_update_repo(&cwd);
                &resolved
            }
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("暂停任务终态核验未通过 {}：{error}", record.id),
                );
                return;
            }
        },
    };
    // 只核对交付分支，不要求本机 HEAD 已追上远端。
    match std::process::Command::new("git")
        .args([
            "merge-base",
            "--is-ancestor",
            &completed.commit_sha,
            "refs/remotes/origin/main",
        ])
        .current_dir(repo)
        .output()
    {
        Ok(output) if output.status.success() => {
            completed.status = TaskStatus::Done;
            if !latest.result.is_empty() {
                completed.result = latest.result.clone();
            }
            *record = completed;
        }
        Ok(output) if output.status.code() == Some(1) => {}
        Ok(output) => {
            crate::log_err(
                data,
                &format!(
                    "暂停任务终态核验未通过 {}：git {}",
                    record.id, output.status
                ),
            );
        }
        Err(error) => {
            crate::log_err(
                data,
                &format!("暂停任务终态核验未通过 {}：{error}", record.id),
            );
        }
    }
}

fn kind_str(k: TaskKind) -> &'static str {
    match k {
        TaskKind::Simple => "simple",
        TaskKind::Planned => "planned",
    }
}

/// tasks 页数据：旧链推导为底，叠上 `log/task` 记录的步骤等字段；
/// 再补上 kind 为空、仍在排队或执行的普通派发，让进行中的任务可见。
pub fn view(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: &str,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo(data, rows, Some(person), None, None, |_| true)
}

/// 单张卡的完整投影：列表快照对已结束的卡只带摘要，详情按需取这一份。
/// 软删卡也在内（`view` 会剔掉它们），最近删除里点开还能看全。
pub fn view_one(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: &str,
    id: &str,
) -> Option<rumi_core::protocol::Task> {
    view_in_repo(data, rows, Some(person), None, None, |candidate| {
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
    view_in_repo(data, rows, None, None, None, selected)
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
    fn startup_recovers_only_unheld_legacy_cards_with_accepted_jobs() {
        let data = std::env::temp_dir().join(format!(
            "rumi-legacy-receipt-{}",
            rumi_core::protocol::nid()
        ));
        let repo = data.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let sha = crate::device_state::source_head_sha(&repo).unwrap();
        for (id, pause_req) in [("recover", false), ("held", true)] {
            let job = format!("{id}-job");
            save(
                &data,
                &TaskRecord {
                    id: id.into(),
                    goal: "Recover legacy receipt".into(),
                    scope: "room".into(),
                    source: TaskSource {
                        from: "owner".into(),
                        ..Default::default()
                    },
                    status: TaskStatus::Paused,
                    pause_req,
                    commit_sha: sha.clone(),
                    jobs: vec![job.clone()],
                    ..Default::default()
                },
            )
            .unwrap();
            ledger::persist_meta(
                &data,
                &job,
                "owner",
                "runner",
                "accepted",
                "Legacy job",
                "Accepted receipt",
                1,
                id,
                "task",
                "room",
                "",
            );
        }
        reconcile_with_repo(&data, || Ok(repo)).unwrap();
        let recovered = load(&data, "recover").unwrap();
        assert_eq!(recovered.status, TaskStatus::Done);
        assert_eq!(recovered.result, "Accepted receipt");
        assert_eq!(load(&data, "held").unwrap().status, TaskStatus::Paused);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn dispatch_snapshot_survives_stale_job_rows_and_startup_reconciliation() {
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
        reconcile_with_repo(&data, || panic!("modern tasks must not resolve Git")).unwrap();
        save(
            &data,
            &TaskRecord {
                id: "legacy".into(),
                jobs: vec!["legacy".into()],
                dispatch_id: String::new(),
                status: TaskStatus::Running,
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
        reconcile_with_repo(&data, || Ok(data.clone())).unwrap();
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
        let views = view_in_repo(&data, &rows, None, None, Some(&selected), |_| true);
        let [card] = views.as_slice() else {
            panic!("expected only card-a, built {} views", views.len());
        };
        assert_eq!(card.job_id, "follow-up");
        assert_eq!(
            card.status,
            board.iter().find(|row| row.id == card.id).unwrap().status
        );
        assert_eq!(
            projected(&data, "card-a").unwrap().status,
            TaskStatus::Failed
        );
        let is_running = |snapshot: &TaskRecord| snapshot.status == TaskStatus::Running;
        assert_eq!(
            projected_if(&data, "card-a", || None, is_running)
                .unwrap()
                .status,
            TaskStatus::Failed
        );
        assert!(projected_if(&data, "card-a", || None, |snapshot| !is_running(snapshot)).is_none());

        if std::env::var_os("RUMI_PERF_PROJECTION_BENCH").is_some() {
            let bench = std::env::temp_dir().join(format!(
                "rumi-card-projection-latency-{}",
                rumi_core::protocol::nid()
            ));
            let total = 4_000usize;
            for i in 0..total {
                let id = format!("card-{i:04}");
                save(
                    &bench,
                    &TaskRecord {
                        id: id.clone(),
                        goal: format!("Goal for {id}"),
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
                    &bench,
                    &id,
                    "owner",
                    "runner",
                    "inflight",
                    "Goal",
                    "",
                    i as u64 + 1,
                    "",
                    "task",
                    "room",
                    "",
                );
            }
            let target = "card-1234";
            let follow = "card-1234-follow";
            ledger::persist_meta(
                &bench,
                follow,
                "owner",
                "runner",
                "error",
                "Follow-up",
                "Failed",
                10_000,
                target,
                "task",
                "room",
                "",
            );
            let mut baseline_record = load(&bench, target).unwrap();
            baseline_record.jobs.push(follow.into());
            save(&bench, &baseline_record).unwrap();
            let mut fast_record = baseline_record.clone();
            let rounds = 20u32;

            let local_baseline = std::time::Instant::now();
            for _ in 0..rounds {
                let mut probe = baseline_record.clone();
                project_single_record_baseline(&bench, &mut probe);
                baseline_record = probe;
            }
            let local_baseline_ms = local_baseline.elapsed().as_millis();

            let local_fast = std::time::Instant::now();
            for _ in 0..rounds {
                let mut probe = fast_record.clone();
                project_single_record(&bench, &mut probe, None);
                fast_record = probe;
            }
            let local_fast_ms = local_fast.elapsed().as_millis();

            let chain_baseline = std::time::Instant::now();
            let mut baseline_chain = None;
            for _ in 0..rounds {
                baseline_chain = projected_baseline(&bench, target);
            }
            let chain_baseline_ms = chain_baseline.elapsed().as_millis();

            let chain_fast = std::time::Instant::now();
            let mut fast_chain = None;
            for _ in 0..rounds {
                fast_chain = projected(&bench, target);
            }
            let chain_fast_ms = chain_fast.elapsed().as_millis();

            assert_eq!(fast_record.status, baseline_record.status);
            assert_eq!(
                fast_chain.as_ref().map(|record| &record.status),
                baseline_chain.as_ref().map(|record| &record.status)
            );
            eprintln!(
                "single-card projection latency (rows={total}, rounds={rounds}): local baseline={}ms fast={}ms; chain baseline={}ms fast={}ms",
                local_baseline_ms, local_fast_ms, chain_baseline_ms, chain_fast_ms
            );

            std::fs::remove_dir_all(&bench).unwrap();
        }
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
            projected_baseline(&data, "legacy-card").unwrap().status,
            TaskStatus::Running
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
            projected_baseline(&data, "legacy-paused").unwrap().status,
            TaskStatus::Paused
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

        assert_eq!(
            projected_baseline(&data, "legacy-a").unwrap().status,
            TaskStatus::Running
        );
        assert_eq!(projected(&data, "legacy-a").unwrap().status, TaskStatus::Running);
        std::fs::remove_dir_all(&data).unwrap();
    }

    fn project_single_record_baseline(data: &Path, record: &mut TaskRecord) {
        let rows = ledger::query(
            data,
            &ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let by_id: std::collections::HashMap<_, _> =
            rows.iter().map(|row| (row.id.as_str(), row)).collect();
        project_accepted(data, record, |id| by_id.get(id).copied(), None);
        let projected_records: std::collections::HashMap<_, _> =
            std::collections::HashMap::from([(record.id.as_str(), &*record)]);
        let projected: std::collections::HashMap<_, _> =
            view_in_repo(data, &rows, None, None, Some(&projected_records), |_| true)
                .into_iter()
                .map(|task| (task.id.clone(), task))
                .collect();
        let Some(task) = projected.get(&record.id) else {
            return;
        };
        if task.status == "blocked" && record.awaiting_receipt_review() {
            record.status = TaskStatus::Blocked;
            return;
        }
        let Some(row) = by_id.get(task.job_id.as_str()) else {
            return;
        };
        if matches!(
            row.phase.as_str(),
            "done"
                | "accepted"
                | "error"
                | "failed"
                | "cleared"
                | "paused"
                | "cancelled"
                | "not_executed"
        ) {
            if let Some(status) = TaskStatus::from_phase(&task.status, &task.result) {
                record.status = status;
            }
            if row.phase == "cleared" {
                record.pending.clear();
            }
        }
    }

    fn projected_baseline(data: &Path, id: &str) -> Option<TaskRecord> {
        let mut record = load_current(data, id)?;
        if !record.dispatch_id.is_empty() {
            project_dependency(data, &mut record);
            return Some(record);
        }
        project_single_record_baseline(data, &mut record);
        project_dependency(data, &mut record);
        Some(record)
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
        status: record.status.as_str().into(),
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
        TaskStatus::Blocked | TaskStatus::Paused | TaskStatus::Failed => {
            crate::clip_ends(record.current_delivery_result(), 4000)
        }
        _ => String::new(),
    }
}

fn view_in_repo(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: Option<&str>,
    repo: Option<&Path>,
    projected_records: Option<&std::collections::HashMap<&str, &TaskRecord>>,
    selected: impl Fn(&str) -> bool,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo_recs(data, rows, person, repo, projected_records, selected, None)
}

fn view_in_repo_recs(
    data: &Path,
    rows: &[ledger::JobRecord],
    person: Option<&str>,
    repo: Option<&Path>,
    projected_records: Option<&std::collections::HashMap<&str, &TaskRecord>>,
    selected: impl Fn(&str) -> bool,
    records_override: Option<std::collections::HashMap<String, TaskRecord>>,
) -> Vec<rumi_core::protocol::Task> {
    use rumi_core::protocol::{Scope, Task};
    use std::collections::{HashMap, HashSet};
    let overridden = records_override.is_some();
    let mut recs: HashMap<String, TaskRecord> = records_override.unwrap_or_else(|| {
        all(data).into_iter().map(|r| (r.id.clone(), r)).collect()
    });
    if !overridden && ledger::cache::with(data, |_| ()).is_some() {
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
            phase: rec.status.as_str().into(),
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
        if row.phase == "cleared" {
            if let Some(rec) = recs.values().find(|rec| {
                rec.dispatch_id.is_empty() && (rec.id == row.id || rec.jobs.contains(&row.id))
            }) {
                let mut rec = rec.clone();
                rec.pending.clear();
                row.phase = ledger::control::effective("cleared", &row.result, Some(&rec));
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
            if legacy
                && projected_records.is_none()
                && rec.status == TaskStatus::Paused
                && !rec.pause_req
            {
                project_accepted(
                    data,
                    current.to_mut(),
                    |id| rows.iter().find(|row| row.id == id),
                    repo,
                );
            }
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
            if !legacy {
                task.status = rec.status.as_str().into();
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
            } else {
                task.status = ledger::control::effective(&task.status, &task.result, Some(rec));
            }
            if legacy
                && task.status == "paused"
                && (rec.status == TaskStatus::Paused || task.result.is_empty())
            {
                task.result = crate::clip_ends(&rec.result, 2000);
            }
            // Legacy job rows establish their effective status before the dependency overlay.
            if let Some((status, reason)) =
                queued_dependency_projection(data, &task.status, &rec.depends_on)
            {
                task.status = status.as_str().into();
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
            task.status = ledger::control::effective(&task.status, &task.result, None);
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
