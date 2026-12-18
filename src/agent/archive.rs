//! 留档。追加写，不重写整文件，不走 JSON。
//! 对话在 log/chat，一行一条。执行全文在 log/t/<毫秒时间戳>-<id>。
//! 派发在 log/jobs，一行一条快照。log/jobs 是执行历史而非活跃索引：快照仍在原处的卡
//! （含软删除、自动收口）其行由 prune 保留，只有归档搬走并校验摘录后才回收。不改 log/chat，不改 hist.json。
//! 同一 id 复用首次时间戳和文件，index 只追加一次，历史重复行仍可读。
//! 不归档流式 *_delta；prompt 事件只留哈希、字节数和头尾，全文留在 prompt 节。
//! 上一轮：读 log/index 尾巴，再打开那一个文件。不扫目录。
//!
//! 分节和截断在 src/agent/prompt.rs。整份 log/chat 不进提示。

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rumi_core::protocol::{now_ms, Hist, Phase, Scope};

pub(crate) const CHAT_LOG_PATH: &str = "log/chat";

pub struct Rec {
    file: Mutex<BufWriter<File>>,
    headed: AtomicBool,
    n: AtomicUsize,
    turn_path: PathBuf,
    /// 大输出落盘目录 `log/out` 与本轮 id。
    out_dir: std::path::PathBuf,
    id: String,
    spills: AtomicUsize,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

/// 单条输出超过这么多字节就整段落盘，日志/上下文只留头尾。
pub const SPILL_BYTES: usize = 256 * 1024;
const SPILL_KEEP: usize = 2048;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct TurnLogCap {
    pub active_max_bytes: u64,
    pub archive_max_bytes: u64,
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 超阈值：完整写到 `out_dir/<id>-<n>.txt`，返回头尾摘要 + 路径提示（提示在中间，尾部原样保留）。
/// 未超阈值或写盘失败：原样返回，不丢信息。
fn spill(out_dir: &Path, id: &str, n: usize, text: String) -> String {
    if !safe_id(id) {
        return text;
    }
    let path = out_dir.join(format!("{id}-{n}.txt"));
    if std::fs::create_dir_all(out_dir)
        .and_then(|_| std::fs::write(&path, &text))
        .is_err()
    {
        return text;
    }
    let head = &text[..floor_char(&text, SPILL_KEEP)];
    let tail = &text[floor_char(&text, text.len() - SPILL_KEEP)..];
    format!(
        "{head}\n…（省略 {} 字节）完整输出已存 {}，用 grep/head/tail 取需要的部分…\n{tail}",
        text.len() - head.len() - tail.len(),
        path.display()
    )
}

impl Drop for Rec {
    fn drop(&mut self) {
        if let Ok(mut w) = self.file.lock() {
            let _ = w.flush();
        }
    }
}

impl Rec {
    pub fn turn_path(&self) -> &Path {
        &self.turn_path
    }

    fn relay(&self, text: String) {
        if let Some(relay) = &self.relay {
            let _ = relay.send(text);
        }
    }

    pub fn append_raw(&self, text: &str) {
        let mut w = self.file.lock().unwrap();
        let _ = w.write_all(text.as_bytes());
        let _ = w.flush();
    }

    pub fn section(&self, name: &str, body: &str) {
        let mut section = String::new();
        section.push_str("\n--- ");
        section.push_str(name);
        section.push('\n');
        section.push_str(body);
        if !body.ends_with('\n') {
            section.push('\n');
        }
        let mut w = self.file.lock().unwrap();
        self.headed.store(false, Ordering::Relaxed);
        let _ = w.write_all(section.as_bytes());
        let _ = w.flush();
        self.relay(section);
    }

    /// 大段文本落盘，返回摘要；小的原样。
    pub fn spill_text(&self, text: String) -> String {
        if text.len() <= SPILL_BYTES {
            return text;
        }
        let n = self.spills.fetch_add(1, Ordering::Relaxed) + 1;
        spill(&self.out_dir, &self.id, n, text)
    }

    pub fn event(&self, event: &serde_json::Value) {
        let kind = event
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if kind.ends_with("_delta") {
            return;
        }
        let line = event.to_string();
        let line = if matches!(
            kind,
            "hook.start"
                | "user.message"
                | "system.message"
                | "model.message"
                | "messages_snapshot"
        ) || kind.ends_with(".messages_snapshot")
        {
            let head_end = floor_char(&line, line.len().min(SPILL_KEEP));
            let tail_start = floor_char(&line, line.len().saturating_sub(SPILL_KEEP)).max(head_end);
            serde_json::json!({
                "type": kind,
                "rumi_prompt": {
                    "sha256": crate::sha256_hex(line.as_bytes()),
                    "bytes": line.len(),
                    "head": &line[..head_end],
                    "tail": &line[tail_start..],
                }
            })
            .to_string()
        } else if line.len() > SPILL_BYTES {
            serde_json::json!({"type": kind, "rumi_spilled": self.spill_text(line)}).to_string()
        } else {
            line
        };
        let mut relayed = String::new();
        let mut w = self.file.lock().unwrap();
        if !self.headed.swap(true, Ordering::Relaxed) {
            let _ = w.write_all(b"\n--- events\n");
            relayed.push_str("\n--- events\n");
        }
        let _ = w.write_all(line.as_bytes());
        let _ = w.write_all(b"\n");
        relayed.push_str(&line);
        relayed.push('\n');
        if self.n.fetch_add(1, Ordering::Relaxed) % 32 == 31 {
            let _ = w.flush();
        }
        self.relay(relayed);
    }
}

pub fn open_turn(dir: &Path, id: &str, asker: &str, text: &str) -> Option<Arc<Rec>> {
    open_turn_with_relay(dir, id, asker, text, None)
}

pub fn open_turn_with_relay(
    dir: &Path,
    id: &str,
    asker: &str,
    text: &str,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> Option<Arc<Rec>> {
    if !safe_id(id) {
        return None;
    }
    let root = dir.join("log");
    let tdir = root.join("t");
    std::fs::create_dir_all(&tdir).ok()?;
    let _g = index_mu().lock().unwrap();
    let index_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join("index.lock"))
        .ok()?;
    index_lock.lock().ok()?;
    let existing_ts = turn_ts_cache_lookup(dir, id).ok()?;
    let ts = existing_ts.unwrap_or_else(rumi_core::protocol::now_ms);
    let legacy = tdir.join(id);
    let path = if legacy.try_exists().ok()? {
        legacy
    } else {
        tdir.join(turn_name(ts, id))
    };
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let fresh = file.metadata().map(|m| m.len() == 0).unwrap_or(true);
    let line = one_line(text);
    let mut w = BufWriter::new(file);
    if fresh {
        let header = format!("{} {id} {asker} {line}\n", rumi_core::protocol::stamp());
        let _ = w.write_all(header.as_bytes());
        let _ = w.flush();
    }
    if existing_ts.is_none() {
        append_index(dir, &format!("{ts} {id} {asker} {line}\n")).ok()?;
        turn_ts_cache()
            .lock()
            .unwrap()
            .by_dir
            .entry(dir.to_path_buf())
            .or_default()
            .by_id
            .insert(id.to_string(), ts);
    }
    Some(Arc::new(Rec {
        file: Mutex::new(w),
        headed: AtomicBool::new(false),
        n: AtomicUsize::new(0),
        turn_path: path,
        out_dir: root.join("out"),
        id: id.to_string(),
        spills: AtomicUsize::new(0),
        relay,
    }))
}

/// Room and DM lines that survive the 80-entry window. One line, no rewrite.
pub fn keep(dir: &Path, item: &Hist) {
    let (ts, scope, from, text) = match item {
        Hist::Sys { text, ts, .. } => (*ts, "room", "sys", text.as_str()),
        Hist::TaskMerged {
            scope, text, ts, ..
        } => (*ts, scope_name(*scope), "sys", text.as_str()),
        Hist::Msg {
            scope,
            from,
            text,
            ts,
            ..
        } => (*ts, scope_name(*scope), from.as_str(), text.as_str()),
        Hist::Prog {
            phase,
            text,
            ts,
            runner,
            scope,
            ..
        } if matches!(phase, Phase::Done | Phase::Error) => {
            (*ts, scope_name(*scope), runner.as_str(), text.as_str())
        }
        _ => return,
    };
    append_chat(dir, ts, scope, from, text);
}

fn turn_name(ts: u64, id: &str) -> String {
    format!("{ts:020}-{id}")
}

pub(crate) fn append_job_submission(
    dir: &Path,
    ts: u64,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    parent: &str,
    kind: &str,
    scope: &str,
    submission_id: &str,
) -> std::io::Result<()> {
    if !safe_id(id) || phase.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "任务归档缺少有效的任务 ID 或状态",
        ));
    }
    let root = dir.join("log");
    std::fs::create_dir_all(&root)?;
    let mut line = String::new();
    line.push_str(&ts.to_string());
    line.push('\t');
    escape_into(&mut line, id);
    line.push('\t');
    escape_into(&mut line, from);
    line.push('\t');
    escape_into(&mut line, runner);
    line.push('\t');
    escape_into(&mut line, phase);
    line.push('\t');
    escape_into(&mut line, task);
    line.push('\t');
    escape_into(&mut line, result);
    if !parent.is_empty() || !kind.is_empty() || !scope.is_empty() || !submission_id.is_empty() {
        line.push('\t');
        escape_into(&mut line, parent);
    }
    if !kind.is_empty() || !scope.is_empty() || !submission_id.is_empty() {
        line.push('\t');
        escape_into(&mut line, kind);
        line.push('\t');
        escape_into(&mut line, scope);
    }
    if !submission_id.is_empty() {
        line.push('\t');
        escape_into(&mut line, submission_id);
    }
    line.push('\n');
    let mut stores = jobs_mu().lock().unwrap();
    let path = root.join("jobs");
    let mut write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        file.lock()?;
        let metadata = file.metadata()?;
        let version = (metadata.len(), metadata.modified().ok());
        let stale = stores
            .get(&path)
            .is_none_or(|store| store.version != version);
        if stale {
            stores.remove(&path);
        }
        // Only an inflight append needs earlier rows for duplicate detection.
        // A read-side cache entry carries no `latest`, so build it on first need.
        if phase == "inflight"
            && stores.get(&path).is_none_or(|store| store.latest.is_none())
        {
            let mut latest = HashMap::new();
            for raw in BufReader::new(&file).split(b'\n') {
                let raw = raw?;
                if let Some(row) =
                    parse_job_line(String::from_utf8_lossy(&raw).trim_end_matches('\r'))
                {
                    latest.insert(row.id.clone(), row);
                }
            }
            fresh_job_store(&mut stores, &path, version).latest = Some(latest);
        }
        let cached = stores.get_mut(&path).map(|store| {
            let row = parse_job_line(line.trim_end_matches('\n')).unwrap();
            (store, row)
        });
        if phase == "inflight"
            && cached.as_ref().is_some_and(|(store, row)| {
                store
                    .latest
                    .as_ref()
                    .is_some_and(|latest| latest.get(id) == Some(row))
            })
        {
            return Ok(());
        }
        file.write_all(line.as_bytes())?;
        file.flush()?;
        if let Some((store, row)) = cached {
            let metadata = file.metadata()?;
            store.version = (metadata.len(), metadata.modified().ok());
            // Read caches stay valid only if the file grew by exactly this line
            // onto a line boundary; an external writer racing the append or a
            // missing trailing newline (lines would merge) invalidates them.
            let indexed = store.rows.is_some() || store.offsets.is_some();
            let mut clean = metadata.len() == version.0 + line.len() as u64;
            if clean && indexed && version.0 > 0 {
                let mut byte = [0u8; 1];
                clean = file.seek(SeekFrom::Start(version.0 - 1)).is_ok()
                    && file.read_exact(&mut byte).is_ok()
                    && byte[0] == b'\n';
            }
            if clean {
                if let Some(offsets) = &mut store.offsets {
                    offsets.entry(row.id.clone()).or_default().push(version.0);
                }
                if let Some(rows) = &mut store.rows {
                    rows.push(row.clone());
                }
            } else if indexed {
                store.rows = None;
                store.offsets = None;
            }
            if let Some(latest) = &mut store.latest {
                latest.insert(id.into(), row);
            }
        }
        Ok(())
    };
    write()
}

/// 读 `log/jobs`。缺文件或坏行跳过，不改别的文件。
/// 按 `(文件长度, mtime)` 版本缓存读侧索引（与 inflight 查重同一套判据）：
/// 全量路径缓存解析后的行；ids 路径缓存 id→行首字节偏移，命中时只读目标行。
/// 冷读仍顺读一次建索引；外部改写使版本失配、缓存作废重建。
pub(crate) fn read_job_lines(dir: &Path, ids: Option<&HashSet<&str>>) -> Vec<JobLine> {
    let mut stores = jobs_mu().lock().unwrap();
    let path = dir.join("log/jobs");
    let result = (|| -> std::io::Result<Vec<JobLine>> {
        let mut file = File::open(&path)?;
        let version = job_file_version(&file)?;
        if let Some(store) = stores.get(&path).filter(|store| store.version == version) {
            match ids {
                Some(ids) => {
                    if let Some(offsets) = &store.offsets {
                        return read_job_lines_at_offsets(&mut file, offsets, ids);
                    }
                    if let Some(rows) = &store.rows {
                        return Ok(rows
                            .iter()
                            .filter(|row| ids.contains(row.id.as_str()))
                            .cloned()
                            .collect());
                    }
                }
                None => {
                    if let Some(rows) = &store.rows {
                        return Ok(rows.clone());
                    }
                }
            }
        }
        if let Some(ids) = ids {
            let (rows, offsets) = scan_job_offsets(BufReader::new(&mut file), ids)?;
            if job_file_version(&file)? == version {
                fresh_job_store(&mut stores, &path, version).offsets = Some(offsets);
            }
            Ok(rows)
        } else {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let rows: Vec<JobLine> = String::from_utf8_lossy(&bytes)
                .lines()
                .filter_map(parse_job_line)
                .collect();
            if job_file_version(&file)? == version {
                fresh_job_store(&mut stores, &path, version).rows = Some(rows.clone());
            }
            Ok(rows)
        }
    })();
    match result {
        Ok(rows) => rows,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            crate::log_err(
                dir,
                &format!("读取执行归档失败 {}：{error}", path.display()),
            );
            Vec::new()
        }
    }
}

fn job_file_version(file: &File) -> std::io::Result<(u64, Option<std::time::SystemTime>)> {
    let metadata = file.metadata()?;
    Ok((metadata.len(), metadata.modified().ok()))
}

/// 取（或按当前版本重建）该文件的缓存槽；版本失配时整槽作废，不留旧索引。
fn fresh_job_store<'a>(
    stores: &'a mut HashMap<PathBuf, JobSnapshots>,
    path: &Path,
    version: (u64, Option<std::time::SystemTime>),
) -> &'a mut JobSnapshots {
    let empty = || JobSnapshots {
        version,
        latest: None,
        rows: None,
        offsets: None,
    };
    let store = stores.entry(path.to_path_buf()).or_insert_with(empty);
    if store.version != version {
        *store = empty();
    }
    store
}

/// 冷读 ids 路径：与旧顺读逐行同语义（lossy、首行、转义 id 解码后比对），
/// 顺带记下每个 id 的行首字节偏移供热读直达。不可解析但 id 命中的行同样记偏移，
/// 热读重解析仍得 None，输出不变。
fn scan_job_offsets(
    mut reader: impl BufRead,
    ids: &HashSet<&str>,
) -> std::io::Result<(Vec<JobLine>, HashMap<String, Vec<u64>>)> {
    let mut raw = Vec::new();
    let mut rows = Vec::new();
    let mut offsets: HashMap<String, Vec<u64>> = HashMap::new();
    let mut start = 0u64;
    loop {
        raw.clear();
        let n = reader.read_until(b'\n', &mut raw)?;
        if n == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&raw);
        if let Some(line) = text.lines().next() {
            if let Some(id) = job_log_id(line) {
                let key = if id.contains('\\') {
                    decode_log_field(id)
                } else {
                    id.to_owned()
                };
                if ids.contains(key.as_str()) {
                    rows.extend(parse_job_line(line));
                }
                offsets.entry(key).or_default().push(start);
            }
        }
        start += n as u64;
    }
    Ok((rows, offsets))
}

/// 热读 ids 路径：按偏移直达目标行，文件序输出，解析口径与顺读一致。
fn read_job_lines_at_offsets(
    file: &mut File,
    offsets: &HashMap<String, Vec<u64>>,
    ids: &HashSet<&str>,
) -> std::io::Result<Vec<JobLine>> {
    let mut wanted: Vec<u64> = ids
        .iter()
        .filter_map(|id| offsets.get(*id))
        .flatten()
        .copied()
        .collect();
    wanted.sort_unstable();
    let mut rows = Vec::new();
    let mut raw = Vec::new();
    for offset in wanted {
        file.seek(SeekFrom::Start(offset))?;
        raw.clear();
        BufReader::new(&mut *file).read_until(b'\n', &mut raw)?;
        let text = String::from_utf8_lossy(&raw);
        if let Some(line) = text.lines().next() {
            rows.extend(parse_job_line(line));
        }
    }
    Ok(rows)
}

/// 旧全量顺读实现（仅测试与基准对照用）。
#[cfg(test)]
pub(crate) fn read_job_lines_full_forward(dir: &Path) -> Vec<JobLine> {
    std::fs::read(dir.join("log/jobs"))
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .lines()
                .filter_map(parse_job_line)
                .collect()
        })
        .unwrap_or_default()
}

/// 旧 ids 过滤顺读实现（仅测试与基准对照用）。
#[cfg(test)]
pub(crate) fn read_job_lines_selected_forward(dir: &Path, ids: &HashSet<&str>) -> Vec<JobLine> {
    File::open(dir.join("log/jobs"))
        .and_then(|file| read_selected_job_lines(BufReader::new(file), ids))
        .unwrap_or_default()
}

#[cfg(test)]
fn read_selected_job_lines(
    mut reader: impl BufRead,
    ids: &HashSet<&str>,
) -> std::io::Result<Vec<JobLine>> {
    let mut raw = Vec::new();
    let mut rows = Vec::new();
    while reader.read_until(b'\n', &mut raw)? != 0 {
        let text = String::from_utf8_lossy(&raw);
        if let Some(line) = text.lines().next() {
            let selected = job_log_id(line).is_some_and(|id| {
                if id.contains('\\') {
                    ids.contains(decode_log_field(id).as_str())
                } else {
                    ids.contains(id)
                }
            });
            if selected {
                rows.extend(parse_job_line(line));
            }
        }
        raw.clear();
    }
    Ok(rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobLine {
    pub submission_id: String,
    pub ts: u64,
    pub id: String,
    pub from: String,
    pub runner: String,
    pub phase: String,
    pub task: String,
    pub result: String,
    pub parent: String,
    pub kind: String,
    pub scope: String,
}

struct JobSnapshots {
    version: (u64, Option<std::time::SystemTime>),
    /// inflight 查重用的每 id 最新行；None = 尚未构建（仅有读侧缓存）。
    latest: Option<HashMap<String, JobLine>>,
    /// 全量解析行（文件序），read_job_lines 无 ids 路径的缓存。
    rows: Option<Vec<JobLine>>,
    /// 解码后 id → 行首字节偏移（文件序），read_job_lines ids 路径的缓存。
    offsets: Option<HashMap<String, Vec<u64>>>,
}

fn jobs_mu() -> &'static Mutex<HashMap<PathBuf, JobSnapshots>> {
    static M: OnceLock<Mutex<HashMap<PathBuf, JobSnapshots>>> = OnceLock::new();
    M.get_or_init(Mutex::default)
}

pub(crate) fn job_log_utf8(raw: &[u8]) -> Option<&str> {
    // The SIMD loop is slower than std's validator without compiler optimization.
    if cfg!(debug_assertions) {
        std::str::from_utf8(raw).ok()
    } else {
        simdutf8::basic::from_utf8(raw).ok()
    }
}

pub(crate) fn parse_job_line(raw: &str) -> Option<JobLine> {
    let (fields, count) = job_fields::<12>(raw);
    if count < 7 || fields[1].is_empty() {
        return None;
    }
    let ts = fields[0].parse().ok()?;
    // Eleven columns can mean a compact row with a submission ID, or an older
    // row without one. Only the old writer put a numeric iteration in column nine.
    let kind_col = match count {
        10 => 8,
        11 if fields[8].parse::<u32>().is_err() => 8,
        _ => 9,
    };
    Some(JobLine {
        submission_id: decode_log_field(fields[kind_col + 2]),
        ts,
        id: decode_log_field(fields[1]),
        from: decode_log_field(fields[2]),
        runner: decode_log_field(fields[3]),
        phase: decode_log_field(fields[4]),
        task: decode_log_field(fields[5]),
        result: decode_log_field(fields[6]),
        parent: decode_log_field(fields[7]),
        kind: decode_log_field(fields[kind_col]),
        scope: decode_log_field(fields[kind_col + 1]),
    })
}

pub(crate) fn job_log_id(raw: &str) -> Option<&str> {
    let ([_, id], count) = job_fields::<2>(raw);
    (count == 2).then_some(id)
}

pub(crate) fn job_log_id_and_phase(raw: &str) -> Option<(&str, &str)> {
    let ([_, id, _, _, phase], count) = job_fields::<5>(raw);
    (count == 5).then_some((id, phase))
}

fn job_fields<const N: usize>(raw: &str) -> ([&str; N], usize) {
    let mut fields = [""; N];
    let (mut count, mut start) = (0, 0);
    for (tab, _) in raw.match_indices('\t') {
        let field = &raw[start..tab];
        // Legacy input can escape a literal tab as well as the writer's `\t`.
        let slashes = field
            .as_bytes()
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        if slashes % 2 != 0 {
            continue;
        }
        fields[count] = field;
        count += 1;
        if count == fields.len() {
            return (fields, count);
        }
        start = tab + 1;
    }
    fields[count] = &raw[start..];
    (fields, count + 1)
}

fn escape_into(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
}

fn decode_log_field(field: &str) -> String {
    let Some((prefix, mut rest)) = field.split_once('\\') else {
        return field.to_owned();
    };
    let mut out = String::with_capacity(field.len());
    out.push_str(prefix);
    loop {
        let decoded = match rest.as_bytes().first() {
            Some(b'\\') => Some('\\'),
            Some(b't') => Some('\t'),
            Some(b'n') => Some('\n'),
            Some(b'r') => Some('\r'),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[1..];
        } else {
            out.push('\\');
        }
        let Some((plain, tail)) = rest.split_once('\\') else {
            out.push_str(rest);
            break;
        };
        out.push_str(plain);
        rest = tail;
    }
    out
}

/// 一轮 turn log 实际所在的 data 目录：`open_turn` 落在 `{data}/log/t/<file>`，
/// 限额端要作用在同一个目录上，所以从本轮落盘位置往上取，而不是进程当前目录。
/// 形态对不上就返回 `None`，让调用方退回进程数据目录，不在这里猜路径。
pub(crate) fn turn_log_dir(turn_path: &Path) -> Option<&Path> {
    let t = turn_path.parent()?;
    if t.file_name()? != "t" {
        return None;
    }
    let log = t.parent()?;
    if log.file_name()? != "log" {
        return None;
    }
    log.parent()
}

pub(crate) fn enforce_turn_log_cap(
    dir: &Path,
    keep_active: Option<&Path>,
    cap: TurnLogCap,
) -> std::io::Result<()> {
    let active_dir = dir.join("log/t");
    if !active_dir.exists() {
        return Ok(());
    }
    let archive_dir = dir.join("log/t-archive");
    std::fs::create_dir_all(&archive_dir)?;

    while total_size(&active_dir)? > cap.active_max_bytes {
        let Some(oldest) = oldest_file_except(&active_dir, keep_active)? else {
            break;
        };
        archive_turn_file(&oldest, &archive_dir)?;
    }

    while total_size(&archive_dir)? > cap.archive_max_bytes {
        let Some(oldest_archive) = oldest_file_except(&archive_dir, None)? else {
            break;
        };
        std::fs::remove_file(oldest_archive)?;
    }
    Ok(())
}

fn archive_turn_file(path: &Path, archive_dir: &Path) -> std::io::Result<()> {
    let base_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "turn".to_string());
    let archived = archive_dir.join(format!("{base_name}.gz"));
    let archived = unique_archive_path(archived);

    let mut input = File::open(path)?;
    let output = File::create(&archived)?;
    let mut encoder = flate2::write::GzEncoder::new(output, flate2::Compression::default());
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    std::fs::remove_file(path)?;
    Ok(())
}

fn unique_archive_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "turn.gz".to_string());
    let mut i = 1u32;
    loop {
        let candidate = path.with_file_name(format!("{file_name}.{i}"));
        if !candidate.exists() {
            return candidate;
        }
        i += 1;
    }
}

fn total_size(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        }
    }
    Ok(total)
}

fn oldest_file_except(dir: &Path, skip: Option<&Path>) -> std::io::Result<Option<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        let path = entry.path();
        if skip.is_some_and(|skip| same_file_path(&path, skip)) {
            continue;
        }
        let key = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        files.push((key, path));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files.into_iter().map(|(_, path)| path).next())
}

fn same_file_path(a: &Path, b: &Path) -> bool {
    let Ok(a) = std::fs::canonicalize(a) else {
        return false;
    };
    let Ok(b) = std::fs::canonicalize(b) else {
        return false;
    };
    a == b
}

fn append_chat(dir: &Path, ts: u64, scope: &str, from: &str, text: &str) {
    let root = dir.join("log");
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    let mut line = format!("{ts}\t{scope}\t{from}\t");
    escape_into(&mut line, text);
    line.push('\n');
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(CHAT_LOG_PATH))
        .and_then(|mut f| f.write_all(line.as_bytes()));
}

/// 房间聊天尾部：从文件尾按块倒扫，只读最后 N 条 room 行，O(尾部) 而非 O(文件)。
/// 坏 UTF-8 行跳过（与 `last_job_phase_scan` 一致），不再让一条坏字节截断整段历史。
/// id 沿用 `chat-{ts}-{slot}`，slot 为该 room 行在全文件中的序号（封顶 limit），
/// 与旧顺读实现逐条对齐，保证客户端按 id 去重在刷新间稳定。
pub(crate) fn read_room_chat_tail(dir: &Path, limit: usize) -> Vec<Hist> {
    let Ok(mut file) = File::open(dir.join(CHAT_LOG_PATH)) else {
        return Vec::new();
    };
    let cap = limit.max(1);
    // 收满 2*cap 条 room 行即可确定尾部窗口 slot 全为 cap；不足则读到文件头按序号算。
    let target = cap.saturating_mul(2);
    let mut end = match file.seek(SeekFrom::End(0)) {
        Ok(n) => n,
        Err(_) => return Vec::new(),
    };
    let chunk: u64 = 64 * 1024;
    let mut buf: Vec<u8> = Vec::with_capacity(chunk as usize);
    let mut carry: Vec<u8> = Vec::new();
    // collected：最新在前 (ts, from, text)。
    let mut collected: Vec<(u64, String, String)> = Vec::new();
    fn parse_room(line: &str, out: &mut Vec<(u64, String, String)>) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut parts = line.splitn(3, '\t');
        let timestamp = parts.next().unwrap_or_default();
        if parts.next() != Some("room") {
            return;
        }
        let ts = timestamp.parse().unwrap_or_else(|_| now_ms());
        let rest = parts.next().unwrap_or_default();
        let mut fields = rest.splitn(2, '\t');
        let from = fields.next().unwrap_or_default().to_string();
        let text = decode_log_field(fields.next().unwrap_or_default());
        out.push((ts, from, text));
    }
    while end > 0 {
        let start = end.saturating_sub(chunk);
        let len = (end - start) as usize;
        buf.clear();
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut take = (&mut file).take(len as u64);
        let read = take.read_to_end(&mut buf).unwrap_or(0);
        drop(take);
        if read != len {
            return Vec::new();
        }
        buf.extend_from_slice(&carry);
        let full_start = match memchr::memchr(b'\n', &buf) {
            Some(p) => {
                carry.clear();
                carry.extend_from_slice(&buf[..p]);
                p + 1
            }
            None => {
                carry.clear();
                carry.extend_from_slice(&buf);
                end = start;
                continue;
            }
        };
        let full = &buf[full_start..];
        match job_log_utf8(full) {
            Some(text) => {
                for line in text.split('\n').rev() {
                    parse_room(line, &mut collected);
                }
            }
            None => {
                for piece in full.split(|&b| b == b'\n').rev() {
                    if let Ok(text) = std::str::from_utf8(piece) {
                        parse_room(text, &mut collected);
                    }
                }
            }
        }
        end = start;
        if collected.len() >= target {
            break;
        }
    }
    let reached_start = end == 0;
    if reached_start {
        if let Ok(text) = std::str::from_utf8(&carry) {
            parse_room(text, &mut collected);
        }
    }
    let total = collected.len();
    let kept = total.min(cap);
    let mut out = Vec::with_capacity(kept);
    for i in (0..kept).rev() {
        let (ts, from, text) = &collected[i];
        // collected[i] 的全文件 room 序号：读到文件头时 total 即总数，序号 total-1-i；
        // 否则总数 >= 2*cap，尾部窗口序号必 >= cap，slot 封顶为 cap。
        let slot = if reached_start {
            (total - 1 - i).min(cap)
        } else {
            cap
        };
        out.push(Hist::Msg {
            id: format!("chat-{ts}-{slot}"),
            scope: Scope::Room,
            from: from.clone(),
            to: None,
            text: text.clone(),
            ts: *ts,
            tag: String::new(),
            task_id: String::new(),
        });
    }
    out
}

/// 旧顺读实现（仅测试与基准对照用）：整文件顺读，遇坏 UTF-8 行即停。
#[cfg(test)]
pub(crate) fn read_room_chat_tail_forward(dir: &Path, limit: usize) -> Vec<Hist> {
    let Ok(file) = File::open(dir.join(CHAT_LOG_PATH)) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file);
    let mut rows = VecDeque::<(String, u64, usize)>::new();
    let mut line = String::new();
    while let Ok(1..) = reader.read_line(&mut line) {
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        let mut parts = line.splitn(3, '\t');
        let timestamp = parts.next().unwrap_or_default();
        if parts.next() != Some("room") {
            line.clear();
            continue;
        }
        let ts = timestamp.parse().unwrap_or_else(|_| now_ms());
        let slot = rows.len();
        let recycled = if slot == limit.max(1) {
            rows.pop_front().unwrap().0
        } else {
            String::new()
        };
        rows.push_back((std::mem::replace(&mut line, recycled), ts, slot));
        line.clear();
    }
    rows.into_iter()
        .map(|(line, ts, slot)| {
            let mut fields = line.splitn(4, '\t').skip(2);
            Hist::Msg {
                id: format!("chat-{ts}-{slot}"),
                scope: Scope::Room,
                from: fields.next().unwrap_or_default().to_string(),
                to: None,
                text: decode_log_field(fields.next().unwrap_or_default()),
                ts,
                tag: String::new(),
                task_id: String::new(),
            }
        })
        .collect()
}

fn append_index(dir: &Path, line: &str) -> std::io::Result<()> {
    // 调用方持有 index_mu，查找、建文件和追加索引必须串行。
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log/index"))?;
    f.write_all(line.as_bytes())?;
    f.flush()
}

fn index_mu() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

#[derive(Default)]
struct IndexCache {
    by_dir: HashMap<PathBuf, DirIndexCache>,
}

#[derive(Default)]
struct DirIndexCache {
    by_id: HashMap<String, u64>,
    scanned_len: u64,
    initialized: bool,
}

fn turn_ts_cache() -> &'static Mutex<IndexCache> {
    static C: OnceLock<Mutex<IndexCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(IndexCache::default()))
}

fn turn_ts_cache_lookup(dir: &Path, id: &str) -> std::io::Result<Option<u64>> {
    let key = dir.to_path_buf();
    {
        let cache = turn_ts_cache().lock().unwrap();
        if let Some(ts) = cache
            .by_dir
            .get(&key)
            .and_then(|entry| entry.by_id.get(id))
            .copied()
        {
            return Ok(Some(ts));
        }
    }

    let (hits, scanned_len, from_start) = scan_index_for_cache(dir)?;
    {
        let mut cache = turn_ts_cache().lock().unwrap();
        let entry = cache.by_dir.entry(key).or_default();
        if from_start {
            entry.by_id.clear();
            entry.initialized = true;
        }
        for (hit_id, hit_ts) in hits {
            entry.by_id.entry(hit_id).or_insert(hit_ts);
        }
        entry.scanned_len = scanned_len;
        Ok(entry.by_id.get(id).copied())
    }
}

fn scan_index_for_cache(dir: &Path) -> std::io::Result<(Vec<(String, u64)>, u64, bool)> {
    let key = dir.to_path_buf();
    let index = dir.join("log/index");
    let start = {
        let cache = turn_ts_cache().lock().unwrap();
        cache.by_dir.get(&key).and_then(|entry| {
            if entry.initialized {
                Some(entry.scanned_len)
            } else {
                None
            }
        })
    };

    let mut file = match File::open(index) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), 0, true));
        }
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    let mut from_start = false;
    let mut start = start.unwrap_or(0);
    if start > len {
        start = 0;
        from_start = true;
    } else if start == 0 {
        from_start = true;
    }
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut reader = BufReader::new(file.take(len - start));
    let mut hits = Vec::new();
    let mut scanned_len = start;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 || !line.ends_with('\n') {
            break;
        }
        scanned_len += n as u64;
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some(hit) = parse_hit(line) {
            hits.push((hit.id, hit.ts));
        }
    }
    Ok((hits, scanned_len, from_start))
}

struct Hit {
    ts: u64,
    id: String,
}

fn parse_hit(raw: &str) -> Option<Hit> {
    let mut p = raw.splitn(4, ' ');
    let ts = p.next()?.parse().ok()?;
    let id = p.next()?.to_string();
    let asker = p.next()?;
    if !safe_id(&id) || asker.is_empty() {
        return None;
    }
    Some(Hit { ts, id })
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Room => "room",
        Scope::Dm => "dm",
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn one_line(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_control() {
            continue;
        }
        if out.chars().count() >= 80 {
            out.push('…');
            break;
        }
        out.push(if ch.is_whitespace() { ' ' } else { ch });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rumi-archive-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn write_turn(dir: &Path, name: &str, bytes: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).expect("写 turn 文件");
        path
    }

    #[test]
    fn room_chat_tail_preserves_legacy_rows_and_escapes() {
        let dir = temp_dir("chat-tail");
        std::fs::create_dir(dir.join("log")).unwrap();
        let path = dir.join(CHAT_LOG_PATH);
        std::fs::write(
            &path,
            b"1\troom\told\told\n2\tdm\tprivate\tignored\n3\troom\talice\ta\\tb\\q\\\r\n4\troom\tbob\tlast",
        )
        .unwrap();
        let fields = |rows: Vec<Hist>| {
            rows.into_iter()
                .map(|row| match row {
                    Hist::Msg { id, from, text, .. } => (id, from, text),
                    _ => panic!("expected room message"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            fields(read_room_chat_tail(&dir, 2)),
            [
                ("chat-3-1".into(), "alice".into(), "a\tb\\q\\".into()),
                ("chat-4-2".into(), "bob".into(), "last".into()),
            ]
        );
        // 尾部化后坏 UTF-8 行被跳过而非截断整段：bob 在坏行之后仍被读到。
        std::fs::write(
            &path,
            b"1\troom\talice\tfirst\n\xff\n2\troom\tbob\tignored\n",
        )
        .unwrap();
        assert_eq!(
            fields(read_room_chat_tail(&dir, 0)),
            [("chat-2-1".into(), "bob".into(), "ignored".into())]
        );
        std::fs::write(&path, b"").unwrap();
        let text = "甲\t乙\n丙\r丁\\n";
        append_chat(&dir, 5, "room", "bob", text);
        assert_eq!(
            fields(read_room_chat_tail(&dir, 2)),
            [("chat-5-0".into(), "bob".into(), text.into())]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 干净文件上尾部倒扫须与旧顺读逐条一致（含跨块、dm 穿插、slot 封顶）。
    #[test]
    fn room_chat_tail_matches_forward_on_clean_files() {
        let dir = temp_dir("chat-tail-equiv");
        std::fs::create_dir(dir.join("log")).unwrap();
        let path = dir.join(CHAT_LOG_PATH);
        let mut content = String::new();
        // 远超 64KB 块与 2*cap，混入 dm 行与多字节文本，覆盖跨块半行拼接。
        for i in 0..4000u64 {
            if i % 7 == 0 {
                content.push_str(&format!("{i}\tdm\tpeer\t私聊 {i}\n"));
            } else {
                content.push_str(&format!("{i}\troom\tuser{}\t房间消息 {} 甲乙丙\n", i % 5, i));
            }
        }
        std::fs::write(&path, &content).unwrap();
        let fields = |rows: Vec<Hist>| {
            rows.into_iter()
                .map(|row| match row {
                    Hist::Msg { id, from, text, ts, .. } => (id, from, text, ts),
                    _ => panic!("expected room message"),
                })
                .collect::<Vec<_>>()
        };
        for limit in [0usize, 1, 2, 50, 80, 5000] {
            assert_eq!(
                fields(read_room_chat_tail(&dir, limit)),
                fields(read_room_chat_tail_forward(&dir, limit)),
                "limit={limit}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn file_count(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|rd| rd.count()).unwrap_or(0)
    }

    #[test]
    fn streamed_job_selection_matches_bulk_replay_on_legacy_records() {
        let bytes = b"1\told\\\\id\towner\trunner\tdone\trequest\tfirst\xff\r\n\
                      2\tunrelated\towner\trunner\tdone\tdiscard\tanswer\n\
                      malformed\n\
                      3\told\\\\id\towner\trunner\tdone\trequest\tlast\r";
        let ids = HashSet::from(["old\\id"]);
        let expected: Vec<_> = String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(parse_job_line)
            .filter(|row| ids.contains(row.id.as_str()))
            .collect();
        let rows =
            read_selected_job_lines(BufReader::with_capacity(7, bytes.as_slice()), &ids).unwrap();
        assert_eq!(rows, expected);
        assert_eq!(rows.len(), 2);
    }

    /// 改进 5：索引/缓存化的 read_job_lines 两条路径须与旧顺读逐行一致
    /// （缺文件、坏行、多字节与转义 id、\r\n、无尾换行、重复 id、旧迭代列），
    /// 且追加与外部改写后缓存与文件保持一致。
    #[test]
    fn job_lines_cache_matches_forward_replay() {
        let dir = temp_dir("job-cache-equiv");
        let path = dir.join("log/jobs");
        assert!(read_job_lines(&dir, None).is_empty());
        assert!(read_job_lines(&dir, Some(&HashSet::from(["x"]))).is_empty());
        std::fs::create_dir_all(dir.join("log")).unwrap();
        let bytes: &[u8] = b"1\told\\\\id\towner\trunner\tdone\trequest\tfirst\xff\r\n\
                              2\tunrelated\towner\trunner\tdone\tdiscard\tanswer\n\
                              malformed\n\
                              \n\
                              x\told\\\\id\towner\trunner\tdone\tbadts\trow\n\
                              4\t\xe5\xa4\x9a\xe5\xad\x97\xe8\x8a\x82\towner\trunner\tdone\ttask\tresult\n\
                              5\tjob\towner\trunner\tdone\tDo it\tOK\tprevious\t0\ttask\tdm\tlegacy-id\n\
                              6\tunrelated\towner\trunner\tdone\tdiscard\tsecond\n\
                              3\told\\\\id\towner\trunner\tdone\trequest\tlast\r";
        std::fs::write(&path, bytes).unwrap();
        let id_sets: Vec<HashSet<&str>> = vec![
            HashSet::new(),
            HashSet::from(["old\\id"]),
            HashSet::from(["多字节"]),
            HashSet::from(["unrelated", "absent"]),
            HashSet::from(["old\\id", "多字节", "unrelated", "job"]),
        ];
        // 冷 ids（建偏移）→ 热 ids（直达目标行）。
        for ids in &id_sets {
            let expected = read_selected_job_lines(BufReader::new(bytes), ids).unwrap();
            assert_eq!(read_job_lines(&dir, Some(ids)), expected, "cold ids={ids:?}");
            assert_eq!(read_job_lines(&dir, Some(ids)), expected, "warm ids={ids:?}");
        }
        // 冷全量（建行缓存）→ 热全量；随后 ids 仍须与顺读一致。
        let full_expected = read_job_lines_full_forward(&dir);
        assert_eq!(read_job_lines(&dir, None), full_expected);
        assert_eq!(read_job_lines(&dir, None), full_expected);
        for ids in &id_sets {
            let expected = read_selected_job_lines(BufReader::new(bytes), ids).unwrap();
            assert_eq!(read_job_lines(&dir, Some(ids)), expected, "mixed ids={ids:?}");
        }
        // 追加须同步更新行缓存与偏移索引。
        append_job_submission(
            &dir, 7, "new-card", "owner", "runner", "done", "Do it", "OK", "", "task", "room",
            "sub-7",
        )
        .unwrap();
        assert_eq!(read_job_lines(&dir, None), read_job_lines_full_forward(&dir));
        for ids in [
            HashSet::from(["new-card"]),
            HashSet::from(["old\\id", "new-card"]),
        ] {
            assert_eq!(
                read_job_lines(&dir, Some(&ids)),
                read_job_lines_selected_forward(&dir, &ids)
            );
        }
        // 仅有读缓存（latest 未建）时，inflight 查重仍须生效。
        let append_inflight = || {
            append_job_submission(
                &dir, 8, "dup-card", "owner", "runner", "inflight", "Do it", "", "", "task",
                "room", "",
            )
            .unwrap();
        };
        append_inflight();
        append_inflight();
        let forward = read_job_lines_full_forward(&dir);
        assert_eq!(forward.iter().filter(|row| row.id == "dup-card").count(), 1);
        assert_eq!(read_job_lines(&dir, None), forward);
        assert_eq!(
            read_job_lines(&dir, Some(&HashSet::from(["dup-card"]))),
            read_job_lines_selected_forward(&dir, &HashSet::from(["dup-card"]))
        );
        // 外部改写（prune 式）使版本失配，缓存作废重建。
        std::fs::write(&path, "9\texternal\towner\trunner\tdone\ttask\tresult\n").unwrap();
        assert_eq!(read_job_lines(&dir, None), read_job_lines_full_forward(&dir));
        assert!(read_job_lines(&dir, Some(&HashSet::from(["old\\id"]))).is_empty());
        assert_eq!(
            read_job_lines(&dir, Some(&HashSet::from(["external"]))),
            read_job_lines_selected_forward(&dir, &HashSet::from(["external"]))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn execution_log_round_trips_compact_rows() {
        let dir = temp_dir("job-columns");
        for (id, kind, scope, submission) in [
            ("parent-only", "", "", ""),
            ("task", "task", "room", ""),
            ("dm", "", "dm", "submit-1"),
        ] {
            append_job_submission(
                &dir, 42, id, "owner", "runner", "done", "Do it", "OK", "previous", kind, scope,
                submission,
            )
            .unwrap();
        }
        let rows = read_job_lines(&dir, None);
        assert_eq!(
            rows.iter()
                .map(|row| (
                    row.id.as_str(),
                    row.parent.as_str(),
                    row.kind.as_str(),
                    row.scope.as_str(),
                    row.submission_id.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("parent-only", "previous", "", "", ""),
                ("task", "previous", "task", "room", ""),
                ("dm", "previous", "", "dm", "submit-1"),
            ],
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn execution_log_still_reads_legacy_iteration_rows() {
        for (tail, submission) in [("", ""), ("\tlegacy-id", "legacy-id")] {
            let line =
                format!("42\tjob\towner\trunner\tdone\tDo it\tOK\tprevious\t0\ttask\tdm{tail}");
            let row = parse_job_line(&line).unwrap();
            assert_eq!(row.parent, "previous");
            assert_eq!(row.kind, "task");
            assert_eq!(row.scope, "dm");
            assert_eq!(row.submission_id, submission);
        }
    }

    #[test]
    fn inflight_dedup_rebuilds_after_an_external_rewrite_and_a_regular_append() {
        let dir = temp_dir("inflight-rewrite");
        let append = |ts, id, phase| {
            append_job_submission(
                &dir, ts, id, "owner", "runner", phase, "Do it", "", "", "task", "room", "",
            )
            .unwrap();
        };
        append(1, "old", "inflight");
        let path = dir.join("log/jobs");
        std::fs::write(
            &path,
            "2\tnewer\towner\trunner\tinflight\tDo it\t\t\ttask\troom\n",
        )
        .unwrap();
        append(3, "done", "done");
        append(2, "newer", "inflight");
        append(1, "old", "inflight");
        let ids: Vec<_> = read_job_lines(&dir, None)
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids, ["newer", "done", "old"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn execution_log_decodes_large_text_fields_without_changing_legacy_escapes() {
        let dir = temp_dir("job-escapes");
        let task = "一行\t第二列\n下一行\\末尾\\";
        let result = "结果".repeat(512);
        append_job_submission(
            &dir, 42, "job", "owner", "runner", "done", task, &result, "", "task", "dm", "sub",
        )
        .unwrap();
        let row = read_job_lines(&dir, None).pop().unwrap();
        assert_eq!(
            (row.task.as_str(), row.result.as_str()),
            (task, result.as_str())
        );

        let legacy =
            parse_job_line("42\tjob\towner\trunner\tdone\tleft\\\tright\\未知\tends\\r\\").unwrap();
        assert_eq!(legacy.task, "left\\\tright\\未知");
        assert_eq!(legacy.result, "ends\r\\");
        assert_eq!(legacy.parent, "");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 落盘位置 `{data}/log/t/<file>` 往上三级就是限额端要用的 data 目录。
    #[test]
    fn turn_log_dir_follows_write_layout() {
        let data = PathBuf::from("/tmp/rumi-data");
        let turn = data.join("log/t/abc.1.jsonl");
        assert_eq!(turn_log_dir(&turn), Some(data.as_path()));
        assert_eq!(turn_log_dir(Path::new("abc.jsonl")), None);
        assert_eq!(turn_log_dir(Path::new("/tmp/x/log/other/f")), None);
        assert_eq!(turn_log_dir(Path::new("/tmp/x/t/f")), None);
    }

    /// 写入端 `open_turn` 的落盘位置，反查回来必须正是它拿到的 data 目录：
    /// 限额端与写入端作用在同一处，这一条是「不再作用在进程 cwd」的直接证据。
    #[test]
    fn cap_dir_matches_open_turn_data_dir() {
        let dir = temp_dir("open");
        let rec = open_turn(&dir, "probe1", "tester", "hi").expect("开一轮 turn log");
        assert!(
            rec.turn_path().starts_with(dir.join("log/t")),
            "turn log 落在 {{data}}/log/t 下"
        );
        assert_eq!(turn_log_dir(rec.turn_path()), Some(dir.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reply_spill_keeps_short_buffer_and_archives_long_text() {
        let dir = temp_dir("reply-spill");
        let rec = open_turn(&dir, "probe", "tester", "hi").unwrap();
        let short = "a".repeat(SPILL_BYTES);
        let buffer = short.as_ptr();
        let short = rec.spill_text(short);
        assert_eq!(short.as_ptr(), buffer);
        assert!(!rec.out_dir.exists());

        let long = short + "界";
        let preview = rec.spill_text(long.clone());
        assert!(preview.len() < long.len());
        let path = rec.out_dir.join(format!("{}-1.txt", rec.id));
        assert!(preview.contains(path.to_str().unwrap()));
        assert_eq!(std::fs::read_to_string(path).unwrap(), long);
        drop(rec);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn decoded_events_keep_archive_shape_and_skip_stream_deltas() {
        let dir = temp_dir("decoded-events");
        let rec = open_turn(&dir, "probe", "tester", "hi").unwrap();
        let path = rec.turn_path().to_path_buf();
        rec.event(&serde_json::json!({
            "type": "assistant.message_delta", "data": {"deltaContent": "not-archived"}
        }));
        let message = serde_json::json!({"type": "assistant.message", "data": {"content": "结果"}});
        rec.event(&message);
        let prompt = serde_json::json!({"type": "user.message", "data": {"content": "输入"}});
        rec.event(&prompt);
        drop(rec);

        let archive = std::fs::read_to_string(path).unwrap();
        let mut events = archive.split_once("\n--- events\n").unwrap().1.lines();
        assert_eq!(events.next(), Some(message.to_string().as_str()));
        let summary: serde_json::Value = serde_json::from_str(events.next().unwrap()).unwrap();
        let encoded = prompt.to_string();
        assert_eq!(
            summary,
            serde_json::json!({"type": "user.message", "rumi_prompt": {
                "sha256": crate::sha256_hex(encoded.as_bytes()),
                "bytes": encoded.len(),
                "head": encoded,
                "tail": ""
            }})
        );
        assert!(!archive.contains("not-archived"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 目录或 `log/t` 不存在：直接 Ok，不报错也不建空目录。
    #[test]
    fn missing_active_dir_is_a_no_op() {
        let dir = temp_dir("missing");
        enforce_turn_log_cap(
            &dir,
            None,
            TurnLogCap {
                active_max_bytes: 1,
                archive_max_bytes: 1,
            },
        )
        .expect("缺目录不该报错");
        assert!(!dir.join("log").exists(), "不该建 log 目录");
        assert!(!dir.join("log/t-archive").exists(), "不该建 archive 目录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 越线后最老的轮次进 `log/t-archive`，活跃目录回落，正在跑的这轮不被动。
    #[test]
    fn over_cap_archives_oldest_and_keeps_active() {
        let dir = temp_dir("over");
        let active = dir.join("log/t");
        std::fs::create_dir_all(&active).expect("建 log/t");
        write_turn(&active, "001.1.jsonl", 400);
        write_turn(&active, "002.1.jsonl", 400);
        write_turn(&active, "003.1.jsonl", 400);
        let keep = write_turn(&active, "004.1.jsonl", 400);
        enforce_turn_log_cap(
            &dir,
            Some(&keep),
            TurnLogCap {
                active_max_bytes: 800,
                archive_max_bytes: 10_000,
            },
        )
        .expect("限额结算");
        let archive = dir.join("log/t-archive");
        assert!(archive.exists(), "越线要建出 log/t-archive");
        assert!(
            total_size(&active).unwrap() <= 800,
            "活跃目录要回落到阈值内"
        );
        assert!(keep.exists(), "正在跑的这轮不能归档");
        assert!(file_count(&archive) > 0, "归档目录里要有压好的轮次");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
