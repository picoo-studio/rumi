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

pub(crate) use cache::enable as enable_cache;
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
