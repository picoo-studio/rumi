//! 执行批次记录的写入、恢复与查询。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Deserialize;

use crate::agent::archive::{self, JobLine};
use rumi_core::protocol::{Hist, Phase};

/// 按 id 或最近若干条查 Job。`id` 有值时只做精确匹配，忽略 `limit`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobQuery {
    pub id: Option<String>,
    pub limit: usize,
}

/// 一条可回溯的派发。`snippet` 是列表用的短摘要，`task` / `result` 是留档里的正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub submission_id: String,
    pub id: String,
    pub from: String,
    pub runner: String,
    pub phase: String,
    pub snippet: String,
    pub task: String,
    pub result: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// 上一棒的 job id。空表示这条自己开头。
    pub parent: String,
    pub kind: String,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    One(JobRecord),
    None,
    Many(Vec<JobRecord>),
}

#[derive(Clone)]
pub(super) struct Ev {
    pub(super) submission_id: String,
    pub(super) ts: u64,
    /// 同一时间：hist 先叠，索引后叠，索引赢。
    pub(super) rank: u8,
    pub(super) id: String,
    pub(super) from: String,
    pub(super) runner: String,
    pub(super) phase: String,
    pub(super) task: String,
    pub(super) result: String,
    pub(super) parent: String,
    pub(super) kind: String,
    pub(super) scope: String,
}

pub(crate) fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Thinking => "thinking",
        Phase::Streaming => "streaming",
        Phase::Replace => "replace",
        Phase::Note => "note",
        Phase::Pulse => "pulse",
        Phase::Done => "done",
        Phase::Error => "error",
        Phase::Accepted => "accepted",
        Phase::Blocked => "blocked",
        Phase::Handoff => "handoff",
        Phase::Continue => "continue",
        Phase::Other => "other",
    }
}

/// Task recovery also recognizes legacy continuation and handoff rows as unfinished.
pub(crate) fn is_unfinished_task_phase(phase: &str) -> bool {
    matches!(
        phase,
        "queued" | "inflight" | "running" | "continue" | "handoff"
    )
}

/// 多记上游、迭代、类型和频道。新增元数据为空时保留旧行格式。
pub fn persist_meta(
    data: &Path,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    ts: u64,
    parent: &str,
    kind: &str,
    scope: &str,
    submission_id: &str,
) {
    if let Err(error) = super::cache::persisted(
        data,
        Ev {
            submission_id: submission_id.into(),
            ts,
            rank: 1,
            id: id.into(),
            from: from.into(),
            runner: runner.into(),
            phase: phase.into(),
            task: task.into(),
            result: result.into(),
            parent: parent.into(),
            kind: kind.into(),
            scope: scope.into(),
        },
        |event| {
            archive::append_job_submission(
                data,
                event.ts,
                &event.id,
                &event.from,
                &event.runner,
                &event.phase,
                &event.task,
                &event.result,
                &event.parent,
                &event.kind,
                &event.scope,
                &event.submission_id,
            )
        },
    ) {
        crate::log_err(data, &format!("写入任务归档失败：{error}"));
    }
}

/// 执行中的轻量进度行：只记 ts/id/phase，不重复任务原文与大段元数据。
/// 任务原文与身份仍由 queued/终态行保留，折叠时沿用；这里只为更新时间戳与存活判定。
pub fn persist_progress(data: &Path, id: &str, ts: u64) {
    if let Err(error) = super::cache::persisted(
        data,
        Ev {
            submission_id: String::new(),
            ts,
            rank: 1,
            id: id.into(),
            from: String::new(),
            runner: String::new(),
            phase: "inflight".into(),
            task: String::new(),
            result: String::new(),
            parent: String::new(),
            kind: String::new(),
            scope: String::new(),
        },
        |event| {
            archive::append_job_submission(
                data, event.ts, &event.id, "", "", &event.phase, "", "", "", "", "", "",
            )
        },
    ) {
        crate::log_err(data, &format!("写入任务进度归档失败：{error}"));
    }
}

/// 最近的在前。目录不存在就返回空，不创建。
pub fn query(data: &Path, q: &JobQuery) -> Vec<JobRecord> {
    if let Some(id) = q.id.as_deref() {
        if let Some(row) = super::cache::with(data, |state| state.row_or_snapshot(id)) {
            return row.into_iter().collect();
        }
        return query_ids(data, &HashSet::from([id]));
    }
    let mut rows = load_all(data);
    if rows.len() > q.limit {
        rows.truncate(q.limit);
    }
    rows
}

/// 只读指定 id 相关的行。命中缓存时与 `query` 一样复用 `row_or_snapshot`；
/// 冷读时不扫全部快照，只按 id 过滤归档并为缺行的 id 补快照根。
pub(crate) fn query_ids(data: &Path, ids: &HashSet<&str>) -> Vec<JobRecord> {
    if ids.is_empty() {
        return Vec::new();
    }
    if let Some(mut rows) = super::cache::read_rows(data, |rows| {
        ids.iter()
            .filter_map(|id| rows.get(*id).cloned())
            .collect::<Vec<_>>()
    }) {
        let known: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
        for id in ids {
            if known.contains(*id) {
                continue;
            }
            if let Some(record) = super::task::load_current(data, id).filter(|rec| !rec.deleted) {
                rows.push(snapshot_root(record, |job| known.contains(job)));
            }
        }
        rows.retain(|row| ids.contains(row.id.as_str()));
        rows.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
        return rows;
    }
    let mut all_ids: HashSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    let mut snapshots = Vec::new();
    for id in ids {
        if let Some(record) = super::task::load_current(data, id) {
            all_ids.extend(record.jobs.iter().cloned());
            snapshots.push(record);
        }
    }
    let wanted: HashSet<&str> = all_ids.iter().map(String::as_str).collect();
    let mut rows: Vec<JobRecord> = archive_events_for(data, Some(&wanted))
        .into_iter()
        .map(|(id, events)| fold_archive_row(&id, events))
        .collect();
    let known: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    let present: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
    for record in snapshots {
        if !present.contains(&record.id) && ids.contains(record.id.as_str()) {
            rows.push(snapshot_root(record, |job| known.contains(job)));
        }
    }
    rows.retain(|row| ids.contains(row.id.as_str()));
    rows.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    rows
}

pub(crate) fn job_results(data: &Path, ids: &HashSet<&str>) -> HashMap<String, String> {
    if ids.is_empty() {
        return HashMap::new();
    }
    if let Some(results) = super::cache::with(data, |state| {
        ids.iter()
            .filter_map(|&id| {
                state
                    .job_result(id)
                    .map(|result| (id.into(), result.into()))
            })
            .collect()
    }) {
        return results;
    }
    let mut results: HashMap<_, _> = super::cache::read_rows(data, |rows| {
        ids.iter()
            .filter_map(|&id| rows.get(id).map(|row| (id.to_owned(), row.result.clone())))
            .collect()
    })
    .unwrap_or_else(|| {
        archive_events_for(data, Some(ids))
            .into_iter()
            .map(|(id, events)| {
                let result = fold_archive_row(&id, events).result;
                (id, result)
            })
            .collect()
    });
    for &id in ids {
        if !results.contains_key(id) {
            if let Some(result) = super::task::inspect(data, id, |record| {
                (!record.deleted && record.id == id).then(|| record.result.clone())
            })
            .flatten()
            {
                results.insert(id.to_owned(), result);
            }
        }
    }
    results
}

pub(crate) fn root<'a>(rows: &'a [JobRecord], id: &str) -> Option<&'a JobRecord> {
    find_root(id, |id| rows.iter().find(|row| row.id == id), None)
}

pub(crate) fn job_root_sender(data: &Path, id: &str) -> Option<String> {
    if let Some(Some(sender)) = super::cache::read_rows(data, |rows| {
        find_root(id, |id| rows.get(id), None).map(|row| row.from.clone())
    }) {
        return Some(sender);
    }
    // A chain with a missing archive row can still have a snapshot-only root.
    root(&load_all(data), id).map(|row| row.from.clone())
}

fn find_root<'a>(
    id: &str,
    lookup: impl Fn(&str) -> Option<&'a JobRecord>,
    memo: Option<&mut HashMap<&'a str, Option<&'a JobRecord>>>,
) -> Option<&'a JobRecord> {
    let mut row = lookup(id)?;
    let mut seen = HashSet::new();
    let root = loop {
        if row.parent.is_empty() {
            break Some(row);
        }
        if let Some(&root) = memo.as_ref().and_then(|memo| memo.get(row.id.as_str())) {
            break root;
        }
        if !seen.insert(row.id.as_str()) {
            break None;
        }
        let Some(parent) = lookup(&row.parent).filter(|parent| parent.scope == row.scope) else {
            break None;
        };
        row = parent;
    };
    if let Some(memo) = memo {
        memo.extend(seen.into_iter().map(|id| (id, root)));
    }
    root
}

pub(crate) fn task_list(
    rows: &[JobRecord],
    person: Option<&str>,
    includes: impl Fn(&str) -> bool,
) -> Vec<rumi_core::protocol::Task> {
    use rumi_core::protocol::{Scope, Task};
    let mut index = HashMap::with_capacity(rows.len());
    for row in rows {
        index.entry(row.id.as_str()).or_insert(row);
    }
    let lookup = |id: &str| index.get(id).copied();
    let mut roots = HashMap::new();
    let mut jobs: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut tasks: HashMap<&str, Task> = HashMap::new();
    for row in rows {
        let Some(origin) = find_root(&row.id, lookup, Some(&mut roots)) else {
            continue;
        };
        if !includes(&origin.id) {
            continue;
        }
        jobs.entry(&origin.id).or_default().push(&row.id);
        if !matches!(row.kind.as_str(), "task" | "managed_task") {
            continue;
        }
        let (scope, peer) = match origin.scope.as_str() {
            "room" => (Scope::Room, None),
            "dm" if person.is_none_or(|person| origin.from == person) => {
                (Scope::Dm, Some(origin.runner.clone()))
            }
            "dm" if person == Some(origin.runner.as_str()) => {
                (Scope::Dm, Some(origin.from.clone()))
            }
            _ => continue,
        };
        if tasks.get(origin.id.as_str()).is_some_and(|task| {
            if task.updated_ms != row.updated_ms {
                return task.updated_ms > row.updated_ms;
            }
            let ancestors = |id: &str, ancestor: &str| {
                std::iter::successors(lookup(id), |row| lookup(&row.parent))
                    .take(rows.len())
                    .skip(1)
                    .any(|parent| parent.id == ancestor)
            };
            if ancestors(&row.id, &task.job_id) {
                false
            } else if ancestors(&task.job_id, &row.id) {
                true
            } else {
                task.job_id >= row.id
            }
        }) {
            continue;
        }
        tasks.insert(
            &origin.id,
            Task {
                id: origin.id.clone(),
                job_id: row.id.clone(),
                jobs: Vec::new(),
                scope,
                peer,
                from: origin.from.clone(),
                runner: row.runner.clone(),
                execution_device: String::new(),
                context_bytes: None,
                title: crate::clip_head(&origin.task, 600),
                status: row.phase.clone(),
                await_owner: false,
                result: crate::clip_ends(&row.result, 2000),
                created_ms: origin.created_ms,
                updated_ms: row.updated_ms,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: String::new(),
                source: String::new(),
                cursor: 0,
                steps: Vec::new(),
                goal: String::new(),
                scope_note: String::new(),
                no_go: Vec::new(),
                delivery_result: String::new(),
                conclusion: String::new(),
                external_links: Vec::new(),
                cron: String::new(),
            },
        );
    }
    let mut tasks: Vec<_> = tasks.into_values().collect();
    for task in &mut tasks {
        task.jobs = jobs
            .remove(task.id.as_str())
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect();
    }
    tasks.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    tasks
}

/// Only unfinished leaves with a known room scope may wake a room agent.
pub(crate) fn pending_tasks(data: &Path, asker: Option<&str>) -> Vec<JobRecord> {
    let rows = load_all(data);
    let parents: HashSet<_> = rows.iter().map(|row| row.parent.as_str()).collect();
    let by_id: HashMap<_, _> = rows.iter().map(|row| (row.id.as_str(), row)).collect();
    rows.iter()
        .filter_map(|row| {
            if row.scope != "room"
                || !matches!(row.kind.as_str(), "task" | "review" | "managed_task")
                || !matches!(row.phase.as_str(), "blocked" | "error" | "done")
                || matches!(row.result.as_str(), "已停止" | "断线取消")
                || row.task.is_empty()
                || parents.contains(row.id.as_str())
            {
                return None;
            }
            let mut root = row;
            let mut left = rows.len();
            while let Some(parent) = by_id.get(root.parent.as_str()) {
                if left == 0 || parent.scope != "room" {
                    return None;
                }
                left -= 1;
                root = parent;
            }
            if asker.is_some_and(|asker| root.from != asker) {
                return None;
            }
            let mut pending = row.clone();
            pending.from = root.from.clone();
            if root.id != row.id {
                pending.task = format!(
                    "原任务及验收标准（{}）：\n{}\n\n未完成步骤（{}）：\n{}",
                    root.id,
                    root.task,
                    row.id,
                    crate::clip_head(&row.task, 1_200),
                );
            }
            Some(pending)
        })
        .collect()
}

/// 精确 id，否则唯一前缀。空串没有命中。
pub(crate) fn find(data: &Path, needle: &str) -> Found {
    if needle.is_empty() {
        return Found::None;
    }
    let rows = load_all(data);
    if let Some(hit) = rows.iter().find(|row| row.id == needle) {
        return Found::One(hit.clone());
    }
    let pref: Vec<_> = rows
        .into_iter()
        .filter(|row| row.id.starts_with(needle))
        .collect();
    match pref.len() {
        0 => Found::None,
        1 => Found::One(pref.into_iter().next().unwrap()),
        _ => Found::Many(pref),
    }
}

pub(crate) fn format_ts(ts: u64) -> String {
    format_at(ts, true)
}

fn load_all(data: &Path) -> Vec<JobRecord> {
    let mut rows = super::cache::read_rows(data, |rows| rows.values().cloned().collect())
        .unwrap_or_else(|| {
            archive_events(data)
                .into_iter()
                .map(|(id, events)| fold_archive_row(&id, events))
                .collect()
        });
    append_snapshot_roots(data, &mut rows);
    rows.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    rows
}

fn fold_archive_row(id: &str, mut events: Vec<Ev>) -> JobRecord {
    events.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.rank.cmp(&b.rank)));
    fold(id, &events)
}

pub(super) fn archive_events(data: &Path) -> HashMap<String, Vec<Ev>> {
    archive_events_for(data, None)
}

fn archive_events_for(data: &Path, ids: Option<&HashSet<&str>>) -> HashMap<String, Vec<Ev>> {
    let mut by_id: HashMap<String, Vec<Ev>> = HashMap::new();
    for line in archive::read_job_lines(data, ids) {
        push_ev(&mut by_id, line_ev(line));
    }
    for ev in hist_events_for(data, ids) {
        push_ev(&mut by_id, ev);
    }
    by_id
}

fn append_snapshot_roots(data: &Path, rows: &mut Vec<JobRecord>) {
    let known: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
    for record in super::task::snapshots(data) {
        if known.contains(&record.id) {
            continue;
        }
        rows.push(snapshot_root(record, |id| known.contains(id)));
    }
}

pub(super) fn snapshot_root(
    record: super::task::TaskRecord,
    has_job: impl Fn(&str) -> bool,
) -> JobRecord {
    // A snapshot-only root anchors its jobs, but is not a newer execution event.
    let updated_ms = if record.jobs.iter().any(|id| has_job(id)) {
        record.created_ms
    } else {
        record.updated_ms
    };
    JobRecord {
        submission_id: record.source.submission_id,
        id: record.id,
        from: record.source.from,
        runner: record.runner,
        phase: record.status.as_str().into(),
        snippet: snippet_of(&record.goal, &record.result),
        task: record.goal,
        result: record.result,
        created_ms: record.created_ms,
        updated_ms,
        parent: String::new(),
        kind: "managed_task".into(),
        scope: record.scope,
    }
}

pub(super) fn push_ev(by_id: &mut HashMap<String, Vec<Ev>>, ev: Ev) {
    if ev.id.is_empty() {
        return;
    }
    by_id.entry(ev.id.clone()).or_default().push(ev);
}

pub(super) fn line_ev(line: JobLine) -> Ev {
    Ev {
        submission_id: line.submission_id,
        ts: line.ts,
        rank: 1,
        id: line.id,
        from: line.from,
        runner: line.runner,
        phase: line.phase,
        task: line.task,
        result: line.result,
        parent: line.parent,
        kind: line.kind,
        scope: line.scope,
    }
}

pub(super) fn fold(id: &str, evs: &[Ev]) -> JobRecord {
    let mut submission_id = "";
    let mut from = "";
    let mut runner = "";
    let mut phase = "";
    let mut task = "";
    let mut result = "";
    let mut answer = "";
    let mut parent = "";
    let mut kind = "";
    let mut scope = "";
    let created_ms = evs[0].ts;
    let mut updated_ms = evs[0].ts;
    for ev in effective_events(evs) {
        if !ev.submission_id.is_empty() {
            submission_id = &ev.submission_id;
        }
        if ev.ts >= updated_ms {
            updated_ms = ev.ts;
        }
        if !ev.from.is_empty() {
            from = &ev.from;
        }
        if !ev.runner.is_empty() {
            runner = &ev.runner;
        }
        if !ev.phase.is_empty() {
            phase = &ev.phase;
        }
        if !ev.task.is_empty() {
            task = &ev.task;
        }
        if !ev.result.is_empty() {
            result = &ev.result;
            if ev.phase != "blocked" {
                answer = result;
            }
        }
        if !ev.parent.is_empty() {
            parent = &ev.parent;
        }
        if !ev.kind.is_empty() {
            kind = &ev.kind;
        }
        if !ev.scope.is_empty() {
            scope = &ev.scope;
        }
    }
    if kind.is_empty() && matches!(phase, "blocked" | "continue" | "handoff") {
        kind = "task";
    }
    let result_text = if phase == "blocked" && !answer.is_empty() && answer != result {
        if answer.contains(result) {
            answer.to_owned()
        } else {
            format!("卡点：{result}\n\n{answer}")
        }
    } else {
        result.to_owned()
    };
    let snippet = snippet_of(task, &result_text);
    JobRecord {
        submission_id: submission_id.into(),
        id: id.to_string(),
        from: from.into(),
        runner: runner.into(),
        phase: phase.into(),
        snippet,
        task: task.into(),
        result: result_text,
        created_ms,
        updated_ms,
        parent: parent.into(),
        kind: kind.into(),
        scope: scope.into(),
    }
}

fn effective_events(evs: &[Ev]) -> impl Iterator<Item = &Ev> {
    let checkpoint = evs.iter().rev().find(|ev| ev.rank != 0).filter(|ev| {
        matches!(
            ev.phase.as_str(),
            "done" | "error" | "failed" | "cancelled" | "not_executed" | "cleared"
        ) && !ev.from.is_empty()
            && !ev.runner.is_empty()
            && !ev.task.is_empty()
            && !ev.result.is_empty()
            && matches!(ev.scope.as_str(), "room" | "dm")
    });
    evs.iter()
        .filter(move |ev| ev.rank != 0 || checkpoint.is_none_or(|row| ev.ts > row.ts))
}

fn snippet_of(task: &str, result: &str) -> String {
    let src = if task.trim().is_empty() { result } else { task };
    let mut out = String::new();
    let mut truncated = false;
    for (index, ch) in src.chars().filter(|ch| !ch.is_control()).enumerate() {
        if index >= 80 {
            truncated = true;
            break;
        }
        out.push(if ch.is_whitespace() { ' ' } else { ch });
    }
    if truncated {
        out.push('…');
    }
    out
}

#[derive(Deserialize)]
struct HistDisk {
    #[serde(default)]
    room: Vec<Hist>,
    #[serde(default)]
    dms: Vec<HistDm>,
}

#[derive(Deserialize)]
struct HistDm {
    #[serde(default)]
    log: Vec<Hist>,
}

pub(super) fn hist_events(dir: &Path) -> Vec<Ev> {
    hist_events_for(dir, None)
}

fn hist_events_for(dir: &Path, ids: Option<&HashSet<&str>>) -> Vec<Ev> {
    let Ok(bytes) = std::fs::read(dir.join("hist.json")) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    if text.trim().is_empty() {
        return Vec::new();
    }
    let Ok(disk) = serde_json::from_str::<HistDisk>(&text) else {
        return Vec::new();
    };
    history_events(
        disk.room
            .iter()
            .chain(disk.dms.iter().flat_map(|dm| &dm.log))
            .filter(|item| {
                ids.is_none_or(
                    |ids| matches!(item, Hist::Prog { job_id, .. } if ids.contains(job_id.as_str())),
                )
            }),
    )
}

pub(super) fn history_events<'a>(items: impl IntoIterator<Item = &'a Hist>) -> Vec<Ev> {
    let mut out = Vec::new();
    for item in items {
        push_hist(&mut out, item);
    }
    out
}

fn push_hist(out: &mut Vec<Ev>, item: &Hist) {
    let Hist::Prog {
        job_id,
        asker,
        runner,
        phase,
        text,
        ts,
        scope,
        card_status,
        ..
    } = item
    else {
        return;
    };
    if matches!(phase, Phase::Note | Phase::Pulse | Phase::Other) {
        return;
    }
    if job_id.is_empty() {
        return;
    }
    out.push(Ev {
        submission_id: String::new(),
        ts: *ts,
        rank: 0,
        id: job_id.clone(),
        from: asker.clone(),
        runner: runner.clone(),
        phase: card_status.as_deref().unwrap_or(phase_name(*phase)).into(),
        task: String::new(),
        result: if *phase == Phase::Accepted {
            String::new()
        } else {
            text.clone()
        },
        parent: String::new(),
        kind: String::new(),
        scope: match scope {
            rumi_core::protocol::Scope::Room => "room",
            rumi_core::protocol::Scope::Dm => "dm",
        }
        .into(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(ts: u64, rank: u8, phase: &str, result: &str) -> Ev {
        Ev {
            submission_id: String::new(),
            ts,
            rank,
            id: "job".into(),
            from: "owner".into(),
            runner: "rumi".into(),
            phase: phase.into(),
            task: if rank == 0 {
                String::new()
            } else {
                "request".into()
            },
            result: result.into(),
            parent: String::new(),
            kind: String::new(),
            scope: "room".into(),
        }
    }

    #[test]
    fn job_archive_and_live_cache_keep_the_full_text() {
        let data =
            std::env::temp_dir().join(format!("rumi-full-job-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&data).unwrap();
        crate::ledger::enable_cache(&data);
        let body = format!("\0{}\r\n\tail", "界".repeat(4_001));
        persist_meta(
            &data,
            "job",
            "owner",
            "runner",
            "done",
            "原\t文\r\n",
            &body,
            1,
            "",
            "task",
            "room",
            "",
        );
        let disk = archive::read_job_lines(&data, None).pop().unwrap();
        let live = query(
            &data,
            &JobQuery {
                id: Some("job".into()),
                limit: 1,
            },
        )
        .pop()
        .unwrap();
        assert_eq!(disk.task, "原\t文\r\n");
        assert_eq!(disk.result, body);
        assert_eq!((live.task, live.result), (disk.task, disk.result));
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn persist_progress_writes_lean_rows_without_losing_folded_fields() {
        let data = std::env::temp_dir().join(format!(
            "rumi-progress-row-{}",
            rumi_core::protocol::nid()
        ));
        std::fs::create_dir_all(&data).unwrap();
        crate::ledger::enable_cache(&data);
        persist_meta(
            &data,
            "job",
            "owner",
            "runner",
            "queued",
            "任务原文",
            "",
            10,
            "",
            "task",
            "room",
            "sub-1",
        );
        persist_progress(&data, "job", 20);
        persist_progress(&data, "job", 30);
        let lines = archive::read_job_lines(&data, None);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].phase, "inflight");
        assert!(lines[2].task.is_empty());
        assert!(lines[2].from.is_empty());
        let row = query(
            &data,
            &JobQuery {
                id: Some("job".into()),
                limit: 1,
            },
        )
        .pop()
        .unwrap();
        assert_eq!(row.phase, "inflight");
        assert_eq!(row.task, "任务原文");
        assert_eq!(row.from, "owner");
        assert_eq!(row.runner, "runner");
        assert_eq!(row.scope, "room");
        assert_eq!(row.kind, "task");
        assert_eq!(row.submission_id, "sub-1");
        assert_eq!(row.updated_ms, 30);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn job_root_sender_preserves_cached_and_snapshot_lineage() {
        let data =
            std::env::temp_dir().join(format!("rumi-job-sender-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&data).unwrap();
        crate::ledger::enable_cache(&data);
        super::super::task::save(
            &data,
            &super::super::task::TaskRecord {
                id: "card".into(),
                scope: "room".into(),
                source: super::super::task::TaskSource {
                    from: "card-owner".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        for (id, from, parent, scope) in [
            ("root", "original", "", "room"),
            ("first", "delegate", "root", "room"),
            ("second", "delegate", "card", "room"),
            ("wrong-scope", "delegate", "root", "dm"),
        ] {
            persist_meta(
                &data, id, from, "rumi", "queued", "", "", 1, parent, "task", scope, "",
            );
        }
        let cached = job_root_sender(&data, "first");
        let snapshot = job_root_sender(&data, "second");
        let wrong_scope = job_root_sender(&data, "wrong-scope");
        std::fs::remove_dir_all(&data).unwrap();
        assert_eq!(cached.as_deref(), Some("original"));
        assert_eq!(snapshot.as_deref(), Some("card-owner"));
        assert_eq!(wrong_scope, None);
    }

    #[test]
    fn cold_task_replay_folds_only_selected_archive_and_legacy_events() {
        let data =
            std::env::temp_dir().join(format!("rumi-cold-jobs-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(data.join("log")).unwrap();
        let legacy_id = "legacy\\job";
        std::fs::write(
            data.join("log/jobs"),
            concat!(
                "1\tlegacy\\\\job\towner\trunner\tdone\t检查交付\t旧回执\t\ttask\troom\n",
                "1\tunrelated\towner\trunner\tdone\t检查交付\t另一张卡\t\ttask\troom\n",
            ),
        )
        .unwrap();
        let history = |job_id, text| {
            serde_json::json!({
                "t":"prog", "job_id":job_id, "scope":"room", "asker":"owner",
                "runner":"runner", "phase":"done", "text":text, "ts":2,
            })
        };
        let mirrored = serde_json::json!({"room":[
            history(legacy_id, "较新的回执"),
            history("history-only", "只有旧聊天归档"),
            history("unrelated", "另一张卡的回执"),
        ]});
        std::fs::write(data.join("hist.json"), mirrored.to_string()).unwrap();

        let ids = HashSet::from([legacy_id, "history-only"]);
        let selected = archive_events_for(&data, Some(&ids));
        let results = job_results(&data, &ids);
        std::fs::remove_dir_all(&data).unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[legacy_id].len(), 2);
        assert_eq!(results[legacy_id], "较新的回执");
        assert_eq!(results["history-only"], "只有旧聊天归档");
    }

    #[test]
    fn task_list_keeps_valid_lineage_and_skips_invalid_branches() {
        let row = |id: &str, parent: &str, scope: &str, ts| {
            let ev = Ev {
                id: id.into(),
                parent: parent.into(),
                scope: scope.into(),
                kind: "task".into(),
                ..event(ts, 1, "done", "receipt")
            };
            fold(id, &[ev])
        };
        let rows = [
            row("leaf", "middle", "room", 3),
            row("cross-scope", "middle", "dm", 4),
            row("missing", "absent", "room", 5),
            row("missing-child", "missing", "room", 6),
            row("cycle-a", "cycle-b", "room", 7),
            row("cycle-b", "cycle-a", "room", 8),
            row("cycle-child", "cycle-a", "room", 9),
            row("middle", "root", "room", 2),
            row("root", "", "room", 1),
        ];
        let tasks = task_list(&rows, None, |_| true);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "root");
        assert_eq!(tasks[0].job_id, "leaf");
        assert_eq!(tasks[0].jobs, ["leaf", "middle", "root"]);
    }

    #[test]
    fn authoritative_job_row_keeps_legacy_fallback_for_partial_or_newer_history() {
        let hist = event(1, 0, "done", "history response");
        let partial = event(2, 1, "done", "");
        assert_eq!(fold("job", &[hist.clone()]).result, "history response");
        assert_eq!(
            fold("job", &[hist.clone(), partial]).result,
            "history response"
        );

        let indexed = event(2, 1, "done", "indexed receipt");
        let rows = [hist, indexed.clone()];
        assert_eq!(effective_events(&rows).count(), 1);
        let archived = fold("job", &rows);
        assert_eq!(archived.result, "indexed receipt");
        assert_eq!(archived.created_ms, 1);
        assert_eq!(
            fold(
                "job",
                &[indexed, event(3, 0, "error", "recovered terminal")]
            )
            .result,
            "recovered terminal"
        );
    }

    #[test]
    fn blocked_result_keeps_the_full_latest_answer_and_blocker() {
        let older = event(1, 1, "done", "older");
        let answer = "界".repeat(4_001);
        let latest = event(2, 1, "done", &answer);
        let blocker = event(3, 1, "blocked", "waiting");
        let row = fold("job", &[older, latest.clone(), blocker]);
        assert_eq!(row.result, format!("卡点：waiting\n\n{answer}"));

        let same_prefix = event(3, 1, "blocked", &format!("{answer}different suffix"));
        let row = fold("job", &[latest, same_prefix]);
        assert_eq!(
            row.result,
            format!("卡点：{answer}different suffix\n\n{answer}")
        );
    }
}

fn local_time(secs: i64) -> Option<Tm> {
    let mut tm = Tm::zero();
    // localtime_r writes `tm` and does not keep the pointer.
    let ptr = unsafe { localtime_r(&secs, &mut tm) };
    (!ptr.is_null()).then_some(tm)
}

fn format_at(ts: u64, full: bool) -> String {
    let Some(tm) = local_time((ts / 1000) as i64) else {
        return ts.to_string();
    };
    if full {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        format!(
            "{:02}-{:02} {:02}:{:02}",
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    }
}

#[repr(C)]
struct Tm {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
    tm_gmtoff: i64,
    tm_zone: *const i8,
}

impl Tm {
    fn zero() -> Self {
        Self {
            tm_sec: 0,
            tm_min: 0,
            tm_hour: 0,
            tm_mday: 0,
            tm_mon: 0,
            tm_year: 0,
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
            tm_gmtoff: 0,
            tm_zone: std::ptr::null(),
        }
    }
}

extern "C" {
    fn localtime_r(clock: *const i64, result: *mut Tm) -> *mut Tm;
}
