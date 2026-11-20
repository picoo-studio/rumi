//! 派发留档。
//!
//! `hist.json` 只留最近一段房间和私信。终态 Prog 没有任务原文，还在排队的 Job 也不在里面。
//! hub 另追加 `log/jobs`，一行一条快照。不改 `log/chat`，不重写 `hist.json`。
//! 查询把两边合并：同一 id 按时间叠在一起，同一时间以 `log/jobs` 为准。
//! 没有索引的旧 hist 仍能列出。

pub mod archive_clean;
mod cache;
pub mod context;
pub mod control;
pub mod cron;
pub mod cron_expr;
pub mod filing;
mod persist;
mod plan;
pub mod step_summary;
pub mod task;

#[cfg(test)]
pub(crate) use cache::disk_reads;
pub(crate) use cache::enable as enable_cache;
#[cfg(test)]
pub use persist::persist;
pub use persist::persist_meta;
pub(crate) use plan::{load_plan, save_plan};

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Deserialize;

use crate::agent::archive::{self, JobLine};
use crate::protocol::{Hist, Phase};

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
    /// 这条链上的第几轮。0 是旧记录，没有这一栏。
    pub iter: u32,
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
struct Ev {
    submission_id: String,
    ts: u64,
    /// 同一时间：hist 先叠，索引后叠，索引赢。
    rank: u8,
    id: String,
    from: String,
    runner: String,
    phase: String,
    task: String,
    result: String,
    parent: String,
    iter: u32,
    kind: String,
    scope: String,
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

pub(crate) fn is_live_phase(phase: &str) -> bool {
    matches!(phase, "queued" | "inflight" | "running" | "scheduled")
}

/// 最近的在前。目录不存在就返回空，不创建。
pub fn query(data: &Path, q: &JobQuery) -> Vec<JobRecord> {
    let mut rows = load_all(data);
    // A merged plan is committed in one task snapshot, before any execution exists.
    for record in task::snapshots(data) {
        if record.merged_from.is_empty() || rows.iter().any(|row| row.id == record.id) {
            continue;
        }
        rows.push(JobRecord {
            submission_id: record.source.submission_id,
            id: record.id,
            from: record.source.from,
            runner: record.runner,
            phase: "planned".into(),
            snippet: record.title,
            task: record.goal,
            result: String::new(),
            created_ms: record.created_ms,
            updated_ms: record.created_ms,
            parent: String::new(),
            iter: 0,
            kind: "managed_task".into(),
            scope: record.scope,
        });
    }
    rows.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    if let Some(id) = q.id.as_deref() {
        rows.retain(|row| row.id == id);
        return rows;
    }
    if rows.len() > q.limit {
        rows.truncate(q.limit);
    }
    rows
}

pub(crate) fn root<'a>(rows: &'a [JobRecord], id: &str) -> Option<&'a JobRecord> {
    let mut row = rows.iter().find(|row| row.id == id)?;
    let mut seen = HashSet::new();
    while !row.parent.is_empty() {
        if !seen.insert(row.id.as_str()) {
            return None;
        }
        let parent = rows.iter().find(|parent| parent.id == row.parent)?;
        if parent.scope != row.scope {
            return None;
        }
        row = parent;
    }
    Some(row)
}

pub(crate) fn task_list(rows: &[JobRecord], person: &str) -> Vec<crate::protocol::Task> {
    use crate::protocol::{Scope, Task};
    let mut tasks: HashMap<&str, Task> = HashMap::new();
    for row in rows {
        if !matches!(row.kind.as_str(), "task" | "review" | "managed_task") {
            continue;
        }
        let Some(origin) = root(rows, &row.id) else {
            continue;
        };
        let (scope, peer) = match origin.scope.as_str() {
            "room" => (Scope::Room, None),
            "dm" if origin.from == person => (Scope::Dm, Some(origin.runner.clone())),
            "dm" if origin.runner == person => (Scope::Dm, Some(origin.from.clone())),
            _ => continue,
        };
        if tasks.get(origin.id.as_str()).is_some_and(|task| {
            if task.updated_ms != row.updated_ms {
                return task.updated_ms > row.updated_ms;
            }
            let ancestors = |id: &str, ancestor: &str| {
                std::iter::successors(rows.iter().find(|row| row.id == id), |row| {
                    rows.iter().find(|parent| parent.id == row.parent)
                })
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
                title: crate::agent::prompt::clip_head(&origin.task, 600),
                status: row.phase.clone(),
                result: crate::agent::prompt::clip_ends(&row.result, 2000),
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
                acceptance: Vec::new(),
                acceptance_result: Vec::new(),
                external_links: Vec::new(),
                cron: String::new(),
                confirmation: None,
                iteration: Some(crate::protocol::TaskIteration {
                    current: row.iter.max(1),
                    ..Default::default()
                }),
            },
        );
    }
    let mut tasks: Vec<_> = tasks
        .into_values()
        .filter(|task| task.status != "cleared")
        .collect();
    for row in rows {
        if let Some(origin) = root(rows, &row.id) {
            if let Some(task) = tasks.iter_mut().find(|task| task.id == origin.id) {
                task.jobs.push(row.id.clone());
            }
        }
    }
    tasks.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    tasks
}

pub(crate) fn room_tasks(
    rows: &[JobRecord],
    asker: &str,
    related: Option<&str>,
) -> Vec<serde_json::Value> {
    let related_root = related.and_then(|id| root(rows, id));
    let related_source = related_root.and_then(|_| {
        std::iter::successors(
            rows.iter().find(|row| Some(row.id.as_str()) == related),
            |row| rows.iter().find(|parent| parent.id == row.parent),
        )
        .take(rows.len())
        .take_while(|row| {
            row.phase != "cleared"
                && row.phase != "paused"
                && !matches!(row.result.as_str(), "已停止" | "断线取消")
        })
        .find(|row| {
            !row.result.is_empty() && matches!(row.phase.as_str(), "blocked" | "error" | "done")
        })
        .map(|row| row.id.as_str())
    });
    let parents: HashSet<_> = rows.iter().map(|row| row.parent.as_str()).collect();
    rows.iter()
        .filter_map(|row| {
            if row.scope != "room"
                || !matches!(row.kind.as_str(), "task" | "review" | "managed_task")
                || !matches!(
                    row.phase.as_str(),
                    "queued" | "inflight" | "blocked" | "error" | "done"
                )
                || matches!(row.result.as_str(), "已停止" | "断线取消")
                || (parents.contains(row.id.as_str()) && related_source != Some(row.id.as_str()))
            {
                return None;
            }
            let origin = root(rows, &row.id)?;
            if origin.from != asker {
                return None;
            }
            let detail = related_root.is_some_and(|related| related.id == origin.id);
            Some(serde_json::json!({
                "id": row.id, "root": origin.id, "from": origin.from,
                "runner": row.runner, "status": row.phase, "detail": detail,
                "goal": if detail { origin.task.clone() } else { crate::agent::prompt::clip_ends(&origin.task, 160) },
                "task": if detail { row.task.clone() } else { crate::agent::prompt::clip_ends(&row.task, 160) },
                "result": if detail { row.result.clone() } else { crate::agent::prompt::clip_ends(&row.result, 240) },
            }))
        })
        .collect()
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
                    crate::agent::prompt::clip_head(&row.task, 1_200),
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

pub(crate) fn format_short(ts: u64) -> String {
    format_at(ts, false)
}

fn load_all(data: &Path) -> Vec<JobRecord> {
    let mut rows = cache::rows(data).unwrap_or_else(|| {
        archive_events(data)
            .into_iter()
            .map(|(id, mut evs)| {
                evs.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.rank.cmp(&b.rank)));
                fold(&id, &evs)
            })
            .collect()
    });
    append_snapshot_roots(data, &mut rows);
    rows.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    rows
}

fn archive_events(data: &Path) -> HashMap<String, Vec<Ev>> {
    #[cfg(test)]
    cache::disk_read(data);
    let mut by_id: HashMap<String, Vec<Ev>> = HashMap::new();
    for line in archive::read_job_lines(data) {
        push_ev(&mut by_id, line_ev(line));
    }
    for ev in hist_events(data) {
        push_ev(&mut by_id, ev);
    }
    by_id
}

fn append_snapshot_roots(data: &Path, rows: &mut Vec<JobRecord>) {
    let known: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
    for record in task::snapshots(data) {
        if known.contains(&record.id) {
            continue;
        }
        // A snapshot-only root anchors its jobs, but is not a newer execution event.
        let updated_ms = if record.jobs.iter().any(|id| known.contains(id)) {
            record.created_ms
        } else {
            record.updated_ms
        };
        rows.push(JobRecord {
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
            iter: 0,
            kind: "managed_task".into(),
            scope: record.scope,
        });
    }
}

fn push_ev(by_id: &mut HashMap<String, Vec<Ev>>, ev: Ev) {
    if ev.id.is_empty() {
        return;
    }
    by_id.entry(ev.id.clone()).or_default().push(ev);
}

fn line_ev(line: JobLine) -> Ev {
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
        iter: line.iter,
        kind: line.kind,
        scope: line.scope,
    }
}

fn fold(id: &str, evs: &[Ev]) -> JobRecord {
    let mut submission_id = String::new();
    let mut from = String::new();
    let mut runner = String::new();
    let mut phase = String::new();
    let mut task = String::new();
    let mut result = String::new();
    let mut answer = String::new();
    let mut parent = String::new();
    let mut iter = 0u32;
    let mut kind = String::new();
    let mut scope = String::new();
    let mut created_ms = evs[0].ts;
    let mut updated_ms = evs[0].ts;
    for ev in evs {
        if !ev.submission_id.is_empty() {
            submission_id = ev.submission_id.clone();
        }
        if ev.ts < created_ms {
            created_ms = ev.ts;
        }
        if ev.ts >= updated_ms {
            updated_ms = ev.ts;
        }
        if !ev.from.is_empty() {
            from = ev.from.clone();
        }
        if !ev.runner.is_empty() {
            runner = ev.runner.clone();
        }
        if !ev.phase.is_empty() {
            phase = ev.phase.clone();
        }
        if !ev.task.is_empty() {
            task = ev.task.clone();
        }
        if !ev.result.is_empty() {
            result = clip_chars(&ev.result, archive::JOB_TEXT_CHARS);
            if ev.phase != "blocked" {
                answer = result.clone();
            }
        }
        if !ev.parent.is_empty() {
            parent = ev.parent.clone();
        }
        if ev.iter > 0 {
            iter = ev.iter;
        }
        if !ev.kind.is_empty() {
            kind = ev.kind.clone();
        }
        if !ev.scope.is_empty() {
            scope = ev.scope.clone();
        }
    }
    if kind.is_empty() && matches!(phase.as_str(), "blocked" | "continue" | "handoff") {
        kind = "task".into();
    }
    if phase == "blocked" && !answer.is_empty() && answer != result {
        if answer.contains(&result) {
            result = answer;
        } else {
            let reason = crate::agent::prompt::clip_head(
                &format!("卡点：{result}\n\n"),
                archive::JOB_TEXT_CHARS,
            );
            let budget = archive::JOB_TEXT_CHARS.saturating_sub(reason.chars().count());
            result = reason + &crate::agent::prompt::clip_ends(&answer, budget);
        }
    }
    let snippet = snippet_of(&task, &result);
    JobRecord {
        submission_id,
        id: id.to_string(),
        from,
        runner,
        phase,
        snippet,
        task,
        result,
        created_ms,
        updated_ms,
        parent,
        iter,
        kind,
        scope,
    }
}

fn snippet_of(task: &str, result: &str) -> String {
    let src = if task.trim().is_empty() { result } else { task };
    let mut out = String::new();
    let mut truncated = false;
    for ch in src.chars() {
        if ch.is_control() {
            continue;
        }
        if out.chars().count() >= 80 {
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

fn clip_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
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

fn hist_events(dir: &Path) -> Vec<Ev> {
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
    let mut out = Vec::new();
    for item in &disk.room {
        push_hist(&mut out, item);
    }
    for dm in &disk.dms {
        for item in &dm.log {
            push_hist(&mut out, item);
        }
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
        phase: phase_name(*phase).to_string(),
        task: String::new(),
        result: if *phase == Phase::Accepted {
            String::new()
        } else {
            text.clone()
        },
        parent: String::new(),
        iter: 0,
        kind: String::new(),
        scope: match scope {
            crate::protocol::Scope::Room => "room",
            crate::protocol::Scope::Dm => "dm",
        }
        .into(),
    });
}

fn format_at(ts: u64, full: bool) -> String {
    let secs = (ts / 1000) as i64;
    let mut tm = Tm::zero();
    // localtime_r writes `tm` and does not keep the pointer.
    let ptr = unsafe { localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return ts.to_string();
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_util::scratch;

    #[test]
    fn task_area_same_millisecond_continuations_choose_the_leaf_not_lexical_id() {
        let data = scratch();
        persist_meta(
            &data,
            "clock-f",
            "alice",
            "worker",
            "done",
            "original",
            "",
            1,
            "",
            1,
            "managed_task",
            "room",
            "",
        );
        persist_meta(
            &data,
            "clock-10",
            "alice",
            "worker",
            "queued",
            "next",
            "",
            1,
            "clock-f",
            2,
            "managed_task",
            "room",
            "",
        );
        let rows = query(
            &data,
            &JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for rows in [rows.clone(), rows.into_iter().rev().collect()] {
            let tasks = task_list(&rows, "alice");
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].id, "clock-f");
            assert_eq!(tasks[0].job_id, "clock-10");
            assert_eq!(tasks[0].status, "queued");
            let mut jobs = tasks[0].jobs.clone();
            jobs.sort();
            assert_eq!(jobs, ["clock-10", "clock-f"]);
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn pending_tasks_keep_only_unfinished_room_leaves_for_the_original_sender() {
        let dir = scratch();
        let put = |id, from, phase, parent, kind, scope| {
            archive::append_job_context(
                &dir,
                1,
                id,
                from,
                "coder",
                phase,
                "original acceptance",
                "missing address",
                parent,
                1,
                kind,
                scope,
            );
        };
        put("pending", "alice", "blocked", "", "task", "room");
        put("private", "alice", "blocked", "", "task", "dm");
        put("unknown", "alice", "blocked", "", "task", "");
        put("other", "bob", "blocked", "", "task", "room");
        put("chat", "alice", "done", "", "", "room");
        put("accepted", "alice", "accepted", "", "task", "room");
        put("cleared", "alice", "cleared", "", "task", "room");
        put("active", "alice", "inflight", "", "task", "room");
        put("queued", "alice", "queued", "", "task", "room");
        put("old", "alice", "blocked", "", "task", "room");
        put("successor", "alice", "accepted", "old", "task", "room");
        put("handoff", "alice", "handoff", "", "task", "room");
        archive::append_job_context(
            &dir,
            2,
            "leaf",
            "coder",
            "coder",
            "blocked",
            "specific handed-off step",
            "latest blocker",
            "handoff",
            1,
            "task",
            "room",
        );
        put("legacy", "alice", "blocked", "", "", "room");
        archive::append_job_context(
            &dir,
            2,
            "stopped",
            "alice",
            "coder",
            "error",
            "stop task",
            "已停止",
            "",
            1,
            "task",
            "room",
        );
        let rows = pending_tasks(&dir, Some("alice"));
        let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, ["leaf", "legacy", "pending"]);
        assert_eq!(rows[0].from, "alice");
        assert!(rows[0].task.contains("原任务及验收标准（handoff）"));
        assert!(rows[0].task.contains("original acceptance"));
        assert!(rows[0].task.contains("specific handed-off step"));
        assert!(pending_tasks(&dir, Some("stranger")).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn blocked_snapshot_preserves_numbered_choices_in_task_state() {
        let choices = "静态验收失败，尚未授权修改。\n\
            1. 先修技能重生成设计，不改业务代码。\n\
            2. 设计与业务代码一起补齐。";
        for answer in [
            choices.to_string(),
            format!(
                "{}\n{choices}",
                "证".repeat(archive::JOB_TEXT_CHARS - choices.chars().count() - 1)
            ),
        ] {
            let dir = scratch();
            for (ts, phase, result) in [
                (1, "done", answer.as_str()),
                (2, "blocked", "需要选择修复范围，推荐方案1"),
            ] {
                archive::append_job_context(
                    &dir,
                    ts,
                    "decision",
                    "alice",
                    "coder",
                    phase,
                    "按原范围验收",
                    result,
                    "",
                    1,
                    "task",
                    "room",
                );
            }
            let rows = query(
                &dir,
                &JobQuery {
                    id: Some("decision".into()),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].phase, "blocked");
            assert!(rows[0].result.contains(choices), "{}", rows[0].result);
            assert!(rows[0].result.contains("需要选择修复范围，推荐方案1"));
            assert!(rows[0].result.chars().count() <= archive::JOB_TEXT_CHARS);
            let pending = pending_tasks(&dir, Some("alice"));
            assert_eq!(pending[0].result, rows[0].result);
            assert_eq!(
                room_tasks(&rows, "alice", Some("decision"))[0]["result"],
                rows[0].result
            );

            archive::append_job_context(
                &dir,
                3,
                "decision",
                "alice",
                "coder",
                "error",
                "",
                "已停止",
                "",
                1,
                "task",
                "room",
            );
            assert!(pending_tasks(&dir, Some("alice")).is_empty());
            assert_eq!(
                query(
                    &dir,
                    &JobQuery {
                        id: Some("decision".into()),
                        limit: 1,
                    },
                )[0]
                .result,
                "已停止"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn task_context_summarizes_candidates_but_keeps_linked_evidence_and_scope() {
        let dir = scratch();
        let goal = format!("原验收标准{}授权边界", "目".repeat(1500));
        let answer = format!(
            "已验证{}方案1：只读复验{}方案2：修改后复验",
            "证".repeat(900),
            "据".repeat(900)
        );
        for (id, from, parent, scope) in [
            ("origin", "alice", "", "room"),
            ("selected", "coder", "origin", "room"),
            ("bridge", "coder", "origin", "room"),
            ("unrelated", "alice", "", "room"),
            ("other", "bob", "", "room"),
            ("private", "alice", "", "dm"),
        ] {
            archive::append_job_context(
                &dir,
                1,
                id,
                from,
                "coder",
                if id == "bridge" {
                    "continue"
                } else {
                    "blocked"
                },
                &goal,
                &answer,
                parent,
                1,
                "task",
                scope,
            );
        }
        let rows = query(
            &dir,
            &JobQuery {
                id: None,
                limit: 10,
            },
        );
        let index = room_tasks(&rows, "alice", None);
        assert_eq!(index.len(), 2);
        for task in &index {
            assert_eq!(task["detail"], false);
            assert!(task["goal"].as_str().unwrap().chars().count() <= 160);
            assert!(task["result"].as_str().unwrap().chars().count() <= 240);
            assert!(!task["result"].as_str().unwrap().contains("方案1"));
        }
        let linked = room_tasks(&rows, "alice", Some("selected"));
        let selected = linked.iter().find(|task| task["id"] == "selected").unwrap();
        assert_eq!(selected["detail"], true);
        assert_eq!(selected["goal"], goal);
        assert_eq!(selected["result"], answer);
        assert_eq!(
            linked
                .iter()
                .find(|task| task["id"] == "unrelated")
                .unwrap()["detail"],
            false
        );
        assert!(linked
            .iter()
            .all(|task| task["id"] != "other" && task["id"] != "private"));
        let resumed = room_tasks(&rows, "alice", Some("origin"));
        assert_eq!(
            resumed.iter().find(|task| task["id"] == "origin").unwrap()["result"],
            answer
        );
        let continued = room_tasks(&rows, "alice", Some("bridge"));
        assert_eq!(
            continued
                .iter()
                .find(|task| task["id"] == "origin")
                .unwrap()["result"],
            answer
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn query_missing_dir_is_empty_and_does_not_create_it() {
        let dir = std::path::Path::new("/no/such/rumi-data-jobs");
        let q = JobQuery {
            id: Some("job-1".into()),
            limit: 10,
        };
        assert!(query(dir, &q).is_empty());
        assert!(!dir.exists());
        assert_eq!(q.limit, 10);
        assert_eq!(q.id.as_deref(), Some("job-1"));
    }

    #[test]
    fn record_keeps_dispatch_fields() {
        let row = JobRecord {
            submission_id: String::new(),
            id: "job-1".into(),
            from: "Grok Bot".into(),
            runner: "mac".into(),
            phase: "done".into(),
            snippet: "修一下登录".into(),
            task: "修一下登录".into(),
            result: "改好了".into(),
            created_ms: 1,
            updated_ms: 2,
            parent: String::new(),
            iter: 0,
            kind: String::new(),
            scope: String::new(),
        };
        assert_eq!(row.id, "job-1");
        assert_eq!(row.from, "Grok Bot");
        assert_eq!(row.runner, "mac");
        assert_eq!(row.phase, "done");
        assert_eq!(row.snippet, "修一下登录");
        assert!(row.updated_ms >= row.created_ms);
    }

    #[test]
    fn index_lists_newest_first_and_show_keeps_task() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let chat = b"stay\n";
        let hist = b"{}\n";
        std::fs::write(dir.join("log/chat"), chat).unwrap();
        std::fs::write(dir.join("hist.json"), hist).unwrap();
        persist(
            &dir,
            "aa-1",
            "Grok Bot",
            "mac",
            "inflight",
            "修一下登录",
            "",
            100,
        );
        persist(&dir, "bb-2", "Ada", "mac", "queued", "后一条", "", 200);
        persist(
            &dir,
            "aa-1",
            "Grok Bot",
            "mac",
            "done",
            "修一下登录",
            "改好了",
            150,
        );
        let listed = query(
            &dir,
            &JobQuery {
                id: None,
                limit: 10,
            },
        );
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "bb-2");
        assert_eq!(listed[1].id, "aa-1");
        assert_eq!(listed[1].phase, "done");
        assert_eq!(listed[1].snippet, "修一下登录");
        assert_eq!(listed[1].result, "改好了");
        assert_eq!(listed[1].created_ms, 100);
        assert_eq!(listed[1].updated_ms, 150);
        let one = query(
            &dir,
            &JobQuery {
                id: Some("aa-1".into()),
                limit: 0,
            },
        );
        assert_eq!(one.len(), 1);
        assert!(query(&dir, &JobQuery { id: None, limit: 0 },).is_empty());
        assert_eq!(std::fs::read(dir.join("log/chat")).unwrap(), chat);
        assert_eq!(std::fs::read(dir.join("hist.json")).unwrap(), hist);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hist_fallback_fills_jobs_the_index_does_not_have() {
        let dir = scratch();
        let disk = serde_json::json!({
            "room": [
                {"t": "sys", "text": "从 Ada 收到：旧的", "ts": 10},
                {
                    "t": "prog",
                    "job_id": "hist-1",
                    "scope": "room",
                    "asker": "Ada",
                    "runner": "mac",
                    "to": null,
                    "phase": "done",
                    "text": "改好了",
                    "ts": 50
                },
                {
                    "t": "prog",
                    "job_id": "note-1",
                    "scope": "room",
                    "asker": "Ada",
                    "runner": "mac",
                    "to": null,
                    "phase": "note",
                    "text": "不要这条",
                    "ts": 40
                }
            ],
            "dms": [{
                "a": "Ada",
                "b": "mac",
                "log": [{
                    "t": "prog",
                    "job_id": "dm-1",
                    "scope": "dm",
                    "asker": "Ada",
                    "runner": "mac",
                    "to": "mac",
                    "phase": "error",
                    "text": "断线取消",
                    "ts": 60
                }]
            }]
        });
        let bytes = serde_json::to_vec_pretty(&disk).unwrap();
        std::fs::write(dir.join("hist.json"), &bytes).unwrap();
        persist(
            &dir,
            "idx-1",
            "Grok Bot",
            "mac",
            "inflight",
            "索引里的任务",
            "",
            10,
        );
        let rows = query(
            &dir,
            &JobQuery {
                id: None,
                limit: 10,
            },
        );
        let ids: Vec<_> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["dm-1", "hist-1", "idx-1"]);
        let hist = rows.iter().find(|r| r.id == "hist-1").unwrap();
        assert_eq!(hist.from, "Ada");
        assert_eq!(hist.runner, "mac");
        assert_eq!(hist.phase, "done");
        assert_eq!(hist.snippet, "改好了");
        assert_eq!(hist.created_ms, 50);
        assert!(rows.iter().all(|r| r.id != "note-1"));
        assert_eq!(std::fs::read(dir.join("hist.json")).unwrap(), bytes);
        assert!(!dir.join("hist.json.bak").exists());
        std::fs::write(dir.join("hist.json"), b"not-json").unwrap();
        let only = query(
            &dir,
            &JobQuery {
                id: Some("idx-1".into()),
                limit: 1,
            },
        );
        assert_eq!(only.len(), 1);
        assert_eq!(std::fs::read(dir.join("hist.json")).unwrap(), b"not-json");
        assert!(!dir.join("hist.json.bak").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn later_hist_result_keeps_the_indexed_task() {
        let dir = scratch();
        persist(
            &dir,
            "aa-1",
            "Grok Bot",
            "mac",
            "inflight",
            "修一下登录",
            "",
            10,
        );
        let disk = serde_json::json!({
            "room": [{
                "t": "prog",
                "job_id": "aa-1",
                "scope": "room",
                "asker": "Grok Bot",
                "runner": "mac",
                "to": null,
                "phase": "done",
                "text": "改好了",
                "ts": 20
            }]
        });
        std::fs::write(dir.join("hist.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
        let rows = query(
            &dir,
            &JobQuery {
                id: Some("aa-1".into()),
                limit: 1,
            },
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].phase, "done");
        assert_eq!(rows[0].task, "修一下登录");
        assert_eq!(rows[0].snippet, "修一下登录");
        assert_eq!(rows[0].result, "改好了");
        assert_eq!(rows[0].created_ms, 10);
        assert_eq!(rows[0].updated_ms, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_accepts_a_unique_prefix() {
        let dir = scratch();
        persist(&dir, "ab-1", "A", "mac", "done", "一", "ok", 1);
        persist(&dir, "ab-2", "A", "mac", "done", "二", "ok", 2);
        persist(&dir, "cd-3", "A", "mac", "done", "三", "ok", 3);
        assert!(matches!(find(&dir, "ab-1"), Found::One(row) if row.task == "一"));
        assert!(matches!(find(&dir, "cd"), Found::One(row) if row.id == "cd-3"));
        assert!(matches!(find(&dir, "ab"), Found::Many(rows) if rows.len() == 2));
        assert!(matches!(find(&dir, "zz"), Found::None));
        assert!(matches!(find(&dir, ""), Found::None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snippet_collapses_a_long_task() {
        let dir = scratch();
        let task = format!("修{}", "啊".repeat(90));
        persist(&dir, "aa-1", "Grok Bot", "mac", "queued", &task, "", 1);
        let rows = query(&dir, &JobQuery { id: None, limit: 1 });
        assert_eq!(rows[0].snippet.chars().count(), 81);
        assert!(rows[0].snippet.ends_with('…'));
        assert!(rows[0].task.contains('啊'));
        assert!(format_ts(1_700_000_000_000).contains(':'));
        assert!(format_short(1_700_000_000_000).contains(':'));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
