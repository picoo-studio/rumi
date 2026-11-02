//! 任务记录（P1 数据层）。
//!
//! - `log/task/<id>.json`：一条任务的当前快照，原子写（tmp + rename）。
//! - `log/task/<id>.log`：过程记录，JSONL 追加，只放事件和引用，不复制正文（正文在 `log/t`）。
//! - `log/task/job/<job_id>`：job → task 归属索引，续派/交接/评审沿 parent 找回同一条任务。
//! - `log/plan/<job_id>.json` 仍由 `rumi_plan` 写；这里只单向映射成 `steps`/`cursor`，不回写。
//! - 没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。
//!
//! 损坏文件只记错误日志，当作没有，不崩。

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::protocol::{StepStatus, TaskStep};
use crate::protocol::{Todo, TodoStatus};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Planned,
    Queued,
    Running,
    /// 可续跑（含 hub 重启后失联）。
    Paused,
    Blocked,
    Done,
    Failed,
    /// 用户停止，不可续跑。
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// job 阶段 → 任务状态。`cleared` 等不认识的阶段返回 None，不改状态。
    pub fn from_phase(phase: &str, result: &str) -> Option<Self> {
        Some(match phase {
            "queued" => Self::Queued,
            "inflight" | "continue" | "handoff" => Self::Running,
            "blocked" => Self::Blocked,
            "done" | "accepted" => Self::Done,
            "error" if result == crate::protocol::STOPPED => Self::Cancelled,
            "error" if result == "断线取消" => Self::Paused,
            "error" => Self::Failed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    #[default]
    Simple,
    Planned,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Chat,
    Send,
    Slash,
    Agent,
    Api,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Send => "send",
            Self::Slash => "slash",
            Self::Agent => "agent",
            Self::Api => "api",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSource {
    pub kind: SourceKind,
    pub from: String,
    pub submission_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub source: TaskSource,
    pub status: TaskStatus,
    pub kind: TaskKind,
    pub scope: String,
    pub runner: String,
    pub result: String,
    pub no_go: Vec<String>,
    pub acceptance: Vec<String>,
    pub refs: Vec<String>,
    pub steps: Vec<TaskStep>,
    /// 下一个要跑（或正在跑）的步骤序号；0 表示没有步骤或全部完成。
    pub cursor: u32,
    pub jobs: Vec<String>,
    pub workflow_id: Option<String>,
    /// 用户按了暂停：当前 job 的「已停止」终态记成 paused 而不是 cancelled。
    pub pause_req: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
}

fn dir(data: &Path) -> PathBuf {
    data.join("log/task")
}

fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

pub fn save(data: &Path, rec: &TaskRecord) -> std::io::Result<()> {
    if !safe(&rec.id) {
        return Err(std::io::Error::other("任务 id 不合法"));
    }
    let dir = dir(data);
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec_pretty(rec).map_err(std::io::Error::other)?;
    let tmp = dir.join(format!("{}.json.tmp", rec.id));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{}.json", rec.id)))
}

pub fn load(data: &Path, id: &str) -> Option<TaskRecord> {
    if !safe(id) {
        return None;
    }
    let bytes = std::fs::read(dir(data).join(format!("{id}.json"))).ok()?;
    match serde_json::from_slice(&bytes) {
        Ok(rec) => Some(rec),
        Err(error) => {
            crate::log_err(data, &format!("任务记录损坏 {id}: {error}"));
            None
        }
    }
}

/// 全部可读的任务记录，新的在前。损坏的跳过。
pub fn list(data: &Path) -> Vec<TaskRecord> {
    let Ok(entries) = std::fs::read_dir(dir(data)) else {
        return Vec::new();
    };
    let mut out: Vec<TaskRecord> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            load(data, id)
        })
        .collect();
    out.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    out
}

#[derive(Serialize)]
struct LogLine<'a> {
    ts: u64,
    event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    step: Option<u32>,
    job_id: &'a str,
    note: &'a str,
}

pub fn append_log(
    data: &Path,
    id: &str,
    event: &str,
    step: Option<u32>,
    job_id: &str,
    note: &str,
) {
    if !safe(id) {
        return;
    }
    let dir = dir(data);
    let _ = std::fs::create_dir_all(&dir);
    let line = LogLine {
        ts: crate::protocol::now_ms(),
        event,
        step,
        job_id,
        note,
    };
    let Ok(mut text) = serde_json::to_string(&line) else {
        return;
    };
    text.push('\n');
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{id}.log")))
    {
        let _ = file.write_all(text.as_bytes());
    }
}

/// 读过程记录原文行（测试和回溯用）。
pub fn read_log(data: &Path, id: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir(data).join(format!("{id}.log")))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn owner(data: &Path, job_id: &str) -> Option<String> {
    if !safe(job_id) {
        return None;
    }
    let id = std::fs::read_to_string(dir(data).join("job").join(job_id)).ok()?;
    let id = id.trim();
    safe(id).then(|| id.to_string())
}

fn link(data: &Path, job_id: &str, task_id: &str) {
    if !safe(job_id) {
        return;
    }
    let jdir = dir(data).join("job");
    let _ = std::fs::create_dir_all(&jdir);
    let _ = std::fs::write(jdir.join(job_id), task_id);
}

/// hub 留档时的一次 job 快照。
#[derive(Debug, Clone, Default)]
pub struct JobEvent<'a> {
    pub id: &'a str,
    pub parent: &'a str,
    pub from: &'a str,
    pub runner: &'a str,
    pub phase: &'a str,
    pub text: &'a str,
    pub result: &'a str,
    pub kind: &'a str,
    pub scope: &'a str,
    pub submission_id: &'a str,
    pub ts: u64,
}

fn source_of(ev: &JobEvent) -> SourceKind {
    match ev.kind {
        "task" | "managed_task" => SourceKind::Slash,
        "review" => SourceKind::Agent,
        _ => SourceKind::Chat,
    }
}

/// 建或更新 job 所属的任务。kind 为空的普通对话不建记录（进行中的由 task_list 现场列出）。
pub fn on_job(data: &Path, ev: &JobEvent) -> Option<TaskRecord> {
    let joined = owner(data, ev.id).or_else(|| {
        (!ev.parent.is_empty())
            .then(|| owner(data, ev.parent))
            .flatten()
    });
    if joined.is_none() && ev.kind.is_empty() {
        return None;
    }
    let id = joined.unwrap_or_else(|| ev.id.to_string());
    let mut rec = load(data, &id).unwrap_or_else(|| TaskRecord {
        id: id.clone(),
        title: crate::agent::prompt::clip_head(ev.text.lines().next().unwrap_or(""), 200),
        goal: ev.text.to_string(),
        source: TaskSource {
            kind: source_of(ev),
            from: ev.from.to_string(),
            submission_id: ev.submission_id.to_string(),
        },
        scope: ev.scope.to_string(),
        created_ms: ev.ts,
        ..TaskRecord::default()
    });
    if !rec.jobs.iter().any(|j| j == ev.id) {
        rec.jobs.push(ev.id.to_string());
        link(data, ev.id, &id);
    }
    if let Some(status) = TaskStatus::from_phase(ev.phase, ev.result) {
        rec.status = match status {
            TaskStatus::Cancelled if rec.pause_req => TaskStatus::Paused,
            other => other,
        };
        if !matches!(status, TaskStatus::Queued) {
            rec.pause_req = false;
        }
    }
    rec.runner = ev.runner.to_string();
    if !ev.result.is_empty() {
        rec.result = ev.result.to_string();
    }
    rec.updated_ms = ev.ts;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
        return None;
    }
    append_log(data, &id, &format!("phase:{}", ev.phase), None, ev.id, "");
    Some(rec)
}

fn step_status(s: TodoStatus) -> StepStatus {
    match s {
        TodoStatus::Pending => StepStatus::Pending,
        TodoStatus::InProgress => StepStatus::Running,
        TodoStatus::Completed => StepStatus::Done,
    }
}

/// `rumi_plan` 快照 → steps/cursor（单向）。标题相同的步骤保留起止时间。
pub fn steps_from_plan(
    old: &[TaskStep],
    items: &[Todo],
    job_id: &str,
    agent: &str,
    now: u64,
) -> (Vec<TaskStep>, u32) {
    let steps: Vec<TaskStep> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let prev = old.iter().find(|s| s.title == item.title);
            let status = step_status(item.status);
            let started_ms = prev.map_or(0, |s| s.started_ms);
            let started_ms = if started_ms == 0 && status != StepStatus::Pending {
                now
            } else {
                started_ms
            };
            let ended_ms = match (status, prev.map_or(0, |s| s.ended_ms)) {
                (StepStatus::Done, 0) => now,
                (StepStatus::Done, t) => t,
                _ => 0,
            };
            TaskStep {
                n: i as u32 + 1,
                title: item.title.clone(),
                status,
                agent: agent.to_string(),
                started_ms,
                ended_ms,
                summary: prev.map(|s| s.summary.clone()).unwrap_or_default(),
                job_id: job_id.to_string(),
            }
        })
        .collect();
    let cursor = steps
        .iter()
        .find(|s| s.status != StepStatus::Done && s.status != StepStatus::Skipped)
        .map_or(0, |s| s.n);
    (steps, cursor)
}

pub fn on_plan(data: &Path, job_id: &str, agent: &str, items: &[Todo]) -> Option<TaskRecord> {
    let id = owner(data, job_id)?;
    let mut rec = load(data, &id)?;
    let now = crate::protocol::now_ms();
    let (steps, cursor) = steps_from_plan(&rec.steps, items, job_id, agent, now);
    rec.steps = steps;
    rec.cursor = cursor;
    rec.kind = TaskKind::Planned;
    rec.updated_ms = now;
    save(data, &rec).ok()?;
    let done = rec
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Done)
        .count();
    append_log(
        data,
        &id,
        "plan",
        (cursor > 0).then_some(cursor),
        job_id,
        &format!("{done}/{}", rec.steps.len()),
    );
    Some(rec)
}

fn kind_str(k: TaskKind) -> &'static str {
    match k {
        TaskKind::Simple => "simple",
        TaskKind::Planned => "planned",
    }
}

/// tasks 页数据：旧链推导为底，叠上 `log/task` 记录的步骤等字段；
/// 再补上 kind 为空、仍在排队或执行的普通派发，让进行中的任务可见。
pub fn view(data: &Path, rows: &[super::JobRecord], person: &str) -> Vec<crate::protocol::Task> {
    use crate::protocol::{Scope, Task};
    use std::collections::{HashMap, HashSet};
    let mut tasks = super::task_list(rows, person);
    let recs: HashMap<String, TaskRecord> =
        list(data).into_iter().map(|r| (r.id.clone(), r)).collect();
    for task in &mut tasks {
        if let Some(rec) = recs.get(&task.id) {
            task.kind = kind_str(rec.kind).into();
            task.source = rec.source.kind.as_str().into();
            task.cursor = rec.cursor;
            task.steps = rec.steps.clone();
            task.goal = rec.goal.clone();
            task.no_go = rec.no_go.clone();
            task.acceptance = rec.acceptance.clone();
            task.status = super::control::effective(&task.status, &task.result, Some(rec));
        } else {
            task.status = super::control::effective(&task.status, &task.result, None);
        }
    }
    let known: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
    for row in rows {
        if !row.kind.is_empty()
            || !row.parent.is_empty()
            || !matches!(row.phase.as_str(), "queued" | "inflight")
            || known.contains(&row.id)
        {
            continue;
        }
        let (scope, peer) = match row.scope.as_str() {
            "room" => (Scope::Room, None),
            "dm" if row.from == person => (Scope::Dm, Some(row.runner.clone())),
            "dm" if row.runner == person => (Scope::Dm, Some(row.from.clone())),
            _ => continue,
        };
        tasks.push(Task {
            id: row.id.clone(),
            job_id: row.id.clone(),
            scope,
            peer,
            from: row.from.clone(),
            runner: row.runner.clone(),
            title: crate::agent::prompt::clip_head(&row.task, 600),
            status: row.phase.clone(),
            result: crate::agent::prompt::clip_ends(&row.result, 2000),
            updated_ms: row.updated_ms,
            todos: Vec::new(),
            kind: "simple".into(),
            source: "chat".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
        });
    }
    tasks.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then_with(|| a.id.cmp(&b.id)));
    tasks
}

pub const ORPHAN_NOTE: &str = "hub 重启后已暂停，可续跑";

/// hub 内存里已没有的排队/执行任务（hub 重启或失联）显示为 paused，可续跑，不再算失败。
/// 返回是否改了。
pub fn pause_orphan(task: &mut crate::protocol::Task, alive: bool) -> bool {
    if alive || !matches!(task.status.as_str(), "queued" | "inflight") {
        return false;
    }
    task.status = "paused".into();
    task.result = ORPHAN_NOTE.into();
    true
}

/// 把记录落成 paused（有记录才写）。
pub fn mark_paused(data: &Path, id: &str) {
    if let Some(mut rec) = load(data, id) {
        if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            rec.status = TaskStatus::Paused;
            rec.result = ORPHAN_NOTE.into();
            if save(data, &rec).is_ok() {
                append_log(data, id, "paused", None, "", ORPHAN_NOTE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-task-{name}-{}-{}",
            std::process::id(),
            crate::protocol::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn ev<'a>(id: &'a str, parent: &'a str, phase: &'a str, kind: &'a str) -> JobEvent<'a> {
        JobEvent {
            id,
            parent,
            from: "永杰",
            runner: "max",
            phase,
            text: "回归用例\n细节",
            kind,
            scope: "room",
            ts: 10,
            ..JobEvent::default()
        }
    }

    #[test]
    fn record_round_trips_and_old_fields_default() {
        let data = tmp("rt");
        let rec = TaskRecord {
            id: "a-1".into(),
            title: "t".into(),
            status: TaskStatus::Paused,
            steps: vec![TaskStep {
                n: 1,
                title: "s".into(),
                status: StepStatus::Running,
                ..TaskStep::default()
            }],
            cursor: 1,
            workflow_id: Some("w".into()),
            ..TaskRecord::default()
        };
        save(&data, &rec).unwrap();
        assert_eq!(load(&data, "a-1"), Some(rec));
        std::fs::write(data.join("log/task/old.json"), r#"{"id":"old","x":1}"#).unwrap();
        let old = load(&data, "old").unwrap();
        assert_eq!(old.status, TaskStatus::Planned);
        assert!(old.steps.is_empty());
        assert_eq!(list(&data).len(), 2);
    }

    #[test]
    fn corrupt_file_is_skipped_not_fatal() {
        let data = tmp("bad");
        std::fs::create_dir_all(data.join("log/task")).unwrap();
        std::fs::write(data.join("log/task/bad.json"), b"{not json").unwrap();
        assert!(load(&data, "bad").is_none());
        assert!(list(&data).is_empty());
        assert!(load(&data, "../x").is_none());
    }

    #[test]
    fn job_chain_joins_one_task_with_log() {
        let data = tmp("chain");
        assert!(on_job(&data, &ev("c-0", "", "inflight", "")).is_none());
        let rec = on_job(&data, &ev("a-1", "", "inflight", "task")).unwrap();
        assert_eq!(rec.status, TaskStatus::Running);
        assert_eq!(rec.title, "回归用例");
        assert_eq!(rec.source.kind, SourceKind::Slash);
        let mut stop = ev("a-2", "a-1", "error", "task");
        stop.result = crate::protocol::STOPPED;
        let rec = on_job(&data, &stop).unwrap();
        assert_eq!(rec.id, "a-1");
        assert_eq!(rec.jobs, vec!["a-1", "a-2"]);
        assert_eq!(rec.status, TaskStatus::Cancelled);
        assert_eq!(read_log(&data, "a-1").len(), 2);
    }

    #[test]
    fn plan_maps_to_steps_and_cursor() {
        let data = tmp("plan");
        on_job(&data, &ev("p-1", "", "inflight", "task")).unwrap();
        let todo = |id: &str, s| Todo {
            id: id.into(),
            title: id.into(),
            status: s,
        };
        let rec = on_plan(
            &data,
            "p-1",
            "max",
            &[
                todo("a", TodoStatus::Completed),
                todo("b", TodoStatus::InProgress),
                todo("c", TodoStatus::Pending),
            ],
        )
        .unwrap();
        assert_eq!(rec.kind, TaskKind::Planned);
        assert_eq!(rec.cursor, 2);
        assert_eq!(rec.steps[0].status, StepStatus::Done);
        assert!(rec.steps[0].ended_ms > 0);
        assert_eq!(rec.steps[2].n, 3);
        assert!(on_plan(&data, "nobody", "max", &[]).is_none());
        let log = read_log(&data, "p-1");
        assert_eq!(log.last().unwrap()["event"], "plan");
        assert_eq!(log.last().unwrap()["note"], "1/3");
    }

    #[test]
    fn phase_mapping_separates_pause_and_cancel() {
        assert_eq!(TaskStatus::from_phase("error", "断线取消"), Some(TaskStatus::Paused));
        assert_eq!(
            TaskStatus::from_phase("error", crate::protocol::STOPPED),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(TaskStatus::from_phase("error", "x"), Some(TaskStatus::Failed));
        assert_eq!(TaskStatus::from_phase("accepted", ""), Some(TaskStatus::Done));
        assert_eq!(TaskStatus::from_phase("cleared", ""), None);
    }

    fn row(id: &str, kind: &str, phase: &str, scope: &str) -> super::super::JobRecord {
        super::super::JobRecord {
            submission_id: String::new(),
            id: id.into(),
            from: "alice".into(),
            runner: "max".into(),
            phase: phase.into(),
            snippet: String::new(),
            task: format!("做 {id}"),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
            parent: String::new(),
            iter: 1,
            kind: kind.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn view_lists_empty_kind_inflight_and_overlays_steps() {
        let data = tmp("view");
        let rows = vec![
            row("chat-run", "", "inflight", "room"),
            row("chat-done", "", "done", "room"),
            row("dm-other", "", "inflight", "dm"),
            row("t-1", "task", "inflight", "room"),
        ];
        on_job(&data, &ev("t-1", "", "inflight", "task")).unwrap();
        on_plan(
            &data,
            "t-1",
            "max",
            &[Todo {
                id: "a".into(),
                title: "a".into(),
                status: TodoStatus::InProgress,
            }],
        )
        .unwrap();
        let tasks = view(&data, &rows, "bob");
        let ids: Vec<_> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"chat-run"), "{ids:?}");
        assert!(!ids.contains(&"chat-done"));
        assert!(!ids.contains(&"dm-other"));
        let t = tasks.iter().find(|t| t.id == "t-1").unwrap();
        assert_eq!((t.kind.as_str(), t.cursor, t.steps.len()), ("planned", 1, 1));
        let c = tasks.iter().find(|t| t.id == "chat-run").unwrap();
        assert_eq!(c.source, "chat");
    }

    #[test]
    fn orphan_running_becomes_paused_not_error() {
        let data = tmp("orphan");
        let rows = vec![row("t-1", "task", "inflight", "room")];
        on_job(&data, &ev("t-1", "", "inflight", "task")).unwrap();
        let mut tasks = view(&data, &rows, "alice");
        assert!(!pause_orphan(&mut tasks[0], true));
        assert_eq!(tasks[0].status, "inflight");
        assert!(pause_orphan(&mut tasks[0], false));
        assert_eq!(tasks[0].status, "paused");
        assert_eq!(tasks[0].result, ORPHAN_NOTE);
        mark_paused(&data, "t-1");
        assert_eq!(load(&data, "t-1").unwrap().status, TaskStatus::Paused);
        let mut done = tasks[0].clone();
        done.status = "done".into();
        assert!(!pause_orphan(&mut done, false));
    }
}
