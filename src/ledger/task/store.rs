//! Task snapshots and indexes: locks, atomic reads/writes, process log and watchers.
//!
//! 侧车压缩/裁剪与链接维护策略（事件侧车、外链去重、笔记链接重写）在 `spill.rs`；
//! 本文件只保留存储原语，落盘前回调 `spill::spill_events` / `spill::merge_external_links`。

use super::*;
use crate::ledger;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use tokio::sync::watch;

pub(super) fn dir(data: &Path) -> PathBuf {
    data.join("log/task")
}

pub(crate) fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

pub(crate) fn cron_input(data: &Path, id: &str) -> Result<TaskRecord, String> {
    if !safe(id) {
        return Err(format!("任务编号不合法：{id}"));
    }
    let bytes = std::fs::read(dir(data).join(format!("{id}.json")))
        .map_err(|error| format!("读取任务 {id}：{error}"))?;
    let record: TaskRecord =
        serde_json::from_slice(&bytes).map_err(|error| format!("解析任务 {id}：{error}"))?;
    if record.id != id {
        return Err(format!("任务快照编号与 {id} 不一致"));
    }
    let mut record = record;
    migrate_legacy(&mut record);
    Ok(record)
}

/// 每张卡一把文件锁（flock），是状态写路径的最外层锁。
///
/// 锁序：卡锁 →（短暂、叶级）缓存锁 / SUBSCRIBERS / WAITERS。
/// 持缓存锁时不得取卡锁；同一线程不得嵌套两把卡锁（flock 按打开描述符互斥，
/// 同进程二次打开再锁会死锁），持锁内核走 `save_locked`，不再调 `save()`。
pub(super) fn snapshot_lock(data: &Path, id: &str) -> std::io::Result<std::fs::File> {
    if !safe(id) {
        return Err(std::io::Error::other("任务 id 不合法"));
    }
    let dir = dir(data);
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{id}.lock")))?;
    lock.lock()?;
    Ok(lock)
}

pub fn save(data: &Path, rec: &TaskRecord) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, &rec.id)?;
    let mut rec = rec.clone();
    if let Some(previous) =
        ledger::cache::fresh_record(data, &rec.id).unwrap_or_else(|| load_disk(data, &rec.id))
    {
        // A stale hub snapshot must not undo a CLI correction or completed model filing.
        rec.filing = previous.filing;
        rec.historical_fields = previous.historical_fields;
        // 旧优先级留底是历史事实，新快照没带就沿用盘上的，不因为一次保存丢掉。
        if rec.legacy_priority.is_none() {
            rec.legacy_priority = previous.legacy_priority;
        }
        spill::merge_external_links(&mut rec, previous.external_links);
    }
    save_locked(data, rec)
}

/// `save()` 的持锁内核。调用方必须已持有该卡的快照锁、并在同一把锁下读过当前快照，
/// 所以这里不再做旧快照合并。所有状态落盘都经这里校验不变量后写盘；
/// 不得在持有缓存锁或其他卡锁时进入，锁序见 `snapshot_lock` 注释。
pub(super) fn save_locked(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
    if rec.created_ms == 0 {
        // 旧卡/夹具可能没带创建时间；落盘前补齐，保证盘上必有创建时间。
        rec.created_ms = rec.updated_ms.max(rumi_core::protocol::now_ms());
    }
    check_invariants(data, &rec)?;
    save_snapshot(data, rec)
}

/// 落盘前不变量：卡号合法、创建时间非零、卡状态与最新 job 的末行 phase 不矛盾。
fn check_invariants(data: &Path, rec: &TaskRecord) -> std::io::Result<()> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    if !safe(&rec.id) {
        return Err(invalid(format!("任务卡缺少合法卡号：{:?}", rec.id)));
    }
    if rec.created_ms == 0 {
        return Err(invalid(format!("任务 {} 缺少创建时间", rec.id)));
    }
    if let Some((job, phase)) = last_job_phase(data, rec) {
        // 写序是「先落卡、后补 job 行」（archive_card → on_job → persist_meta），
        // 卡状态合法地领先末行一个事件，终态卡配活跃 phase 是正常过渡，不判矛盾。
        // 真正不可能的是：最新 job 已交付/已失败（末行终态），卡却声称未执行或仍在计划——
        // 没有任何事件或人工操作能把已执行的卡改回这两种状态。
        let delivered = matches!(
            phase.as_str(),
            "done" | "accepted" | "error" | "failed" | "cancelled"
        );
        if delivered && matches!(rec.status, TaskStatus::NotExecuted | TaskStatus::Planned) {
            return Err(invalid(format!(
                "任务 {} 状态 {} 与最新 job {job} 的末行 phase {phase} 矛盾",
                rec.id,
                rec.status.as_str()
            )));
        }
    }
    Ok(())
}

/// 最新 job 在 `log/jobs` 里的末行 phase；没有记录返回 None，不做矛盾判断。
fn last_job_phase(data: &Path, rec: &TaskRecord) -> Option<(String, String)> {
    let job = rec.jobs.last().map(String::as_str).unwrap_or(&rec.id);
    let bytes = std::fs::read(data.join("log/jobs")).ok()?;
    let text = crate::agent::archive::job_log_utf8(&bytes)?;
    for line in text.lines().rev() {
        if let Some((id, phase)) = crate::agent::archive::job_log_id_and_phase(line) {
            if id == job {
                return Some((job.to_string(), phase.to_string()));
            }
        }
    }
    None
}

pub(crate) fn note_receipt_review(
    data: &Path,
    task: &str,
    receipt: &rumi_core::protocol::TaskReceiptRef,
    note: &str,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, task)?;
    let Some(mut record) =
        ledger::cache::fresh_record(data, task).unwrap_or_else(|| load_disk(data, task))
    else {
        return Ok(());
    };
    if record.status != TaskStatus::Paused
        || record.deleted
        || record.closed_off()
        || record.confirmation.is_some()
        || !record.awaiting_receipt_review()
        || record.receipt_ref().as_ref() != Some(receipt)
    {
        return Ok(());
    }
    let details = format!("{note}\n{}", record.verification_gap_summary());
    record.result = ledger::task_fold::with_note(&record.result, &details);
    record.updated_ms = rumi_core::protocol::now_ms();
    save_locked(data, record)
}

fn save_snapshot(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
    migrate_legacy(&mut rec);
    let (prior_filing, prior_dispatch) = ledger::cache::fresh_record(data, &rec.id)
        .unwrap_or_else(|| load_disk(data, &rec.id))
        .map_or((None, None), |prior| {
            (prior.filing, Some((prior.status, prior.dispatch_id)))
        });
    ledger::filing::prepare(data, &mut rec);
    if rec.filing != prior_filing {
        if let Some(filing) = &rec.filing {
            ledger::filing::append(data, &rec.id, filing)?;
        }
    }
    ledger::step_summary::normalize_steps(&mut rec.steps);
    spill::spill_events(data, &mut rec);
    sync_auto_archive(&mut rec);
    let bytes = serde_json::to_vec_pretty(&rec).map_err(std::io::Error::other)?;
    let dir = dir(data);
    let tmp = dir.join(format!("{}.json.tmp", rec.id));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{}.json", rec.id)))?;
    let wake = prior_dispatch
        .as_ref()
        .is_none_or(|(status, dispatch)| *status != rec.status || *dispatch != rec.dispatch_id)
        .then(|| rec.id.clone());
    crate::notify::saved(data, &rec, prior_dispatch.map(|(status, _)| status));
    ledger::cache::saved(data, rec);
    if let Some(id) = wake {
        notify_watchers(data, &id);
    }
    Ok(())
}

pub(crate) fn snapshot_stamp(data: &Path, id: &str) -> Option<ledger::cache::Stamp> {
    if safe(id) {
        ledger::cache::stamp(&dir(data).join(format!("{id}.json")))
            .filter(|(_, time)| time.is_some())
    } else {
        None
    }
}

pub fn load(data: &Path, id: &str) -> Option<TaskRecord> {
    inspect(data, id, TaskRecord::clone)
}

/// `project` 在缓存锁内执行，不得再调用账本。
pub(crate) fn inspect<T>(data: &Path, id: &str, project: impl Fn(&TaskRecord) -> T) -> Option<T> {
    if !safe(id) {
        return None;
    }
    if let Some(record) = ledger::cache::with(data, |state| state.records.get(id).map(&project)) {
        return record;
    }
    load_disk(data, id).as_ref().map(project)
}

pub(crate) fn load_current(data: &Path, id: &str) -> Option<TaskRecord> {
    if safe(id) {
        ledger::cache::fresh_record(data, id).unwrap_or_else(|| load_disk(data, id))
    } else {
        None
    }
}

pub(in crate::ledger) fn load_disk(data: &Path, id: &str) -> Option<TaskRecord> {
    let bytes = std::fs::read(dir(data).join(format!("{id}.json"))).ok()?;
    match serde_json::from_slice::<TaskRecord>(&bytes) {
        Ok(mut rec) => {
            ledger::step_summary::normalize_steps(&mut rec.steps);
            migrate_legacy(&mut rec);
            Some(rec)
        }
        Err(error) => {
            crate::log_err(data, &format!("任务记录损坏 {id}: {error}"));
            None
        }
    }
}

fn by_recent_update(a: &TaskRecord, b: &TaskRecord) -> std::cmp::Ordering {
    b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id))
}

pub(in crate::ledger) fn snapshots(data: &Path) -> Vec<TaskRecord> {
    matching(data, |record| !record.deleted)
}

/// Newest updates first, with task IDs ascending for ties.
/// The predicate runs under the ledger cache lock: inspect fields only, no ledger calls.
pub(crate) fn matching(data: &Path, predicate: impl Fn(&TaskRecord) -> bool) -> Vec<TaskRecord> {
    if let Some(mut records) = ledger::cache::with(data, |state| {
        state
            .records
            .values()
            .filter(|record| predicate(record))
            .cloned()
            .collect::<Vec<_>>()
    }) {
        records.sort_by(by_recent_update);
        return records;
    }
    all_disk(data).into_iter().filter(predicate).collect()
}

/// Card IDs for artifact cleanup and job-log IDs (including the card roots).
///
/// `log/jobs` 的身份是执行历史，不是活跃索引：只要卡片快照仍在原处（含软删除、
/// 自动收口），它的 job 行与产物就保留。唯一的自动回收路径是归档清理把文件搬走
/// （`archive_moved`，摘录已校验落盘），此后才允许 prune 丢弃对应行。
pub(crate) fn retention_ids(data: &Path) -> (HashSet<String>, HashSet<String>) {
    let mut tasks = HashSet::new();
    let mut jobs = HashSet::new();
    let mut retain = |record: &TaskRecord| {
        if !record.archive_moved() {
            tasks.insert(record.id.clone());
            jobs.insert(record.id.clone());
            jobs.extend(record.jobs.iter().cloned());
        }
    };
    if ledger::cache::with(data, |state| state.records.values().for_each(&mut retain)).is_none() {
        all_disk(data).iter().for_each(retain);
    }
    (tasks, jobs)
}

pub(super) fn all(data: &Path) -> Vec<TaskRecord> {
    matching(data, |_| true)
}

pub(in crate::ledger) fn all_disk(data: &Path) -> Vec<TaskRecord> {
    let Ok(entries) = std::fs::read_dir(dir(data)) else {
        return Vec::new();
    };
    let mut out: Vec<TaskRecord> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            safe(id).then(|| load_disk(data, id)).flatten()
        })
        .collect();
    out.sort_by(by_recent_update);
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

pub fn append_log(data: &Path, id: &str, event: &str, step: Option<u32>, job_id: &str, note: &str) {
    if !safe(id) {
        return;
    }
    let dir = dir(data);
    let _ = std::fs::create_dir_all(&dir);
    let line = LogLine {
        ts: rumi_core::protocol::now_ms(),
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

/// 计划没写进任务卡时留一条记录，别让失败静默。
pub fn reject_plan(data: &Path, job_id: &str, host: &str, reason: &str) {
    match owner(data, job_id) {
        Some(id) => append_log(
            data,
            &id,
            "plan_rejected",
            None,
            job_id,
            &format!("计划未写入：{reason}（host={host}）"),
        ),
        None => {
            let _ = crate::log_err(
                data,
                &format!("计划未写入且无可归属任务卡：{reason}（job={job_id} host={host}）"),
            );
        }
    }
}

/// 读过程记录原文行（测试和回溯用）。
pub fn read_log(data: &Path, id: &str) -> Vec<serde_json::Value> {
    read_log_text(data, id)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub(crate) fn read_log_text(data: &Path, id: &str) -> std::io::Result<String> {
    std::fs::read_to_string(dir(data).join(format!("{id}.log")))
}

pub fn owner(data: &Path, job_id: &str) -> Option<String> {
    if !safe(job_id) {
        return None;
    }
    if let Some(owner) = ledger::cache::with(data, |state| state.owners.get(job_id).cloned()) {
        return owner;
    }
    let id = std::fs::read_to_string(dir(data).join("job").join(job_id)).ok()?;
    let id = id.trim();
    safe(id).then(|| id.to_string())
}

pub(super) fn link(data: &Path, job_id: &str, task_id: &str) {
    if !safe(job_id) {
        return;
    }
    let jdir = dir(data).join("job");
    let _ = std::fs::create_dir_all(&jdir);
    match std::fs::write(jdir.join(job_id), task_id) {
        Ok(()) => ledger::cache::linked(data, job_id, task_id),
        Err(error) => {
            crate::log_err(data, &format!("任务归属保存失败 {job_id}: {error}"));
        }
    }
}

struct WatchEntry {
    sender: watch::Sender<()>,
    waiters: usize,
}

type WatchRegistry = HashMap<PathBuf, HashMap<String, WatchEntry>>;
static WAITERS: OnceLock<Mutex<WatchRegistry>> = OnceLock::new();

pub(crate) struct TaskChanges {
    data: PathBuf,
    id: String,
    receiver: watch::Receiver<()>,
}

impl TaskChanges {
    pub(crate) fn subscribe(data: &Path, id: &str) -> Self {
        let mut registry = WAITERS.get_or_init(Mutex::default).lock().unwrap();
        let entry = registry
            .entry(data.to_owned())
            .or_default()
            .entry(id.to_owned())
            .or_insert_with(|| WatchEntry {
                sender: watch::Sender::new(()),
                waiters: 0,
            });
        entry.waiters += 1;
        Self {
            data: data.to_owned(),
            id: id.to_owned(),
            receiver: entry.sender.subscribe(),
        }
    }

    pub(crate) async fn changed(&mut self) {
        self.receiver
            .changed()
            .await
            .expect("task watcher retains its sender");
    }
}

impl Drop for TaskChanges {
    fn drop(&mut self) {
        let mut registry = WAITERS.get().unwrap().lock().unwrap();
        let tasks = registry.get_mut(&self.data).unwrap();
        let entry = tasks.get_mut(&self.id).unwrap();
        entry.waiters -= 1;
        if entry.waiters == 0 {
            tasks.remove(&self.id);
        }
        if tasks.is_empty() {
            registry.remove(&self.data);
        }
    }
}

fn notify_watchers(data: &Path, id: &str) {
    let Some(registry) = WAITERS.get() else {
        return;
    };
    let registry = registry.lock().unwrap();
    if let Some(entry) = registry.get(data).and_then(|tasks| tasks.get(id)) {
        entry.sender.send_replace(());
    }
}
