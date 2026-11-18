//! 留档。追加写，不重写整文件，不走 JSON。
//! 对话在 log/chat，一行一条。copilot 全文在 log/t/<毫秒时间戳>-<id>。
//! 派发在 log/jobs，一行一条快照。不改 log/chat，不改 hist.json。
//! 同一 id 复用首次时间戳和文件，index 只追加一次，历史重复行仍可读。
//! 不归档流式 *_delta；prompt 事件只留哈希、字节数和头尾，全文留在 prompt 节。
//! 上一轮：读 log/index 尾巴，再打开那一个文件。不扫目录。
//!
//! 注入提示的只有 [`prompt_note`]：自动是上一轮一行摘要；用户点了日志才附摘录。
//! 分节和截断在 src/agent/prompt.rs。整份 log/chat 不进提示。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::protocol::{Hist, Phase, Scope};

const CAP: usize = 24 * 1024;

pub struct Rec {
    file: Mutex<BufWriter<File>>,
    headed: AtomicBool,
    n: AtomicUsize,
    /// 大输出落盘目录 `log/out` 与本轮 id。
    out_dir: std::path::PathBuf,
    id: String,
    spills: AtomicUsize,
    relay: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

/// 单条输出超过这么多字节就整段落盘，日志/上下文只留头尾。
pub const SPILL_BYTES: usize = 256 * 1024;
const SPILL_KEEP: usize = 2048;

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 超阈值：完整写到 `out_dir/<id>-<n>.txt`，返回头尾摘要 + 路径提示（提示在中间，尾部原样保留）。
/// 未超阈值或写盘失败：原样返回，不丢信息。
pub fn spill(out_dir: &Path, id: &str, n: usize, text: &str) -> String {
    if text.len() <= SPILL_BYTES || !safe_id(id) {
        return text.to_string();
    }
    let path = out_dir.join(format!("{id}-{n}.txt"));
    if std::fs::create_dir_all(out_dir)
        .and_then(|_| std::fs::write(&path, text))
        .is_err()
    {
        return text.to_string();
    }
    let head = &text[..floor_char(text, SPILL_KEEP)];
    let tail = &text[floor_char(text, text.len() - SPILL_KEEP)..];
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
    pub fn spill_text(&self, text: &str) -> String {
        if text.len() <= SPILL_BYTES {
            return text.to_string();
        }
        let n = self.spills.fetch_add(1, Ordering::Relaxed) + 1;
        spill(&self.out_dir, &self.id, n, text)
    }

    pub fn event(&self, line: &str) {
        let event = serde_json::from_str::<serde_json::Value>(line).ok();
        let kind = event
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        if kind.ends_with("_delta") {
            return;
        }
        let spilled;
        let line = if matches!(
            kind,
            "hook.start"
                | "user.message"
                | "system.message"
                | "model.message"
                | "messages_snapshot"
        ) || kind.ends_with(".messages_snapshot")
        {
            let head_end = floor_char(line, line.len().min(SPILL_KEEP));
            let tail_start = floor_char(line, line.len().saturating_sub(SPILL_KEEP)).max(head_end);
            spilled = serde_json::json!({
                "type": kind,
                "rumi_prompt": {
                    "sha256": format!("{:x}", Sha256::digest(line.as_bytes())),
                    "bytes": line.len(),
                    "head": &line[..head_end],
                    "tail": &line[tail_start..],
                }
            })
            .to_string();
            spilled.as_str()
        } else if line.len() > SPILL_BYTES {
            spilled = serde_json::json!({"type": kind, "rumi_spilled": self.spill_text(line)})
                .to_string();
            spilled.as_str()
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
        relayed.push_str(line);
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
    let ts = existing_ts.unwrap_or_else(crate::protocol::now_ms);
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
        let header = format!("{} {id} {asker} {line}\n", crate::protocol::stamp());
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
        out_dir: root.join("out"),
        id: id.to_string(),
        spills: AtomicUsize::new(0),
        relay,
    }))
}

/// Room and DM lines that survive the 80-entry window. One line, no rewrite.
pub fn keep(dir: &Path, item: &Hist) {
    let (ts, scope, from, text) = match item {
        Hist::Sys { text, ts } => (*ts, "room", "sys", text.as_str()),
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

/// 上一轮进提示的那一段。自动只有一行摘要；点名要日志才附摘录。
/// 没有数据目录、或没有上一轮且没点名时，返回空串。
pub fn prompt_note(dir: Option<&Path>, ask: &str, skip: &str) -> String {
    let Some(dir) = dir else {
        return String::new();
    };
    let asked = wants(ask);
    let prev = index_lines(dir)
        .into_iter()
        .rev()
        .filter_map(|l| parse_hit(&l))
        .find(|h| h.id != skip);
    let Some(prev) = prev else {
        return crate::agent::prompt::prior_section(None, asked, None);
    };
    let summary = format!("{}：{}（{}）", prev.asker, prev.line, prev.id);
    if !asked {
        return crate::agent::prompt::prior_section(Some(&summary), false, None);
    }
    let body = read_turn(dir, prev.ts, &prev.id)
        .map(|raw| crate::agent::prompt::clip_ends(&raw, crate::agent::prompt::PRIOR_BODY_CHARS));
    crate::agent::prompt::prior_section(Some(&summary), true, body.as_deref())
}

pub(crate) fn wants(ask: &str) -> bool {
    ask.contains("日志") || ask.contains("留档")
}

fn turn_name(ts: u64, id: &str) -> String {
    format!("{ts:020}-{id}")
}

fn read_turn(dir: &Path, ts: u64, id: &str) -> Option<String> {
    if !safe_id(id) {
        return None;
    }
    let tdir = dir.join("log/t");
    let mut f = match File::open(tdir.join(turn_name(ts, id))) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => File::open(tdir.join(id)).ok()?,
        Err(_) => return None,
    };
    let len = f.metadata().ok()?.len() as usize;
    if len <= CAP {
        let mut s = String::new();
        f.read_to_string(&mut s).ok()?;
        return Some(s);
    }
    let half = CAP / 2;
    let mut head = vec![0u8; half];
    f.read_exact(&mut head).ok()?;
    f.seek(SeekFrom::End(-(half as i64))).ok()?;
    let mut tail = vec![0u8; half];
    f.read_exact(&mut tail).ok()?;
    let mut s = String::from_utf8_lossy(&head).into_owned();
    s.push_str(&format!("\n…截断，全文 {len} 字节…\n"));
    s.push_str(&String::from_utf8_lossy(&tail));
    Some(s)
}

/// 任务原文最多留这么多字。再长的结果仍在 log/t 和当时的 hist 里。
pub(crate) const JOB_TEXT_CHARS: usize = 4000;

/// 追加一条派发快照到 `log/jobs`。相同 inflight 快照不重复追加（含时间戳，保持折叠结果）。
/// 失败就丢这一行。不创建、不改写 `log/chat` 和 `hist.json`。
/// `parent` 空且 `iter` 为 0 时仍是原来的 7 列。有上游或迭代时在行尾再加两列。
#[cfg(test)]
pub(crate) fn append_job(
    dir: &Path,
    ts: u64,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    parent: &str,
    iter: u32,
) {
    append_job_context(
        dir, ts, id, from, runner, phase, task, result, parent, iter, "", "",
    );
}

/// Kind and channel are optional trailing columns; old seven/nine-column rows still load.
pub(crate) fn append_job_context(
    dir: &Path,
    ts: u64,
    id: &str,
    from: &str,
    runner: &str,
    phase: &str,
    task: &str,
    result: &str,
    parent: &str,
    iter: u32,
    kind: &str,
    scope: &str,
) {
    append_job_submission(
        dir, ts, id, from, runner, phase, task, result, parent, iter, kind, scope, "",
    );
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
    iter: u32,
    kind: &str,
    scope: &str,
    submission_id: &str,
) {
    if !safe_id(id) || phase.is_empty() {
        return;
    }
    let root = dir.join("log");
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    let task = clip_store(task, JOB_TEXT_CHARS);
    let result = clip_store(result, JOB_TEXT_CHARS);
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
    escape_into(&mut line, &task);
    line.push('\t');
    escape_into(&mut line, &result);
    if !parent.is_empty()
        || iter > 0
        || !kind.is_empty()
        || !scope.is_empty()
        || !submission_id.is_empty()
    {
        line.push('\t');
        escape_into(&mut line, parent);
        line.push('\t');
        line.push_str(&iter.to_string());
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
        if stores
            .get(&path)
            .is_none_or(|store| store.version != version)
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
            stores.insert(path.clone(), JobSnapshots { version, latest });
        }
        let store = stores.get_mut(&path).unwrap();
        let row = parse_job_line(line.trim_end_matches('\n')).unwrap();
        if phase == "inflight" && store.latest.get(id) == Some(&row) {
            return Ok(());
        }
        file.write_all(line.as_bytes())?;
        file.flush()?;
        let metadata = file.metadata()?;
        store.version = (metadata.len(), metadata.modified().ok());
        store.latest.insert(id.into(), row);
        Ok(())
    };
    let _ = write();
}

/// 读 `log/jobs`。缺文件或坏行跳过，不改别的文件。
pub(crate) fn read_job_lines(dir: &Path) -> Vec<JobLine> {
    let _g = jobs_mu().lock().unwrap();
    let Ok(bytes) = std::fs::read(dir.join("log/jobs")) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(parse_job_line)
        .collect()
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
    pub iter: u32,
    pub kind: String,
    pub scope: String,
}

struct JobSnapshots {
    version: (u64, Option<std::time::SystemTime>),
    latest: HashMap<String, JobLine>,
}

fn jobs_mu() -> &'static Mutex<HashMap<PathBuf, JobSnapshots>> {
    static M: OnceLock<Mutex<HashMap<PathBuf, JobSnapshots>>> = OnceLock::new();
    M.get_or_init(Mutex::default)
}

fn parse_job_line(raw: &str) -> Option<JobLine> {
    if raw.is_empty() {
        return None;
    }
    let fields = split_escaped(raw);
    if fields.len() != 7 && fields.len() < 9 {
        return None;
    }
    let ts = fields[0].parse().ok()?;
    let id = fields[1].clone();
    if id.is_empty() {
        return None;
    }
    Some(JobLine {
        submission_id: fields.get(11).cloned().unwrap_or_default(),
        ts,
        id,
        from: fields[2].clone(),
        runner: fields[3].clone(),
        phase: fields[4].clone(),
        task: fields[5].clone(),
        result: fields[6].clone(),
        parent: fields.get(7).cloned().unwrap_or_default(),
        iter: fields.get(8).and_then(|s| s.parse().ok()).unwrap_or(0),
        kind: fields.get(9).cloned().unwrap_or_default(),
        scope: fields.get(10).cloned().unwrap_or_default(),
    })
}

fn split_escaped(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => cur.push('\\'),
                Some('t') => cur.push('\t'),
                Some('n') => cur.push('\n'),
                Some('r') => cur.push('\r'),
                Some(c) => {
                    cur.push('\\');
                    cur.push(c);
                }
                None => cur.push('\\'),
            }
        } else if ch == '\t' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    out.push(cur);
    out
}

fn clip_store(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut truncated = false;
    for ch in s.chars() {
        if ch != '\n' && ch != '\t' && ch.is_control() {
            continue;
        }
        if out.chars().count() >= n {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    if truncated {
        out.push('…');
    }
    out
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
        .open(root.join("chat"))
        .and_then(|mut f| f.write_all(line.as_bytes()));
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

fn index_lines(dir: &Path) -> Vec<String> {
    let _g = index_mu().lock().unwrap();
    let mut f = match File::open(dir.join("log/index")) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let take = len.min(4096);
    if f.seek(SeekFrom::End(-(take as i64))).is_err() {
        return Vec::new();
    }
    let mut buf = String::new();
    if f.read_to_string(&mut buf).is_err() {
        return Vec::new();
    }
    let body = if len > take {
        buf.split_once('\n').map(|(_, r)| r).unwrap_or("")
    } else {
        buf.as_str()
    };
    body.lines().map(str::to_string).collect()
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
    #[cfg(test)]
    scan_count: usize,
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
        #[cfg(test)]
        {
            entry.scan_count += 1;
        }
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
    asker: String,
    line: String,
}

fn parse_hit(raw: &str) -> Option<Hit> {
    let mut p = raw.splitn(4, ' ');
    let ts = p.next()?.parse().ok()?;
    let id = p.next()?.to_string();
    let asker = p.next()?.to_string();
    if !safe_id(&id) || asker.is_empty() {
        return None;
    }
    Some(Hit {
        ts,
        id,
        asker,
        line: p.next().unwrap_or("").to_string(),
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{now_ms, Hist, Phase, Scope};
    use crate::test_util::scratch;

    #[test]
    fn progress_snapshots_reload_cold_and_externally_changed_history() {
        let dir = scratch();
        let put = || append_job(&dir, 1, "job", "ada", "mac", "inflight", "task", "", "", 0);
        put();
        let path = dir.join("log/jobs");
        let original = std::fs::read(&path).unwrap();
        jobs_mu().lock().unwrap().remove(&path);
        put();
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"\xff\n2\tjob\tada\tmac\tdone\ttask\tanswer\n")
            .unwrap();
        file.flush().unwrap();
        let history = std::fs::read(&path).unwrap();
        put();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(&history));
        assert!(bytes.ends_with(&original));
        assert_eq!(read_job_lines(&dir).len(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progress_snapshots_deduplicate_across_processes() {
        const CHILD_DIR: &str = "RUMI_JOB_SNAPSHOT_TEST_CHILD_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            append_job(
                Path::new(&dir),
                1,
                "job",
                "ada",
                "mac",
                "inflight",
                "task",
                "",
                "",
                0,
            );
            return;
        }
        let dir = scratch();
        let children: Vec<_> = (0..4)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "agent::archive::tests::progress_snapshots_deduplicate_across_processes",
                        "--test-threads=1",
                    ])
                    .env(CHILD_DIR, &dir)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(read_job_lines(&dir).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turn_is_append_and_tail_skips_current() {
        let dir = scratch();
        let a = open_turn(&dir, "aa-1", "ada", "第一句").unwrap();
        a.section("prompt chat", "hello prompt");
        a.event(r#"{"type":"assistant.message","data":{"content":"pong"}}"#);
        a.section("result", "pong");
        drop(a);
        let b = open_turn(&dir, "bb-2", "ada", "第二句").unwrap();
        b.section("result", "ONLY-CURRENT");
        let note = prompt_note(Some(&dir), "在吗", "bb-2");
        assert!(note.contains("上一轮:\n"), "{note}");
        assert!(note.contains("ada：第一句（aa-1）"), "{note}");
        assert!(!note.contains("上一轮摘录"), "{note}");
        assert!(!note.contains("本轮:"), "{note}");
        assert!(!note.contains("log/chat"), "{note}");
        assert!(!note.contains("hello prompt"), "{note}");
        assert!(!note.contains("ONLY-CURRENT"), "{note}");
        for ask in [
            "你上一轮的入口走错了，用这个地址",
            "继续上一轮的任务",
            "上一轮先不做了",
        ] {
            let note = prompt_note(Some(&dir), ask, "bb-2");
            assert!(note.contains("ada：第一句（aa-1）"), "{note}");
            assert!(!note.contains("上一轮摘录"), "{note}");
            assert!(!note.contains("hello prompt"), "{note}");
            assert!(!note.contains("pong"), "{note}");
        }
        let asked = prompt_note(Some(&dir), "看上一轮日志", "bb-2");
        assert!(asked.contains("上一轮摘录:"), "{asked}");
        assert!(asked.contains("pong"), "{asked}");
        assert!(asked.contains("hello prompt"), "{asked}");
        assert!(!asked.contains("ONLY-CURRENT"), "{asked}");
        assert!(!asked.contains("上一轮全文"), "{asked}");
        drop(b);
        assert!(open_turn(&dir, "../x", "ada", "no").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn events_resume_after_other_sections_without_repeating_each_event_header() {
        let dir = scratch();
        let rec = open_turn(&dir, "aa-1", "ada", "follow-up").unwrap();
        rec.section("prompt steer", "steer");
        rec.event(r#"{"type":"assistant.usage","data":{"duration":1}}"#);
        rec.event(r#"{"type":"assistant.message","data":{"content":"FOLLOW"}}"#);
        rec.section("result", "FOLLOW");
        rec.section("prompt bot", "answer");
        rec.event(r#"{"type":"assistant.usage","data":{"duration":2}}"#);
        rec.event(r#"{"type":"assistant.message","data":{"content":"done"}}"#);
        rec.section("result", "done");
        rec.section("timing", "{}");
        rec.event(r#"{"type":"session.idle","data":{}}"#);
        drop(rec);

        let hit = parse_hit(&index_lines(&dir)[0]).unwrap();
        let body = read_turn(&dir, hit.ts, "aa-1").unwrap();
        let sections: Vec<_> = body
            .split("\n--- ")
            .skip(1)
            .map(|section| section.split_once('\n').unwrap())
            .collect();
        let events: Vec<Vec<serde_json::Value>> = sections
            .iter()
            .filter(|(name, _)| *name == "events")
            .map(|(_, body)| {
                body.lines()
                    .filter(|line| !line.is_empty())
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(events.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2, 1]);
        assert_eq!(events[0][0]["data"]["duration"], 1);
        assert_eq!(events[1][0]["data"]["duration"], 2);
        assert_eq!(events[2][0]["type"], "session.idle");
        assert_eq!(
            sections
                .iter()
                .filter(|(name, _)| name.starts_with("prompt "))
                .map(|(_, body)| body.trim())
                .collect::<Vec<_>>(),
            ["steer", "answer"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn large_output_spills_to_file_and_small_stays() {
        let dir = std::env::temp_dir().join(format!("rumi-spill-{}", crate::protocol::nid()));
        let out = dir.join("log/out");
        assert_eq!(spill(&out, "job-1", 1, "short"), "short");
        let big = format!("HEAD{}中TAIL", "x".repeat(SPILL_BYTES));
        let s = spill(&out, "job-1", 2, &big);
        let path = out.join("job-1-2.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), big);
        assert!(s.len() < 8 * 1024, "{}", s.len());
        assert!(s.starts_with("HEAD") && s.ends_with("中TAIL"));
        assert!(s.contains(&path.display().to_string()) && s.contains("grep/head/tail"));
        // Rec 写 log/t 时大事件也落盘。
        let rec = open_turn(&dir, "job-2", "alice", "t").unwrap();
        let line = serde_json::json!({"type": "tool.execution_complete", "data": big}).to_string();
        rec.event(&line);
        rec.event(r#"{"type":"small"}"#);
        drop(rec);
        let saved = std::fs::read_to_string(out.join("job-2-1.txt")).unwrap();
        assert_eq!(saved, line);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_events_drop_deltas_but_keep_final_messages_and_tool_events() {
        let dir = scratch();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = open_turn_with_relay(&dir, "delta-job", "alice", "task", Some(tx)).unwrap();
        for kind in [
            "assistant.tool_call_delta",
            "assistant.streaming_delta",
            "assistant.message_delta",
            "assistant.reasoning_delta",
            "streaming_delta",
        ] {
            rec.event(
                &serde_json::json!({"type":kind,"data":"x".repeat(SPILL_BYTES + 1)}).to_string(),
            );
        }
        assert_eq!(rec.n.load(Ordering::Relaxed), 0);
        assert_eq!(rec.spills.load(Ordering::Relaxed), 0);
        assert!(rx.try_recv().is_err());
        let kinds = [
            "assistant.message",
            "tool.execution_start",
            "tool.execution_complete",
            "external_tool.requested",
            "external_tool.completed",
            "tool_use",
            "tool_result",
        ];
        let mut expected = String::new();
        for kind in kinds {
            let line = serde_json::json!({"type":kind,"data":{"content":"kept"}}).to_string();
            rec.event(&line);
            expected.push_str(&line);
            expected.push('\n');
        }
        drop(rec);
        let path = std::fs::read_dir(dir.join("log/t"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let body = std::fs::read_to_string(path).unwrap();
        assert_eq!(body.split_once("\n--- events\n").unwrap().1, expected);
        let mut relayed = String::new();
        while let Ok(chunk) = rx.try_recv() {
            relayed.push_str(&chunk);
        }
        assert_eq!(relayed, format!("\n--- events\n{expected}"));
        assert!(!dir.join("log/out").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn archive_events_summarize_prompt_copies_without_spilling_or_changing_prompt_section() {
        let dir = scratch();
        let rec = open_turn(&dir, "prompt-job", "alice", "task").unwrap();
        let prompt = format!("HEAD{}TAIL", "中🦀".repeat(SPILL_BYTES / 4));
        rec.section("prompt bot", &prompt);
        let mut lines = Vec::new();
        for kind in [
            "hook.start",
            "user.message",
            "system.message",
            "model.message",
            "messages_snapshot",
            "session.messages_snapshot",
        ] {
            for content in [&prompt[..], &prompt[..floor_char(&prompt, 8192)]] {
                let line = serde_json::json!({"type":kind,"data":{"content":content}}).to_string();
                rec.event(&line);
                lines.push(line);
            }
        }
        drop(rec);
        let path = std::fs::read_dir(dir.join("log/t"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let body = std::fs::read_to_string(path).unwrap();
        let (before, events) = body.split_once("\n--- events\n").unwrap();
        assert_eq!(
            before.split_once("\n--- prompt bot\n").unwrap().1,
            format!("{prompt}\n")
        );
        assert_eq!(body.matches(&prompt).count(), 1);
        assert!(!dir.join("log/out").exists());
        let archived: Vec<serde_json::Value> = events
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(archived.len(), lines.len());
        for (event, line) in archived.iter().zip(lines) {
            let original: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["type"], original["type"]);
            assert!(event.get("data").is_none());
            assert!(event.get("rumi_spilled").is_none());
            let summary = &event["rumi_prompt"];
            assert_eq!(summary["bytes"], line.len());
            assert_eq!(
                summary["sha256"],
                format!("{:x}", Sha256::digest(line.as_bytes()))
            );
            let head = summary["head"].as_str().unwrap();
            let tail = summary["tail"].as_str().unwrap();
            assert!(line.starts_with(head) && line.ends_with(tail));
            assert!(!head.is_empty() && !tail.is_empty());
            assert!(event.to_string().len() < 8 * 1024);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turn_names_sort_by_time_and_distinguish_jobs() {
        let mut names = [
            turn_name(10, "aa-1"),
            turn_name(9, "zz-1"),
            turn_name(10, "bb-2"),
        ];
        names.sort();
        assert_eq!(
            names,
            [
                "00000000000000000009-zz-1",
                "00000000000000000010-aa-1",
                "00000000000000000010-bb-2",
            ]
        );
        let dir = scratch();
        let before = now_ms();
        let rec = open_turn(&dir, "aa-1", "ada", "first").unwrap();
        rec.section("result", "first result");
        drop(rec);
        let files: Vec<_> = std::fs::read_dir(dir.join("log/t"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(files.len(), 1);
        let hit = parse_hit(&index_lines(&dir)[0]).unwrap();
        assert!((before..=now_ms()).contains(&hit.ts));
        assert_eq!(files[0], turn_name(hit.ts, "aa-1"));

        // A retry must find its original file even beyond the prompt's index tail.
        let mut index = OpenOptions::new()
            .append(true)
            .open(dir.join("log/index"))
            .unwrap();
        for n in 0..200 {
            writeln!(index, "{} bb-{n} bea {}", hit.ts + 1, "x".repeat(80)).unwrap();
        }
        drop(index);
        let rec = open_turn(&dir, "aa-1", "ada", "retry").unwrap();
        rec.section("result", "second result");
        drop(rec);
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 1);
        let body = read_turn(&dir, hit.ts, "aa-1").unwrap();
        assert!(body.contains("first result"), "{body}");
        assert!(body.contains("second result"), "{body}");
        assert_eq!(body.matches("first\n").count(), 1, "{body}");
        let latest = index_lines(&dir);
        assert_eq!(parse_hit(latest.last().unwrap()).unwrap().id, "bb-199");
        assert_eq!(
            std::fs::read_to_string(dir.join("log/index"))
                .unwrap()
                .lines()
                .count(),
            201
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn repeated_open_turn_writes_one_file_and_one_index_row_even_after_cold_start() {
        let dir = scratch();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let rec = open_turn(&dir, "aa-1", "ada", "first").unwrap();
                    rec.append_raw("chunk\n");
                });
            }
        });
        let index = std::fs::read_to_string(dir.join("log/index")).unwrap();
        assert_eq!(index.lines().count(), 1);
        let hit = parse_hit(index.trim_end()).unwrap();
        turn_ts_cache().lock().unwrap().by_dir.remove(&dir);
        let rec = open_turn(&dir, "aa-1", "bea", "retry").unwrap();
        rec.append_raw("after restart\n");
        drop(rec);
        assert_eq!(
            std::fs::read_to_string(dir.join("log/index")).unwrap(),
            index
        );
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 1);
        let body = read_turn(&dir, hit.ts, "aa-1").unwrap();
        assert_eq!(body.matches("chunk\n").count(), 8);
        assert!(body.contains("after restart"), "{body}");
        assert_eq!(body.matches("aa-1 ada first").count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_processes_open_turn_only_once() {
        const CHILD_DIR: &str = "RUMI_ARCHIVE_TEST_CHILD_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let rec = open_turn(Path::new(&dir), "aa-1", "ada", "first").unwrap();
            rec.append_raw("child\n");
            return;
        }
        let dir = scratch();
        let children: Vec<_> = (0..8)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "agent::archive::tests::concurrent_processes_open_turn_only_once",
                        "--test-threads=1",
                    ])
                    .env(CHILD_DIR, &dir)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let index = std::fs::read_to_string(dir.join("log/index")).unwrap();
        assert_eq!(index.lines().count(), 1);
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 1);
        let hit = parse_hit(index.trim_end()).unwrap();
        let body = read_turn(&dir, hit.ts, "aa-1").unwrap();
        assert_eq!(body.matches("child\n").count(), 8);
        assert_eq!(body.matches("aa-1 ada first").count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incremental_index_scan_keeps_first_new_row_and_retries_partial_tail() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log/t")).unwrap();
        std::fs::write(dir.join("log/index"), "10 aa-1 ada first\n").unwrap();
        drop(open_turn(&dir, "aa-1", "ada", "retry").unwrap());
        let mut index = OpenOptions::new()
            .append(true)
            .open(dir.join("log/index"))
            .unwrap();
        write!(index, "20 bb-2 bea sec").unwrap();
        index.flush().unwrap();
        {
            let _g = index_mu().lock().unwrap();
            assert_eq!(turn_ts_cache_lookup(&dir, "bb-2").unwrap(), None);
        }
        writeln!(index, "ond").unwrap();
        index.flush().unwrap();
        drop(index);
        std::fs::write(dir.join("log/t").join(turn_name(20, "bb-2")), "old\n").unwrap();
        let before = std::fs::read(dir.join("log/index")).unwrap();
        drop(open_turn(&dir, "bb-2", "bea", "retry").unwrap());
        assert_eq!(std::fs::read(dir.join("log/index")).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 2);
        assert_eq!(index_scan_count_for(&dir), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_index_keeps_first_timestamp_and_historical_files_readable() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log/t")).unwrap();
        let index = "10 aa-1 ada first\n20 bb-2 bea second\n30 aa-1 ada retry\n";
        std::fs::write(dir.join("log/index"), index).unwrap();
        let first = dir.join("log/t").join(turn_name(10, "aa-1"));
        let later = dir.join("log/t").join(turn_name(30, "aa-1"));
        std::fs::write(&first, "FIRST\n").unwrap();
        std::fs::write(&later, "LATER\n").unwrap();
        let rec = open_turn(&dir, "aa-1", "ada", "again").unwrap();
        rec.append_raw("NEW\n");
        drop(rec);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "FIRST\nNEW\n");
        assert_eq!(std::fs::read_to_string(&later).unwrap(), "LATER\n");
        assert_eq!(
            std::fs::read_to_string(dir.join("log/index")).unwrap(),
            index
        );
        assert_eq!(read_turn(&dir, 10, "aa-1").unwrap(), "FIRST\nNEW\n");
        assert_eq!(read_turn(&dir, 30, "aa-1").unwrap(), "LATER\n");
        let note = prompt_note(Some(&dir), "上一轮日志", "bb-2");
        assert!(note.contains("ada：retry（aa-1）"), "{note}");
        assert!(note.contains("LATER"), "{note}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_index_does_not_create_a_new_turn_file() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log/index")).unwrap();
        assert!(open_turn(&dir, "aa-1", "ada", "retry").is_none());
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn index_scan_count_for(dir: &Path) -> usize {
        let cache = turn_ts_cache().lock().unwrap();
        cache
            .by_dir
            .get(dir)
            .map(|entry| entry.scan_count)
            .unwrap_or(0)
    }

    #[test]
    fn open_turn_reuses_cached_index_lookup_for_same_id() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log/t")).unwrap();
        let mut index = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("log/index"))
            .unwrap();
        writeln!(index, "10 aa-1 ada first").unwrap();
        for n in 0..30_000u32 {
            writeln!(index, "{} bb-{n} bea {}", 11 + n as u64, "x".repeat(40)).unwrap();
        }
        drop(index);

        let before = index_scan_count_for(&dir);
        drop(open_turn(&dir, "aa-1", "ada", "chunk-1").unwrap());
        drop(open_turn(&dir, "aa-1", "ada", "chunk-2").unwrap());
        let after = index_scan_count_for(&dir);
        assert_eq!(after - before, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_turns_remain_readable_and_appendable() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log/t")).unwrap();
        std::fs::write(dir.join("log/t/aa-1"), "old result\n").unwrap();
        std::fs::write(dir.join("log/index"), "10 aa-1 ada old ask\n").unwrap();
        let note = prompt_note(Some(&dir), "上一轮日志", "bb-2");
        assert!(note.contains("old result"), "{note}");
        let rec = open_turn(&dir, "aa-1", "ada", "retry").unwrap();
        rec.section("result", "new result");
        drop(rec);
        let body = std::fs::read_to_string(dir.join("log/t/aa-1")).unwrap();
        assert!(body.contains("old result"), "{body}");
        assert!(body.contains("new result"), "{body}");
        assert_eq!(std::fs::read_dir(dir.join("log/t")).unwrap().count(), 1);
        assert!(read_turn(&dir, 10, "../outside").is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn chat_line_escapes_and_skips_live_status() {
        let dir = scratch();
        keep(
            &dir,
            &Hist::Msg {
                id: "m".into(),
                scope: Scope::Room,
                from: "ada".into(),
                to: None,
                text: "a\nb".into(),
                ts: now_ms(),
            },
        );
        keep(
            &dir,
            &Hist::Prog {
                job_id: "j".into(),
                scope: Scope::Room,
                asker: "ada".into(),
                runner: "ada".into(),
                to: None,
                phase: Phase::Thinking,
                text: "正在思考中".into(),
                ts: now_ms(),
            },
        );
        keep(
            &dir,
            &Hist::Prog {
                job_id: "n".into(),
                scope: Scope::Room,
                asker: "ada".into(),
                runner: "ada".into(),
                to: None,
                phase: Phase::Note,
                text: "先看输入框".into(),
                ts: now_ms(),
            },
        );
        let chat = std::fs::read_to_string(dir.join("log/chat")).unwrap();
        assert!(chat.contains("\\n"), "{chat}");
        assert!(!chat.contains("正在思考中"), "{chat}");
        assert!(!chat.contains("先看输入框"), "{chat}");
        assert!(chat.lines().count() == 1, "{chat}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_line_roundtrip_leaves_chat_and_hist_alone() {
        let dir = scratch();
        std::fs::create_dir_all(dir.join("log")).unwrap();
        std::fs::write(dir.join("log/chat"), "keep\n").unwrap();
        std::fs::write(dir.join("hist.json"), b"{}\n").unwrap();
        append_job(
            &dir,
            10,
            "aa-1",
            "Grok Bot",
            "mac",
            "inflight",
            "修一下\n登录\t加急",
            "",
            "",
            0,
        );
        append_job(
            &dir,
            20,
            "aa-1",
            "Grok Bot",
            "mac",
            "done",
            "修一下\n登录\t加急",
            "改好了\\",
            "",
            0,
        );
        append_job(&dir, 30, "../x", "ada", "mac", "done", "no", "", "", 0);
        append_job(&dir, 40, "bb-2", "ada", "mac", "", "no phase", "", "", 0);
        let lines = read_job_lines(&dir);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0].phase, "inflight");
        assert_eq!(lines[0].task, "修一下\n登录\t加急");
        assert_eq!(lines[1].ts, 20);
        assert_eq!(lines[1].result, "改好了\\");
        assert_eq!(
            std::fs::read_to_string(dir.join("log/chat")).unwrap(),
            "keep\n"
        );
        assert_eq!(std::fs::read(dir.join("hist.json")).unwrap(), b"{}\n");
        let fresh = scratch();
        append_job(
            &fresh,
            1,
            "cc-3",
            "ada",
            "mac",
            "queued",
            "只这一条",
            "",
            "aa-1",
            2,
        );
        let chained = read_job_lines(&fresh);
        assert_eq!(chained.len(), 1, "{chained:?}");
        assert_eq!(chained[0].parent, "aa-1");
        assert_eq!(chained[0].iter, 2);
        assert!(!fresh.join("log/chat").exists());
        assert!(!fresh.join("hist.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&fresh);
    }

    #[test]
    fn asked_prior_excerpt_drops_the_middle() {
        let dir = scratch();
        let a = open_turn(&dir, "aa-1", "ada", "第一句").unwrap();
        let mid = "MIDDLE-TOKEN-SHOULD-DROP";
        let body = format!("{}{mid}{}", "H".repeat(2_000), "T".repeat(2_000));
        a.section("result", &body);
        drop(a);
        let _b = open_turn(&dir, "bb-2", "bea", "第二句").unwrap();
        let asked = prompt_note(Some(&dir), "把留档给我", "bb-2");
        let mark = "上一轮摘录:\n";
        let at = asked.find(mark).expect(&asked);
        let after = &asked[at + mark.len()..];
        let excerpt = after;
        assert!(
            excerpt.chars().count() <= crate::agent::prompt::PRIOR_BODY_CHARS + 1,
            "{}",
            excerpt.chars().count()
        );
        assert!(excerpt.contains('…'), "{excerpt}");
        assert!(!excerpt.contains(mid), "{excerpt}");
        assert!(
            excerpt.contains("aa-1") || asked.contains("aa-1"),
            "{asked}"
        );
        assert!(asked.contains("ada：第一句（aa-1）"), "{asked}");
        assert!(!asked.contains("bea：第二句"), "{asked}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
