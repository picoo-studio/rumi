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
        parse_saved(&bytes).ok_or_else(|| format!("解析任务 {id}：快照损坏或状态无法识别"))?;
    if record.id != id {
        return Err(format!("任务快照编号与 {id} 不一致"));
    }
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
    let previous =
        ledger::cache::fresh_record(data, &rec.id).unwrap_or_else(|| load_disk(data, &rec.id));
    if let Some(previous) = previous.as_ref() {
        // A stale hub snapshot must not undo a CLI correction or completed model filing.
        rec.filing = previous.filing.clone();
        rec.historical_fields = previous.historical_fields.clone();
        spill::merge_external_links(&mut rec, previous.external_links.clone());
    }
    save_with_previous(data, rec, previous)
}

/// `save()` 的持锁内核。调用方必须已持有该卡的快照锁、并在同一把锁下读过当前快照，
/// 所以这里不再做旧快照合并。所有状态落盘都经这里校验不变量后写盘；
/// 不得在持有缓存锁或其他卡锁时进入，锁序见 `snapshot_lock` 注释。
pub(super) fn save_locked(data: &Path, rec: TaskRecord) -> std::io::Result<()> {
    let previous =
        ledger::cache::fresh_record(data, &rec.id).unwrap_or_else(|| load_disk(data, &rec.id));
    save_with_previous(data, rec, previous)
}

fn save_with_previous(
    data: &Path,
    mut rec: TaskRecord,
    previous: Option<TaskRecord>,
) -> std::io::Result<()> {
    if rec.created_ms == 0 {
        // 旧卡/夹具可能没带创建时间；落盘前补齐，保证盘上必有创建时间。
        rec.created_ms = rec.updated_ms.max(rumi_core::protocol::now_ms());
    }
    check_invariants(&rec, previous.as_ref())?;
    save_snapshot(data, rec, previous)
}

/// 落盘前不变量，任一不满足即拒绝写入：返回 `InvalidInput` 结构化错误
/// （卡号＋违规点），由调用方记日志或透传，绝不静默改写数据凑通过。
/// 1. 卡号合法（存储键即卡号）；
/// 2. 创建时间非零（`save_locked` 已补齐，这里兜底）；
/// 3. `no_change` 步骤必须带依据充分的登记（理由＋依据均非空），与计划/回执
///    入口的降级口径一致，堵住绕过入口直接落盘的写路径；
/// 4. 状态迁移合法：终态 done 不可回退（仅追加要求可显式重开），新进入 done
///    必须 TODO 全了结或执行器结构化声明无事可做（`finalize_ready`）。
/// 三态取值由 `TaskStatus` 枚举本身保证（serde 读盘拒绝未知状态）；
/// 三态下 todo/doing/done 都可由已交付的 job 合法到达（失败回 todo、崩溃停 doing、
/// 收尾判 done），不再存在「已交付却声称未执行/计划」的矛盾组合。
fn check_invariants(rec: &TaskRecord, previous: Option<&TaskRecord>) -> std::io::Result<()> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    if !safe(&rec.id) {
        return Err(invalid(format!("任务卡缺少合法卡号：{:?}", rec.id)));
    }
    if rec.created_ms == 0 {
        return Err(invalid(format!("任务 {} 缺少创建时间", rec.id)));
    }
    if let Some(previous) = previous {
        if previous.status == TaskStatus::Done && rec.status != TaskStatus::Done {
            // 终态不可回退：只有追加新要求（requirement_updates 增长）才允许显式重开。
            let reopened = rec.status == TaskStatus::Todo
                && rec.requirement_updates.len() > previous.requirement_updates.len();
            if !reopened {
                return Err(invalid(format!(
                    "任务 {} 已结案（done），拒绝回退到 {}；请追加要求重开",
                    rec.id,
                    rec.status.as_str()
                )));
            }
        }
        if previous.status != TaskStatus::Done && rec.status == TaskStatus::Done {
            check_done_ready(rec, &invalid)?;
        }
    } else if rec.status == TaskStatus::Done {
        check_done_ready(rec, &invalid)?;
    }
    for step in &rec.steps {
        if step.status == StepStatus::NoChange
            && !step
                .no_change
                .as_ref()
                .is_some_and(NoChangeNote::is_substantiated)
        {
            return Err(invalid(format!(
                "任务 {} 第 {} 步声称 no_change 但缺少理由/依据登记，拒绝写入",
                rec.id, step.n
            )));
        }
    }
    Ok(())
}

/// 新进入 done 的前置：TODO 全了结，或执行器结构化声明本轮无事可做。
fn check_done_ready(
    rec: &TaskRecord,
    invalid: &impl Fn(String) -> std::io::Error,
) -> std::io::Result<()> {
    if !finalize_ready(rec) {
        return Err(invalid(format!(
            "任务 {} 置 done 但仍有未了结 TODO，且未声明无事可做，拒绝写入",
            rec.id
        )));
    }
    Ok(())
}

/// 从文件尾部按块倒扫，找到第一条 id 匹配的行即停：活跃卡的最新 job 行就在尾部，
/// 不必每次落卡都整读 `log/jobs`。按块做 UTF-8 校验，坏块退回逐行校验、坏行跳过；
/// 语义上只会比整文件校验更严（坏字节不再让整段检查失效），不会放过原本矛盾的快照。
/// 复用同一块缓冲（`read_to_end` 写入未初始化 spare capacity，不做整块 memset），
/// 全文件无命中时的开销接近一次顺序整读。
#[cfg(test)]
pub(crate) fn last_job_phase_scan(
    mut file: impl std::io::Read + std::io::Seek,
    job: &str,
    chunk: u64,
) -> Option<(String, String)> {
    let mut end = file.seek(std::io::SeekFrom::End(0)).ok()?;
    let chunk = chunk.max(1);
    let mut buf: Vec<u8> = Vec::with_capacity(chunk as usize);
    // carry 是上一块上方被截断的半行（到上一个 '\n' 为止），拼到本块前面补全。
    let mut carry: Vec<u8> = Vec::new();
    let parse_line = |text: &str| -> Option<(String, String)> {
        let text = text.strip_suffix('\r').unwrap_or(text);
        let (id, phase) = crate::agent::archive::job_log_id_and_phase(text)?;
        (id == job).then(|| (job.to_string(), phase.to_string()))
    };
    // 仅供坏块慢路径与 EOF 收尾半行使用；快路径的整块已校验，不再逐行重复校验。
    let match_line = |line: &[u8]| -> Option<(String, String)> {
        parse_line(std::str::from_utf8(line).ok()?)
    };
    while end > 0 {
        let start = end.saturating_sub(chunk);
        let len = (end - start) as usize;
        buf.clear();
        file.seek(std::io::SeekFrom::Start(start)).ok()?;
        // take + read_to_end：读进 spare capacity，避免 vec![0; len] 的整块清零。
        let mut take = std::io::Read::take(&mut file, len as u64);
        let read = std::io::Read::read_to_end(&mut take, &mut buf).ok()?;
        drop(take);
        if read != len {
            return None;
        }
        buf.extend_from_slice(&carry);
        // 首段（到第一个 '\n'）是本块下方被截断的半行，留到下一轮拼接；其余是
        // 完整行，转 &str 后用 lines()（memchr 快路径）倒序匹配，避免逐字节 split
        // 扫整块。carry 不含 '\n'，故第一个 '\n' 必落在本块读出的字节里。
        let full_start = match memchr::memchr(b'\n', &buf) {
            Some(p) => {
                carry.clear();
                carry.extend_from_slice(&buf[..p]);
                p + 1
            }
            None => {
                // 整块没有换行（超长行或收尾半行）：全部留到下一轮 / EOF 收尾。
                carry.clear();
                carry.extend_from_slice(&buf);
                end = start;
                continue;
            }
        };
        let full = &buf[full_start..];
        match crate::agent::archive::job_log_utf8(full) {
            Some(text) => {
                for line in text.lines().rev() {
                    if let Some(found) = parse_line(line) {
                        return Some(found);
                    }
                }
            }
            None => {
                // 块内有坏字节：逐行校验、坏行跳过（慢路径，仅坏块触发）。
                for piece in full.split(|&b| b == b'\n').rev() {
                    if let Some(found) = match_line(piece) {
                        return Some(found);
                    }
                }
            }
        }
        end = start;
    }
    match_line(&carry)
}

fn save_snapshot(
    data: &Path,
    mut rec: TaskRecord,
    previous: Option<TaskRecord>,
) -> std::io::Result<()> {
    migrate_legacy(&mut rec);
    let (prior_filing, prior_dispatch) = previous.map_or((None, None), |prior| {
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
    match parse_saved(&bytes) {
        Some(mut rec) => {
            ledger::step_summary::normalize_steps(&mut rec.steps);
            Some(rec)
        }
        None => {
            crate::log_err(data, &format!("任务记录损坏 {id}: 无法解析或状态无法识别"));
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

#[cfg(test)]
mod tests {
    use super::last_job_phase_scan;
    use std::io::Cursor;

    fn scan(text: &[u8], job: &str, chunk: u64) -> Option<(String, String)> {
        last_job_phase_scan(Cursor::new(text.to_vec()), job, chunk)
    }

    #[test]
    fn tail_scan_returns_latest_matching_line() {
        let log = b"1\tjob-a\ta\tb\tinflight\n2\tjob-b\ta\tb\tdone\n3\tjob-a\ta\tb\tdone\n";
        for chunk in [1, 3, 8, 64, 4096] {
            assert_eq!(
                scan(log, "job-a", chunk),
                Some(("job-a".into(), "done".into())),
                "chunk={chunk}"
            );
            assert_eq!(
                scan(log, "job-b", chunk),
                Some(("job-b".into(), "done".into())),
                "chunk={chunk}"
            );
            assert_eq!(scan(log, "job-absent", chunk), None, "chunk={chunk}");
        }
    }

    #[test]
    fn tail_scan_handles_eof_crlf_and_first_line_matches() {
        // 末行无换行、CRLF、首行才命中（倒扫整文件）都要与旧整读语义一致。
        assert_eq!(
            scan(b"1\tjob-a\ta\tb\tdone", "job-a", 4),
            Some(("job-a".into(), "done".into()))
        );
        assert_eq!(
            scan(b"1\tjob-a\ta\tb\tdone\r\n2\tjob-b\ta\tb\terror\r\n", "job-a", 4),
            Some(("job-a".into(), "done".into()))
        );
        assert_eq!(scan(b"", "job-a", 4), None);
        assert_eq!(scan(b"\n\n", "job-a", 4), None);
    }

    #[test]
    fn tail_scan_reassembles_multibyte_lines_split_across_chunks() {
        let log = "1\tjob-a\ta\tb\tdone\t中文结果\t其余\t\ttask\troom\t\n".as_bytes();
        for chunk in [1, 2, 3, 5, 7] {
            assert_eq!(
                scan(log, "job-a", chunk),
                Some(("job-a".into(), "done".into())),
                "chunk={chunk}"
            );
        }
    }

    #[test]
    fn tail_scan_skips_invalid_utf8_lines_without_losing_valid_matches() {
        // 坏字节行跳过；其下方（更新）的合法命中仍要找到——只会比整文件校验更严。
        let mut log = b"1\tjob-a\ta\tb\tdone\n".to_vec();
        log.extend_from_slice(b"2\tjob-b\ta\tb\t\xff\xfe\tbad\n");
        log.extend_from_slice(b"3\tjob-a\ta\tb\terror\n");
        assert_eq!(
            scan(&log, "job-a", 8),
            Some(("job-a".into(), "error".into()))
        );
        assert_eq!(scan(&log, "job-b", 8), None);
    }
}
