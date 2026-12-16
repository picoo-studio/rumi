//! Task snapshots, indexes and sidecar persistence.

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
fn snapshot_lock(data: &Path, id: &str) -> std::io::Result<std::fs::File> {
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
        let incoming_links = std::mem::take(&mut rec.external_links);
        rec.external_links = previous.external_links;
        for link in incoming_links {
            maybe_push_external_link(&mut rec.external_links, link);
        }
    }
    save_locked(data, rec)
}

/// `save()` 的持锁内核。调用方必须已持有该卡的快照锁、并在同一把锁下读过当前快照，
/// 所以这里不再做旧快照合并。所有状态落盘都经这里校验不变量后写盘；
/// 不得在持有缓存锁或其他卡锁时进入，锁序见 `snapshot_lock` 注释。
fn save_locked(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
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

pub(crate) fn add_external_link(
    data: &Path,
    id: &str,
    link: rumi_core::protocol::TaskExternalLink,
) -> std::io::Result<rumi_core::protocol::TaskExternalLink> {
    let _lock = snapshot_lock(data, id)?;
    let mut rec = ledger::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    let link = maybe_push_external_link(&mut rec.external_links, link)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "任务链接缺少有效字段")
        })?
        .clone();
    save_locked(data, rec)?;
    Ok(link)
}

/// 笔记改名/合并后同步任务卡上的 `kind=note` 链接，免得旧名留在卡上变成死链。
///
/// 只换指向旧名的项：`ref` 保留原来的 `.md` 写法，`label` 里出现的旧名一并替换。
/// 返回被改动的卡片数；读不到或写不进的任务跳过，不打断改名本身。
pub(crate) fn rewrite_note_links(data: &Path, old: &str, new: &str) -> usize {
    if old == new || old.trim().is_empty() || new.trim().is_empty() {
        return 0;
    }
    let mut touched = 0;
    // 先无锁扫出候选，再逐卡持锁重读改写；一次只持一把卡锁，不拿旧快照覆盖并发更新。
    for candidate in all_disk(data) {
        let hits = |links: &[rumi_core::protocol::TaskExternalLink]| {
            links
                .iter()
                .any(|link| link.kind == "note" && note_stem(&link.r#ref) == old)
        };
        if !hits(&candidate.external_links) {
            continue;
        }
        let Ok(_lock) = snapshot_lock(data, &candidate.id) else {
            continue;
        };
        let Some(mut rec) =
            ledger::cache::fresh_record(data, &candidate.id).unwrap_or_else(|| load_disk(data, &candidate.id))
        else {
            continue;
        };
        let mut changed = false;
        for link in &mut rec.external_links {
            if link.kind != "note" || note_stem(&link.r#ref) != old {
                continue;
            }
            let with_md = link.r#ref.trim_end().ends_with(".md");
            link.r#ref = if with_md {
                format!("{new}.md")
            } else {
                new.to_string()
            };
            if link.label.contains(old) {
                link.label = link.label.replace(old, new);
            }
            changed = true;
        }
        if !changed {
            continue;
        }
        rec.updated_ms = rumi_core::protocol::now_ms();
        if save_locked(data, rec).is_ok() {
            touched += 1;
        }
    }
    touched
}

/// 单张任务卡落盘上限。超出后把最早的整条事件挪到侧车文件，卡本身降回上限内。
const CARD_LIMIT_BYTES: usize = 48 * 1024;
/// 窗口里至少留这么多条，避免一条超长事件把窗口清空、看不出最近在干什么。
const EVENTS_MIN_KEEP: usize = 3;

/// 事件侧车（卡内窗口移出的早期事件）按类型住在 `event/sidecar/`。
fn event_sidecar(data: &Path, id: &str) -> PathBuf {
    sidecar_dir(data).join(format!("{id}.json"))
}

pub(crate) fn sidecar_dir(data: &Path) -> PathBuf {
    dir(data).join("event").join("sidecar")
}

pub(crate) fn legacy_sidecar_path(data: &Path, id: &str) -> PathBuf {
    dir(data).join("event").join(format!("{id}.json"))
}

fn pretty_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec_pretty(value).map_or(0, |bytes| bytes.len())
}

/// 卡内窗口装满后，把最早的整条事件挪到侧车文件。
///
/// 只移动不删：`events_archived` 记已移出条数，`archived_events` 原样读回，
/// 展示层读的时候拼回去，看到的事件流和压缩前一致。
/// 侧车写失败就保持原样——宁可卡片大一点，也不能凭空少事件。
fn spill_events(data: &Path, rec: &mut TaskRecord) {
    if rec.events.len() <= EVENTS_MIN_KEEP {
        return;
    }
    let total = pretty_len(rec);
    if total <= CARD_LIMIT_BYTES {
        return;
    }
    // 单条事件的落盘宽度：事件在 pretty 里每行缩进两格。
    let widths: Vec<usize> = rec
        .events
        .iter()
        .map(|event| pretty_len(event) + 16)
        .collect();
    let events_bytes: usize = widths.iter().sum();
    let body = total.saturating_sub(events_bytes);
    let budget = CARD_LIMIT_BYTES.saturating_sub(body + 512);
    let mut size = 0usize;
    let mut start = rec.events.len();
    for index in (0..rec.events.len()).rev() {
        let keeps_enough = rec.events.len() - index <= EVENTS_MIN_KEEP;
        if size + widths[index] > budget && !keeps_enough {
            break;
        }
        size += widths[index];
        start = index;
    }
    if start == 0 {
        return;
    }
    let mut spilled: Vec<TaskStep> = rec.events[..start].to_vec();
    // 移出去的就不在卡里了，别让侧车留一条永远 running 的记录。
    for event in &mut spilled {
        if event.status == StepStatus::Running {
            event.status = StepStatus::Done;
            if event.ended_ms == 0 {
                event.ended_ms = event.started_ms;
            }
        }
    }
    let count = spilled.len() as u32;
    if write_sidecar(data, &rec.id, &spilled).is_err() {
        return;
    }
    rec.events.drain(..start);
    rec.events_archived = rec.events_archived.saturating_add(count);
}

fn parse_sidecar(path: &Path) -> Vec<TaskStep> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<TaskStep>>(&bytes).ok())
        .unwrap_or_default()
}

fn read_sidecar(data: &Path, id: &str) -> Vec<TaskStep> {
    let path = event_sidecar(data, id);
    if path.exists() {
        return parse_sidecar(&path);
    }
    parse_sidecar(&legacy_sidecar_path(data, id))
}

/// 旧平铺侧车搬进 `sidecar/`：目标不存在就原子改名；两者并存（混版窗口）
/// 就把旧内容并到新文件前面再移除旧文件。返回是否发生了搬迁。
pub(crate) fn migrate_legacy_sidecar(data: &Path, id: &str) -> std::io::Result<bool> {
    let legacy = legacy_sidecar_path(data, id);
    if !legacy.exists() {
        return Ok(false);
    }
    let path = event_sidecar(data, id);
    std::fs::create_dir_all(sidecar_dir(data))?;
    if !path.exists() {
        std::fs::rename(&legacy, &path)?;
        return Ok(true);
    }
    let mut merged = parse_sidecar(&legacy);
    merged.extend(parse_sidecar(&path));
    let bytes = serde_json::to_vec(&merged).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    if let Err(error) = std::fs::remove_file(&legacy) {
        crate::log_err(data, &format!("旧事件侧车移除失败 {id}: {error}"));
    }
    Ok(true)
}

fn write_sidecar(data: &Path, id: &str, fresh: &[TaskStep]) -> std::io::Result<()> {
    std::fs::create_dir_all(sidecar_dir(data))?;
    migrate_legacy_sidecar(data, id)?;
    let path = event_sidecar(data, id);
    let mut all = read_sidecar(data, id);
    all.extend(fresh.iter().cloned());
    let bytes = serde_json::to_vec(&all).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 侧车里已移出的早期事件（按原顺序），接在卡内窗口之前。
pub fn archived_events(data: &Path, id: &str) -> Vec<TaskStep> {
    if !safe(id) {
        return Vec::new();
    }
    read_sidecar(data, id)
}

fn note_stem(name: &str) -> &str {
    let trimmed = name.trim();
    trimmed.strip_suffix(".md").unwrap_or(trimmed)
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
    spill_events(data, &mut rec);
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
