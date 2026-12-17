use std::collections::HashSet;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

const DAY_MS: u64 = 24 * 3600 * 1000;
const OUTBOX_TTL_MS: u64 = 7 * DAY_MS;
const CHAT_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;
const SPAWN_STDERR_TTL_MS: u64 = DAY_MS;
const RUNTIME_BATCH_MIN: usize = 8;
/// 后台 lane 的会话线（bg-<job>）一个 job 一条，job 结束后没人再读它；
/// 检查点按天回收，避免按 job 数无限累积。
const LANE_CHECKPOINT_TTL_MS: u64 = DAY_MS;

#[derive(Default)]
pub(super) struct Summary {
    pub runtime_dead: usize,
    pub spawn_stderr: usize,
    pub outbox: usize,
    pub outbox_lock: usize,
    pub rotated_logs: usize,
    pub chat_truncated: usize,
    pub jobs_pruned_lines: usize,
    pub task_cleaned: usize,
    pub events_migrated: usize,
    pub events_reclaimed: usize,
    pub legacy_files: usize,
    pub lane_checkpoints: usize,
}

impl Summary {
    pub(super) fn changed(&self) -> bool {
        self.runtime_dead
            + self.spawn_stderr
            + self.outbox
            + self.outbox_lock
            + self.rotated_logs
            + self.chat_truncated
            + self.jobs_pruned_lines
            + self.task_cleaned
            + self.events_migrated
            + self.events_reclaimed
            + self.legacy_files
            + self.lane_checkpoints
            > 0
    }

    pub(super) fn describe(&self) -> String {
        format!(
            "runtime={} spawn={} outbox={} lock={} rotate={} chat={} jobs={} task={} event-move={} event-reclaim={} legacy={} lane={}",
            self.runtime_dead,
            self.spawn_stderr,
            self.outbox,
            self.outbox_lock,
            self.rotated_logs,
            self.chat_truncated,
            self.jobs_pruned_lines,
            self.task_cleaned,
            self.events_migrated,
            self.events_reclaimed,
            self.legacy_files,
            self.lane_checkpoints
        )
    }
}

#[derive(Deserialize)]
struct OutboxRecord {
    #[serde(default)]
    state: String,
    #[serde(default)]
    updated_ms: u64,
}

const LAST_RUN_FILE: &str = "log/prune-ms";

/// 上次清理时间，跨进程保留；没有或损坏时按未清理处理。
pub(super) fn last_run_ms(data: &Path) -> i64 {
    std::fs::read_to_string(data.join(LAST_RUN_FILE))
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

pub(super) fn mark_run(data: &Path, now_ms: i64) {
    let path = data.join(LAST_RUN_FILE);
    let tmp = data.join("log/prune-ms.tmp");
    if std::fs::write(&tmp, format!("{now_ms}\n")).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

pub(super) fn run(data: &Path, now_ms: u64) -> Result<Summary, String> {
    let mut summary = Summary::default();
    summary.runtime_dead += cleanup_runtime(data);
    summary.spawn_stderr += cleanup_spawn_stderr(data, now_ms);
    let (outbox, locks) = cleanup_outbox(data, now_ms);
    summary.outbox += outbox;
    summary.outbox_lock += locks;
    for dir in [data.to_path_buf(), data.join("log/service")] {
        summary.rotated_logs += rotate_file(&dir, "error.log");
        summary.rotated_logs += rotate_file(&dir, "reload.log");
    }
    summary.chat_truncated += truncate_chat(data)?;
    // Retention depends on persisted card IDs, not the projected task status.
    // Share the same card selection across both cleanup passes.
    let (task_ids, job_ids) = crate::ledger::task::retention_ids(data);
    summary.jobs_pruned_lines += prune_jobs(data, job_ids.clone())?;
    summary.task_cleaned += cleanup_task_artifacts(data, &task_ids);
    let (migrated, reclaimed) = cleanup_tool_events(data, now_ms, &job_ids, &task_ids);
    summary.events_migrated += migrated;
    summary.events_reclaimed += reclaimed;
    summary.lane_checkpoints += cleanup_lane_checkpoints(data, now_ms);
    summary.legacy_files += cleanup_legacy_files(data);
    Ok(summary)
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
}

fn cleanup_runtime(data: &Path) -> usize {
    let dir = data.join("runtime");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    let mut registrations = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(pid_from_name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(pid) = value
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid == pid_from_name)
        else {
            continue;
        };
        let started_at = value
            .get("started_at")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim();
        registrations.push((path, pid, started_at.to_owned()));
    }
    // A full process scan costs more than a couple of targeted probes.
    let starts = if registrations.len() >= RUNTIME_BATCH_MIN {
        match crate::device_state::process_starts() {
            Ok(processes) => Some(processes),
            Err(error) => {
                crate::log_err(data, &format!("跳过运行状态清理：{error}"));
                return 0;
            }
        }
    } else {
        None
    };
    for (path, pid, started_at) in registrations {
        let dead = if let Some(processes) = &starts {
            processes.get(&pid).is_none_or(|actual| {
                !actual.is_empty() && !started_at.is_empty() && actual != &started_at
            })
        } else {
            !crate::device_state::process_start(pid)
                .is_ok_and(|actual| started_at.is_empty() || actual == started_at)
        };
        if dead && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn cleanup_spawn_stderr(data: &Path, now_ms: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(data) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("hub-spawn-") || !name.ends_with(".stderr") {
            continue;
        }
        let age_ms =
            modified_ms(&path).map_or(u64::MAX, |modified| now_ms.saturating_sub(modified));
        if age_ms < SPAWN_STDERR_TTL_MS {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn cleanup_outbox(data: &Path, now_ms: u64) -> (usize, usize) {
    let outbox = crate::notify::outbox(data);
    let Ok(entries) = std::fs::read_dir(&outbox) else {
        return (0, 0);
    };
    let mut removed_json = 0usize;
    let mut removed_lock = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default();
        if ext == "lock" {
            let empty = std::fs::metadata(&path)
                .map(|meta| meta.len() == 0)
                .unwrap_or(false);
            if empty && std::fs::remove_file(&path).is_ok() {
                removed_lock += 1;
            }
            continue;
        }
        if ext != "json" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(delivery) = serde_json::from_str::<OutboxRecord>(&text) else {
            continue;
        };
        let terminal = matches!(delivery.state.as_str(), "delivered" | "failed");
        if !terminal {
            continue;
        }
        let updated_ms = if delivery.updated_ms > 0 {
            delivery.updated_ms
        } else {
            modified_ms(&path).unwrap_or(now_ms)
        };
        if now_ms.saturating_sub(updated_ms) < OUTBOX_TTL_MS {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed_json += 1;
        }
        let lock = path.with_extension("lock");
        if lock.exists() && std::fs::remove_file(lock).is_ok() {
            removed_lock += 1;
        }
    }
    (removed_json, removed_lock)
}

fn rotate_file(data: &Path, name: &str) -> usize {
    let path = data.join(name);
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return 0;
    };
    if !meta.is_file() || meta.len() <= LOG_ROTATE_BYTES {
        return 0;
    }
    let one = data.join(format!("{name}.1"));
    let two = data.join(format!("{name}.2"));
    let _ = std::fs::remove_file(&two);
    if one.exists() {
        let _ = std::fs::rename(&one, &two);
    }
    if std::fs::rename(&path, &one).is_ok() && std::fs::write(&path, b"").is_ok() {
        1
    } else {
        0
    }
}

fn truncate_chat(data: &Path) -> Result<usize, String> {
    let path = data.join(crate::agent::archive::CHAT_LOG_PATH);
    let Ok(meta) = std::fs::metadata(&path) else {
        return Ok(0);
    };
    if meta.len() <= CHAT_MAX_BYTES {
        return Ok(0);
    }
    let read_error = |error| format!("读取 log/chat 失败：{error}");
    let mut file = std::fs::File::open(&path).map_err(read_error)?;
    let len = file.metadata().map_err(read_error)?.len();
    if len <= CHAT_MAX_BYTES {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(len - CHAT_MAX_BYTES))
        .map_err(read_error)?;
    let keep = CHAT_MAX_BYTES as usize;
    let mut bytes = Vec::with_capacity(keep);
    file.read_to_end(&mut bytes).map_err(read_error)?;
    if bytes.len() < keep {
        return Ok(0);
    }
    let mut start = bytes.len().saturating_sub(keep);
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    if let Some(pos) = bytes[start..].iter().position(|byte| *byte == b'\n') {
        start += pos.saturating_add(1);
    }
    std::fs::write(&path, &bytes[start..])
        .map_err(|error| format!("写回 log/chat 失败：{error}"))?;
    Ok(1)
}

fn include_queued_job_ids(data: &Path, ids: &mut HashSet<String>) {
    let queue_path = data.join("log/queue.json");
    if let Ok(text) = std::fs::read_to_string(queue_path) {
        if let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&text) {
            for value in values {
                if let Some(id) = value.get("id").and_then(serde_json::Value::as_str) {
                    ids.insert(id.to_string());
                }
            }
        }
    }
}

/// 按保留集裁剪 `log/jobs`。身份是执行历史而非活跃索引：保留集来自仍在原处的卡片
/// 快照（含软删除、自动收口，见 `ledger::task::retention_ids`），外加排队中的 job。
/// 只有归档清理把文件搬走并校验摘录后，对应行才离开保留集、在此被回收。
fn prune_jobs(data: &Path, mut keep_ids: HashSet<String>) -> Result<usize, String> {
    let path = data.join("log/jobs");
    if !path.is_file() {
        return Ok(0);
    }
    include_queued_job_ids(data, &mut keep_ids);
    if keep_ids.is_empty() {
        return Ok(0);
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            crate::log_err(
                data,
                &format!("跳过任务日志清理：读取 log/jobs 失败：{error}"),
            );
            return Ok(0);
        }
    };
    let Some(text) = crate::agent::archive::job_log_utf8(&bytes) else {
        crate::log_err(data, "跳过任务日志清理：log/jobs 不是有效的 UTF-8");
        return Ok(0);
    };
    let mut removed = 0usize;
    let mut kept = Vec::new();
    for line in text.lines() {
        if let Some(id) = crate::agent::archive::job_log_id(line) {
            if keep_ids.contains(id) {
                kept.push(line);
            } else {
                removed += 1;
            }
        } else {
            kept.push(line);
        }
    }
    if removed == 0 {
        return Ok(0);
    }
    let write_error = |error| format!("写回 log/jobs 失败：{error}");
    let file = std::fs::File::create(path).map_err(write_error)?;
    let mut out = BufWriter::with_capacity(64 * 1024, file);
    // The old join wrote no bytes when a single empty line survived.
    if kept.as_slice() != [""] {
        for line in kept {
            out.write_all(line.as_bytes()).map_err(write_error)?;
            out.write_all(b"\n").map_err(write_error)?;
        }
    }
    out.flush().map_err(write_error)?;
    Ok(removed)
}

fn cleanup_task_artifacts(data: &Path, active: &HashSet<String>) -> usize {
    let dir = data.join("log/task");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !(name.ends_with(".log") || name.ends_with(".filing.jsonl") || name.ends_with(".lock")) {
            continue;
        }
        let task_id = name
            .strip_suffix(".filing.jsonl")
            .or_else(|| name.strip_suffix(".log"))
            .or_else(|| name.strip_suffix(".lock"))
            .unwrap_or_default();
        if task_id.is_empty() || active.contains(task_id) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    // 事件侧车跟着卡片走：log/jobs 是执行历史，只要快照仍在原处（含软删除、自动收口）
    // 就保留；只有归档搬走（archive_moved，摘录已校验）后才回收。
    // 新布局 sidecar/ 与旧平铺位置都要扫。
    for sidecar_dir in [dir.join("event").join("sidecar"), dir.join("event")] {
        if let Ok(entries) = std::fs::read_dir(&sidecar_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(task_id) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".json"))
                else {
                    continue;
                };
                if task_id.is_empty() || active.contains(task_id) {
                    continue;
                }
                if std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// 事件目录按类型分家：`event/tool/<job>.jsonl` 与 `event/sidecar/<id>.json`。
/// 只搬不删；读路径兼容旧平铺位置，写路径也会自行搬迁，这里负责存量。
pub(super) fn migrate_event_layout(data: &Path) -> usize {
    let event = data.join("log/task/event");
    let Ok(entries) = std::fs::read_dir(&event) else {
        return 0;
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let ok = if let Some(id) = name.strip_suffix(".json") {
            crate::ledger::task::safe(id)
                && crate::ledger::task::migrate_legacy_sidecar(data, id).unwrap_or(false)
        } else if let Some(job) = name.strip_suffix(".jsonl") {
            crate::ledger::task::safe(job)
                && crate::ledger::task::migrate_legacy_tool_event(data, job).unwrap_or(false)
        } else {
            false
        };
        if ok {
            moved += 1;
        }
    }
    moved
}

/// 回收一条无引用工具事件前留下的证据：逐项引用核对结果 + 内容指纹。
#[derive(Serialize)]
struct ReclaimEvidence {
    job_id: String,
    /// 相对 data 的路径。
    path: String,
    bytes: u64,
    sha256: String,
    /// 文件首行里的 job_id，与存储键交叉核对；None = 空文件或首行不可解析。
    first_line_job_id: Option<String>,
    in_retention: bool,
    in_queue: bool,
    in_job_log: bool,
    /// 归属卡号；None = 无归属索引。回收时归属卡必不在活跃卡集。
    owner: Option<String>,
    deleted: bool,
}

fn jsonl_files(dir: &Path) -> Vec<(std::path::PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let job = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
            .filter(|job| crate::ledger::task::safe(job))
            .map(str::to_owned);
        if let Some(job) = job {
            out.push((path, job));
        }
    }
    out
}

/// 回收无活跃引用的工具事件 `.jsonl`（旧平铺 + `tool/` 都扫）。
///
/// 引用判定不靠文件名猜：文件名只是存储键（job 号），逐项核对
/// ① 留存卡 job 集（含未结案卡）② 排队 job ③ 清理后 log/jobs 仍存在的行
/// ④ job→task 归属索引指向活跃卡，并用文件首行 job_id 交叉验证。
/// 任一引用成立或首行与存储键不符就保留（后者只搬迁不回收）。
/// 回收前后数量与逐文件证据追加到 `log/event-reclaim.jsonl`，可回读。
fn cleanup_tool_events(
    data: &Path,
    now_ms: u64,
    keep_jobs: &HashSet<String>,
    active_tasks: &HashSet<String>,
) -> (usize, usize) {
    use crate::ledger::task;
    let mut queued = HashSet::new();
    include_queued_job_ids(data, &mut queued);
    let mut job_log = HashSet::new();
    if let Ok(bytes) = std::fs::read(data.join("log/jobs")) {
        if let Some(text) = crate::agent::archive::job_log_utf8(&bytes) {
            for line in text.lines() {
                if let Some(id) = crate::agent::archive::job_log_id(line) {
                    job_log.insert(id.to_string());
                }
            }
        }
    }
    let flat = data.join("log/task/event");
    let mut candidates = jsonl_files(&flat);
    candidates.extend(jsonl_files(&task::tool_event_dir(data)));
    candidates.extend(jsonl_files(&task::turn_tool_event_dir(data)));
    let before = candidates.len();
    let mut migrated = 0;
    let mut reclaim: Vec<(std::path::PathBuf, ReclaimEvidence)> = Vec::new();
    for (path, job_id) in &candidates {
        let first_line_job_id = std::fs::File::open(path).ok().and_then(|file| {
            use std::io::BufRead;
            let mut line = String::new();
            std::io::BufReader::new(file).read_line(&mut line).ok()?;
            serde_json::from_str::<serde_json::Value>(line.trim())
                .ok()?
                .get("job_id")?
                .as_str()
                .map(str::to_owned)
        });
        let owner = task::owner(data, job_id);
        let referenced = keep_jobs.contains(job_id)
            || queued.contains(job_id)
            || job_log.contains(job_id)
            || owner.as_deref().is_some_and(|card| active_tasks.contains(card));
        let mismatch = first_line_job_id
            .as_deref()
            .is_some_and(|first| first != job_id);
        if referenced || mismatch {
            if path.parent() == Some(flat.as_path())
                && task::migrate_legacy_tool_event(data, job_id).unwrap_or(false)
            {
                migrated += 1;
            }
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        reclaim.push((
            path.clone(),
            ReclaimEvidence {
                job_id: job_id.clone(),
                path: path
                    .strip_prefix(data)
                    .unwrap_or(path.as_path())
                    .to_string_lossy()
                    .into_owned(),
                bytes: bytes.len() as u64,
                sha256: crate::sha256_hex(&bytes),
                first_line_job_id,
                in_retention: false,
                in_queue: false,
                in_job_log: false,
                owner,
                deleted: false,
            },
        ));
    }
    let mut removed = 0;
    for (path, evidence) in &mut reclaim {
        if std::fs::remove_file(path).is_ok() {
            evidence.deleted = true;
            removed += 1;
        }
    }
    let after = jsonl_files(&flat).len()
        + jsonl_files(&task::tool_event_dir(data)).len()
        + jsonl_files(&task::turn_tool_event_dir(data)).len();
    if !reclaim.is_empty() {
        let receipt = serde_json::json!({
            "ts": now_ms,
            "before": before,
            "after": after,
            "migrated": migrated,
            "removed": removed,
            "entries": reclaim.iter().map(|(_, evidence)| evidence).collect::<Vec<_>>(),
        });
        let line = format!("{receipt}\n");
        let path = data.join("log/event-reclaim.jsonl");
        let write = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = write {
            // 回执写不进也要留证据：整条进错误日志，不静默。
            crate::log_err(data, &format!("事件回收回执写入失败：{error}；{line}"));
        }
    }
    (migrated, removed)
}

fn cleanup_lane_checkpoints(data: &Path, now_ms: u64) -> usize {
    let root = data.join("memory").join("checkpoints");
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // 只收后台 lane：bg-<job> 的线随 job 生灭。房间、私信、任务线的检查点必须保留，
        // 那是下一轮要接着用的上下文。
        if !name.starts_with("bg-") || !name.ends_with(".json") {
            continue;
        }
        let age_ms =
            modified_ms(&path).map_or(u64::MAX, |modified| now_ms.saturating_sub(modified));
        if age_ms < LANE_CHECKPOINT_TTL_MS {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn cleanup_legacy_files(data: &Path) -> usize {
    let restart = data.join("hub.restart.log");
    usize::from(restart.exists() && std::fs::remove_file(restart).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::task::{self, TaskRecord, TaskStatus, AUTO_ARCHIVED};
    use std::fs;

    #[test]
    fn job_pruning_preserves_legacy_newline_normalization() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        let path = data.join("log/jobs");
        for (input, expected) in [
            ("\r\n1\told\tremove\r\n2\tlive\tkeep", "\n2\tlive\tkeep\n"),
            ("\r\n1\told\tremove\r\n", ""),
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(
                prune_jobs(&data, HashSet::from(["live".into()])).unwrap(),
                1
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn job_pruning_leaves_invalid_utf8_untouched() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        let path = data.join("log/jobs");
        let bytes = b"1\tstale\tremove only from valid logs\n2\tlive\tbroken \xff\n";
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            prune_jobs(&data, HashSet::from(["live".into()])).unwrap(),
            0
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn prune_run_timestamp_survives_restart() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        assert_eq!(last_run_ms(&data), 0);
        mark_run(&data, 1_234);
        assert_eq!(last_run_ms(&data), 1_234);
        fs::write(data.join(LAST_RUN_FILE), "broken").unwrap();
        assert_eq!(last_run_ms(&data), 0);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn chat_pruning_keeps_the_same_tail_at_a_split_unicode_boundary() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        let path = data.join("log/chat");
        let mut tail = "2\troom\towner\tkeep\n".repeat((CHAT_MAX_BYTES as usize - 3) / 18);
        tail.push_str(&"x".repeat(CHAT_MAX_BYTES as usize - 3 - tail.len()));
        let mut file = fs::File::create(&path).unwrap();
        file.seek(SeekFrom::Start(CHAT_MAX_BYTES)).unwrap();
        file.write_all("旧\n".as_bytes()).unwrap();
        file.write_all(tail.as_bytes()).unwrap();
        drop(file);

        assert_eq!(truncate_chat(&data).unwrap(), 1);
        assert_eq!(fs::read(&path).unwrap(), tail.as_bytes());
        assert_eq!(truncate_chat(&data).unwrap(), 0);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn job_pruning_requires_cards_or_queued_jobs() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        let path = data.join("log/jobs");
        let log = "1\told\tkeep without retention IDs\r\n2\tqueued\tkeep when queued";
        fs::write(&path, log).unwrap();

        assert_eq!(prune_jobs(&data, HashSet::new()).unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), log);

        fs::write(data.join("log/queue.json"), r#"[{"id":"queued"}]"#).unwrap();
        assert_eq!(prune_jobs(&data, HashSet::new()).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "2\tqueued\tkeep when queued\n"
        );
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn pruning_keeps_jobs_and_artifacts_for_cards_still_on_disk_and_queued_jobs() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        let task_dir = data.join("log/task");
        // log/jobs 是执行历史：软删除（deleted）与自动收口（closed）的卡快照仍在原处，
        // job 行与产物都保留；只有归档搬走（moved）的卡才回收。
        for (id, archived, deleted) in [
            ("live", "", false),
            ("closed", AUTO_ARCHIVED, false),
            ("moved", "archive/old", false),
            ("deleted", "", true),
        ] {
            task::save(
                &data,
                &TaskRecord {
                    id: id.into(),
                    archived: archived.into(),
                    deleted,
                    jobs: vec![format!("{id}-job")],
                    ..Default::default()
                },
            )
            .unwrap();
            fs::write(task_dir.join(format!("{id}.log")), "artifact").unwrap();
        }
        let jobs = data.join("log/jobs");
        fs::write(
            &jobs,
            "1\tlive-job\tkeep\n2\tclosed-job\tkeep\n3\tmoved-job\tdrop\n4\tdeleted-job\tkeep\n5\tqueued-job\tkeep\n6\tlive\tkeep root\n",
        )
        .unwrap();
        fs::write(data.join("log/queue.json"), r#"[{"id":"queued-job"}]"#).unwrap();

        let on_disk_ids = task::retention_ids(&data);
        crate::ledger::enable_cache(&data);
        assert_eq!(task::retention_ids(&data), on_disk_ids);
        let summary = run(&data, rumi_core::protocol::now_ms()).unwrap();

        assert_eq!(summary.jobs_pruned_lines, 1);
        assert_eq!(
            fs::read_to_string(jobs).unwrap(),
            "1\tlive-job\tkeep\n2\tclosed-job\tkeep\n4\tdeleted-job\tkeep\n5\tqueued-job\tkeep\n6\tlive\tkeep root\n"
        );
        for (id, kept) in [
            ("live", true),
            ("closed", true),
            ("moved", false),
            ("deleted", true),
        ] {
            assert_eq!(task_dir.join(format!("{id}.log")).exists(), kept, "{id}");
        }
        fs::remove_dir_all(&data).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn runtime_pruning_only_probes_process_registration_files() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        let runtime = data.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let pid = i32::MAX;
        let content = format!(r#"{{"pid":{pid}}}"#);
        let dead = runtime.join(format!("{pid}.json"));
        let unrelated = runtime.join("loop-checkpoint.json");
        let mismatched = runtime.join("123.json");
        for file in [&dead, &unrelated, &mismatched] {
            fs::write(file, &content).unwrap();
        }
        let pid = std::process::id();
        let live = runtime.join(format!("{pid}.json"));
        fs::write(&live, format!(r#"{{"pid":{pid}}}"#)).unwrap();
        assert_eq!(cleanup_runtime(&data), 1);
        assert!(!dead.exists() && unrelated.exists() && mismatched.exists() && live.exists());
        let start = crate::device_state::process_start(pid).unwrap();
        fs::write(
            &live,
            serde_json::json!({"pid": pid, "started_at": start}).to_string(),
        )
        .unwrap();
        assert_eq!(cleanup_runtime(&data), 0);
        for pid in ((i32::MAX - RUNTIME_BATCH_MIN as i32 + 1)..i32::MAX).rev() {
            fs::write(
                runtime.join(format!("{pid}.json")),
                format!(r#"{{"pid":{pid}}}"#),
            )
            .unwrap();
        }
        assert_eq!(cleanup_runtime(&data), RUNTIME_BATCH_MIN - 1);
        assert!(live.exists());
        fs::write(&live, format!(r#"{{"pid":{pid},"started_at":"stale"}}"#)).unwrap();
        assert_eq!(cleanup_runtime(&data), 1);
        assert!(!live.exists());
        fs::remove_dir_all(&data).unwrap();
    }

    fn write_tool_event(data: &Path, job: &str, first_line_job: &str) -> String {
        let content = format!(
            "{{\"job_id\":\"{first_line_job}\",\"action\":\"执行\",\"target\":\"t\",\"result\":\"完成\",\"ts\":1}}\n"
        );
        let path = task::legacy_tool_event_path(data, job);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &content).unwrap();
        content
    }

    #[test]
    fn startup_migration_splits_legacy_event_dir_by_type() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        let event = data.join("log/task/event");
        fs::create_dir_all(&event).unwrap();
        fs::write(event.join("job-a.jsonl"), "{\"job_id\":\"job-a\"}\n").unwrap();
        fs::write(event.join("card-b.json"), "[]").unwrap();
        fs::write(event.join("not-an-event.txt"), "x").unwrap();
        assert_eq!(migrate_event_layout(&data), 2);
        assert!(task::tool_event_path(&data, "job-a").exists());
        assert!(task::sidecar_dir(&data).join("card-b.json").exists());
        assert!(event.join("not-an-event.txt").exists());
        assert_eq!(migrate_event_layout(&data), 0);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn tool_event_reclaim_keeps_active_references_and_receipts_removals() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        // 归属索引指向活跃卡的 job：即使不在任何卡的 jobs 列表里也保留。
        // 先写索引再落卡，缓存初始化时一并载入。
        fs::create_dir_all(data.join("log/task/job")).unwrap();
        fs::write(data.join("log/task/job/job-owned"), "live-card").unwrap();
        fs::write(data.join("log/task/job/job-dead"), "dead-card").unwrap();
        for (id, job, status, deleted, archived) in [
            ("live-card", "job-live", TaskStatus::Running, false, ""),
            // 未结案卡（失败仍待处理）的事件不许收。
            ("failed-card", "job-failed", TaskStatus::Failed, false, ""),
            // 软删除但快照仍在原处：执行历史保留，事件不收（dead-card 已归档搬走才收）。
            ("soft-deleted-card", "job-soft", TaskStatus::Done, true, ""),
            // 已移档（archive_moved）的卡不再留存引用，即使已软删除也回收。
            ("dead-card", "job-dead", TaskStatus::Done, true, "archive/dead"),
            ("moved-card", "job-closed", TaskStatus::Done, false, "archive/old"),
        ] {
            let record = TaskRecord {
                id: id.into(),
                jobs: vec![job.into()],
                status,
                deleted,
                archived: archived.into(),
                ..Default::default()
            };
            task::save(&data, &record).unwrap();
        }
        let mut contents = std::collections::HashMap::new();
        for job in ["job-live", "job-dead", "job-closed", "job-orphan", "job-owned", "job-soft"] {
            contents.insert(job, write_tool_event(&data, job, job));
        }
        // 首行 job_id 与存储键不符：不猜，只搬迁不回收。
        contents.insert("job-mismatch", write_tool_event(&data, "job-mismatch", "other-job"));
        // 已在 tool/ 的未结案卡事件原地保留。
        let failed_path = task::tool_event_path(&data, "job-failed");
        fs::create_dir_all(failed_path.parent().unwrap()).unwrap();
        fs::write(&failed_path, "{\"job_id\":\"job-failed\"}\n").unwrap();

        let summary = run(&data, 1_000_000).unwrap();
        assert_eq!(summary.events_reclaimed, 3);
        assert_eq!(summary.events_migrated, 4);

        // 回执可回读：前后数量、逐文件指纹与引用核对结果。
        let receipt_text = fs::read_to_string(data.join("log/event-reclaim.jsonl")).unwrap();
        assert_eq!(receipt_text.lines().count(), 1);
        let receipt: serde_json::Value =
            serde_json::from_str(receipt_text.lines().last().unwrap()).unwrap();
        assert_eq!(receipt["before"], 8);
        assert_eq!(receipt["after"], 5);
        assert_eq!(receipt["removed"], 3);
        let entries = receipt["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for entry in entries {
            let job = entry["job_id"].as_str().unwrap();
            assert!(matches!(job, "job-dead" | "job-closed" | "job-orphan"));
            assert_eq!(entry["first_line_job_id"], job);
            assert_eq!(entry["in_retention"], false);
            assert_eq!(entry["in_queue"], false);
            assert_eq!(entry["in_job_log"], false);
            assert_eq!(entry["deleted"], true);
            assert_eq!(
                entry["sha256"].as_str().unwrap(),
                crate::sha256_hex(contents[job].as_bytes())
            );
            assert!(!data.join(entry["path"].as_str().unwrap()).exists());
        }
        let dead_entry = entries
            .iter()
            .find(|e| e["job_id"] == "job-dead")
            .unwrap();
        assert_eq!(dead_entry["owner"], "dead-card");
        // 活跃引用、软删除仍在原处的卡与首行不符的文件都还在，且已搬进 tool/。
        for job in ["job-live", "job-failed", "job-owned", "job-mismatch", "job-soft"] {
            assert!(task::tool_event_path(&data, job).exists(), "{job} 应保留");
            assert!(!task::legacy_tool_event_path(&data, job).exists());
        }
        // 第二轮无可回收：不再删、也不追加空回执。
        let summary = run(&data, 2_000_000).unwrap();
        assert_eq!(summary.events_reclaimed, 0);
        assert_eq!(
            fs::read_to_string(data.join("log/event-reclaim.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn tool_event_reclaim_honors_queue_and_job_log_references() {
        let data = std::env::temp_dir().join(format!("rumi-prune-{}", rumi_core::protocol::nid()));
        fs::create_dir_all(data.join("log")).unwrap();
        fs::write(data.join("log/queue.json"), r#"[{"id":"job-queued"}]"#).unwrap();
        fs::write(data.join("log/jobs"), "1\tjob-log\ta\tb\tdone\n").unwrap();
        for job in ["job-queued", "job-log", "job-free"] {
            write_tool_event(&data, job, job);
        }
        let (migrated, removed) =
            cleanup_tool_events(&data, 5, &HashSet::new(), &HashSet::new());
        assert_eq!(removed, 1);
        assert_eq!(migrated, 2);
        assert!(task::tool_event_path(&data, "job-queued").exists());
        assert!(task::tool_event_path(&data, "job-log").exists());
        assert!(!task::legacy_tool_event_path(&data, "job-free").exists());
        assert!(!task::tool_event_path(&data, "job-free").exists());
        fs::remove_dir_all(&data).unwrap();
    }
}

