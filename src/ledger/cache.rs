//! Cached dispatch reads for Hub and TUI. Other CLI readers read directly from disk.

use super::{run::Ev, task::TaskRecord, JobRecord};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

pub(crate) type Stamp = (u64, Option<SystemTime>);
const JOB_TAIL_BYTES: usize = 256;

pub(super) fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()))
}

#[derive(Default)]
pub(super) struct State {
    pub records: HashMap<String, TaskRecord>,
    bytes: HashMap<String, u64>,
    pub owners: HashMap<String, String>,
    pub plans: HashMap<String, Vec<rumi_core::protocol::Todo>>,
    events: HashMap<String, Vec<Ev>>,
    rows: HashMap<String, JobRecord>,
    files: HashMap<PathBuf, Option<Stamp>>,
    jobs: JobCursor,
}

type Cache = Arc<Mutex<State>>;

#[derive(Default)]
struct JobCursor {
    offset: u64,
    /// 未闭合（无换行）的末尾；补齐后再尝试解析。
    carry: Vec<u8>,
    /// offset 前一段尾巴，用于校验「仍是同一前缀」后才增量解析。
    tail: Vec<u8>,
}

fn stores() -> &'static Mutex<HashMap<PathBuf, Cache>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Cache>>> = OnceLock::new();
    STORES.get_or_init(Mutex::default)
}

fn tui_stores() -> &'static Mutex<HashMap<PathBuf, Cache>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Cache>>> = OnceLock::new();
    STORES.get_or_init(Mutex::default)
}

pub(crate) struct TuiJobsCache(PathBuf);

impl TuiJobsCache {
    pub(crate) async fn open(data: PathBuf) -> std::io::Result<Self> {
        tokio::task::spawn_blocking(move || Self::load(data))
            .await
            .map_err(std::io::Error::other)
    }

    fn load(data: PathBuf) -> Self {
        let state = State::load_archive(&data, None);
        tui_stores()
            .lock()
            .unwrap()
            .insert(data.clone(), Arc::new(Mutex::new(state)));
        Self(data)
    }
}

impl Drop for TuiJobsCache {
    fn drop(&mut self) {
        tui_stores().lock().unwrap().remove(&self.0);
    }
}

pub(super) fn with<T>(data: &Path, f: impl FnOnce(&mut State) -> T) -> Option<T> {
    let cache = stores().lock().unwrap().get(data).cloned()?;
    let mut state = cache.lock().unwrap();
    Some(f(&mut state))
}

pub(crate) struct HistoryReplay {
    version: Option<Stamp>,
    events: Vec<Ev>,
}

impl HistoryReplay {
    pub(crate) fn capture(data: &Path) -> Self {
        Self {
            version: stamp(&data.join("hist.json")),
            events: Vec::new(),
        }
    }

    pub(crate) fn collect<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a rumi_core::protocol::Hist>,
    ) {
        self.events = super::run::history_events(items);
    }
}

impl State {
    fn load_archive(data: &Path, replay: Option<HistoryReplay>) -> Self {
        let mut state = Self::default();
        let jobs = data.join("log/jobs");
        let hist = data.join("hist.json");
        let jobs_version = stamp(&jobs);
        state.files.insert(jobs, jobs_version);
        let hist_version = stamp(&hist);
        state.files.insert(hist, hist_version);
        let events = match replay {
            Some(replay) if replay.version == hist_version => replay.events,
            _ => super::run::hist_events(data),
        };
        for event in events {
            super::run::push_ev(&mut state.events, event);
        }
        rebuild_jobs_full(data, &mut state, jobs_version);
        state
    }

    pub(super) fn row_or_snapshot(&self, id: &str) -> Option<JobRecord> {
        self.rows.get(id).cloned().or_else(|| {
            let record = self.records.get(id).filter(|record| !record.deleted)?;
            Some(super::run::snapshot_root(record.clone(), |job| {
                self.rows.contains_key(job)
            }))
        })
    }

    pub(super) fn job_result(&self, id: &str) -> Option<&str> {
        self.rows
            .get(id)
            .map(|row| row.result.as_str())
            .or_else(|| {
                self.records
                    .get(id)
                    .filter(|record| !record.deleted)
                    .map(|record| record.result.as_str())
            })
    }

    fn record(&mut self, rec: TaskRecord) {
        self.bytes.remove(&rec.id);
        self.records.insert(rec.id.clone(), rec);
    }

    pub(super) fn context_bytes(&mut self, id: &str) -> Option<u64> {
        if let Some(&bytes) = self.bytes.get(id) {
            return Some(bytes);
        }
        let bytes = super::context::measured_bytes(self.records.get(id)?);
        self.bytes.insert(id.into(), bytes);
        Some(bytes)
    }

    fn fold(&mut self, id: &str) {
        let events = self.events.get_mut(id).unwrap();
        events.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.rank.cmp(&b.rank)));
        self.rows.insert(id.into(), super::run::fold(id, events));
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for id in self.events.keys().cloned().collect::<Vec<_>>() {
            self.fold(&id);
        }
    }
}

#[cfg(test)]
pub(crate) fn enable(data: &Path) {
    enable_with_history(data, None);
}

pub(crate) fn enable_with_history(data: &Path, replay: Option<HistoryReplay>) {
    let mut registry = stores().lock().unwrap();
    if registry.contains_key(data) {
        return;
    }
    let mut state = State::load_archive(data, replay);
    for record in super::task::all_disk(data) {
        state.record(record);
    }
    for path in task_files(data) {
        state.files.insert(path.clone(), stamp(&path));
        if path.parent() == Some(data.join("log/task/job").as_path()) {
            if let (Some(id), Ok(owner)) = (path.file_name(), std::fs::read_to_string(&path)) {
                state
                    .owners
                    .insert(id.to_string_lossy().into(), owner.trim().into());
            }
        } else if path.parent() == Some(data.join("log/plan").as_path()) {
            if let Some(id) = path.file_stem().and_then(|id| id.to_str()) {
                state
                    .plans
                    .insert(id.into(), super::plan::load_plan_disk(data, id));
            }
        }
    }
    let cache = Arc::new(Mutex::new(state));
    registry.insert(data.to_path_buf(), cache.clone());
    drop(registry);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let data = data.to_path_buf();
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let data = data.clone();
                let cache = cache.clone();
                if !data.is_dir() {
                    stores().lock().unwrap().remove(&data);
                    return;
                }
                if let Err(error) =
                    tokio::task::spawn_blocking(move || refresh(&data, &cache)).await
                {
                    crate::log_err_here(&format!("任务缓存刷新失败：{error}"));
                    return;
                }
            }
        });
    }
}

fn task_files(data: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for dir in ["log/task", "log/task/job", "log/plan"] {
        if let Ok(entries) = std::fs::read_dir(data.join(dir)) {
            paths.extend(
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        dir == "log/task/job" || path.extension().is_some_and(|ext| ext == "json")
                    }),
            );
        }
    }
    paths
}

fn refresh(data: &Path, cache: &Cache) {
    let mut state = cache.lock().unwrap();
    let current: HashMap<_, _> = task_files(data)
        .into_iter()
        .chain([data.join("log/jobs"), data.join("hist.json")])
        .map(|path| {
            let version = stamp(&path);
            (path, version)
        })
        .collect();
    let changed: HashSet<_> = current
        .keys()
        .chain(state.files.keys())
        .filter(|path| current.get(*path) != state.files.get(*path))
        .cloned()
        .collect();
    let mut archive_changed = false;
    let mut history_changed = false;
    let jobs_path = data.join("log/jobs");
    for path in changed {
        if path == jobs_path {
            archive_changed = true;
        } else if path == data.join("hist.json") {
            history_changed = true;
        } else if path.parent() == Some(data.join("log/task").as_path()) {
            if let Some(id) = path.file_stem().and_then(|id| id.to_str()) {
                if let Some(rec) = super::task::load_disk(data, id) {
                    state.record(rec);
                } else {
                    state.records.remove(id);
                    state.bytes.remove(id);
                }
            }
        } else if path.parent() == Some(data.join("log/plan").as_path()) {
            if let Some(id) = path.file_stem().and_then(|id| id.to_str()) {
                state
                    .plans
                    .insert(id.into(), super::plan::load_plan_disk(data, id));
            }
        } else if let Some(id) = path.file_name().and_then(|id| id.to_str()) {
            match std::fs::read_to_string(&path) {
                Ok(owner) => {
                    state.owners.insert(id.into(), owner.trim().into());
                }
                Err(_) => {
                    state.owners.remove(id);
                }
            }
        }
    }
    if archive_changed {
        let next = current.get(&jobs_path).copied().flatten();
        refresh_jobs(data, &mut state, next);
        if history_changed {
            refresh_history(data, &mut state);
        }
    } else if history_changed {
        refresh_history(data, &mut state);
    }
    state.files = current;
}

pub(super) fn saved(data: &Path, rec: TaskRecord) {
    with(data, |state| {
        let path = data.join("log/task").join(format!("{}.json", rec.id));
        state.files.insert(path.clone(), stamp(&path));
        state.record(rec);
    });
}

pub(super) fn fresh_record(data: &Path, id: &str) -> Option<Option<TaskRecord>> {
    with(data, |state| {
        let path = data.join("log/task").join(format!("{id}.json"));
        let version = stamp(&path);
        if state.files.get(&path).copied().flatten() == version {
            Some(state.records.get(id).cloned())
        } else {
            None
        }
    })
    .flatten()
}

pub(super) fn linked(data: &Path, job: &str, task: &str) {
    with(data, |state| {
        state.owners.insert(job.into(), task.into());
        let path = data.join("log/task/job").join(job);
        state.files.insert(path.clone(), stamp(&path));
    });
}

pub(super) fn planned(data: &Path, job: &str, items: &[rumi_core::protocol::Todo]) {
    with(data, |state| {
        state.plans.insert(job.into(), items.to_vec());
        let path = data.join("log/plan").join(format!("{job}.json"));
        state.files.insert(path.clone(), stamp(&path));
    });
}

pub(super) fn persisted(
    data: &Path,
    event: Ev,
    write: impl FnOnce(&Ev) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut pending = Some((event, write));
    if let Some(result) = with(data, |state| {
        let path = data.join("log/jobs");
        let (event, write) = pending.take().unwrap();
        write(&event)?;
        // 事件是追加进已存在的文件，目录条目与 mtime 都不变；拿目录 stamp 当门禁会把这次写入
        // 判成"没发生"，缓存 rows 缺行 → resume/start 报「任务链不完整」。写入已完成即入账。
        let after = stamp(&path);
        let id = event.id.clone();
        state.events.entry(id.clone()).or_default().push(event);
        state.fold(&id);
        if let Some((offset, _)) = after {
            state.jobs.offset = offset;
            state.jobs.tail = read_tail(&path, offset);
            state.jobs.carry.clear();
        }
        state.files.insert(path, after);
        Ok(())
    }) {
        return result;
    }
    let (event, write) = pending.expect("no cache write was attempted");
    write(&event)
}

pub(super) fn read_rows<T>(
    data: &Path,
    project: impl Fn(&HashMap<String, JobRecord>) -> T,
) -> Option<T> {
    if let Some(rows) = with(data, |state| project(&state.rows)) {
        return Some(rows);
    }
    // Keep the TUI cache separate: this process must observe writes by the hub and
    // runners, rather than marking those bytes as read when it writes an event itself.
    let cache = tui_stores().lock().unwrap().get(data).cloned()?;
    let mut state = cache.lock().unwrap();
    let jobs = data.join("log/jobs");
    let hist = data.join("hist.json");
    let next_jobs = stamp(&jobs);
    let next_hist = stamp(&hist);
    if state.files.insert(jobs, next_jobs) != Some(next_jobs) {
        refresh_jobs(data, &mut state, next_jobs);
    }
    if state.files.insert(hist, next_hist) != Some(next_hist) {
        refresh_history(data, &mut state);
    }
    Some(project(&state.rows))
}

fn refresh_jobs(data: &Path, state: &mut State, next: Option<Stamp>) {
    let path = data.join("log/jobs");
    let Some((next_len, _)) = next else {
        rebuild_jobs_full(data, state, None);
        return;
    };
    if state.jobs.offset > 0 && can_incremental(&path, &state.jobs, next_len) {
        if let Ok(delta) = read_range(&path, state.jobs.offset, next_len) {
            let mut lines = parse_chunk(&mut state.jobs.carry, &delta);
            parse_carry_line(&mut lines, &mut state.jobs.carry);
            let mut changed_ids = HashSet::new();
            for line in lines {
                let ev = super::run::line_ev(line);
                changed_ids.insert(ev.id.clone());
                super::run::push_ev(&mut state.events, ev);
            }
            for id in changed_ids {
                state.fold(&id);
            }
            state.jobs.offset = next_len;
            state.jobs.tail = read_tail(&path, next_len);
            return;
        }
    }
    rebuild_jobs_full(data, state, next);
}

fn refresh_history(data: &Path, state: &mut State) {
    let mut affected = HashSet::new();
    for (id, events) in &mut state.events {
        let before = events.len();
        events.retain(|event| event.rank != 0);
        if events.len() != before {
            affected.insert(id.clone());
        }
    }
    for event in super::run::hist_events(data) {
        affected.insert(event.id.clone());
        super::run::push_ev(&mut state.events, event);
    }
    for id in affected {
        if state.events[&id].is_empty() {
            state.events.remove(&id);
            state.rows.remove(&id);
        } else {
            state.fold(&id);
        }
    }
}

fn rebuild_jobs_full(data: &Path, state: &mut State, version: Option<Stamp>) {
    for events in state.events.values_mut() {
        events.retain(|event| event.rank == 0);
    }
    state.events.retain(|_, events| !events.is_empty());
    state.jobs = match version {
        None => JobCursor::default(),
        Some((limit, _)) => match stream_jobs(&data.join("log/jobs"), limit, &mut state.events) {
            Ok(cursor) => cursor,
            Err(error) => {
                for events in state.events.values_mut() {
                    events.retain(|event| event.rank == 0);
                }
                state.events.retain(|_, events| !events.is_empty());
                crate::log_err(data, &format!("读取任务日志失败：{error}"));
                JobCursor::default()
            }
        },
    };
    state.rebuild_rows();
}

fn stream_jobs(
    path: &Path,
    limit: u64,
    events: &mut HashMap<String, Vec<Ev>>,
) -> std::io::Result<JobCursor> {
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file.take(limit));
    let mut offset = 0;
    let mut carry = Vec::new();
    loop {
        let count = reader.read_until(b'\n', &mut carry)?;
        offset += count as u64;
        if count == 0 {
            break;
        }
        let complete = carry.last() == Some(&b'\n');
        let raw = carry.strip_suffix(b"\n").unwrap_or(&carry);
        if let Some(line) = parse_line(raw) {
            super::run::push_ev(events, super::run::line_ev(line));
            carry.clear();
        } else if complete {
            carry.clear();
        }
    }
    let mut file = reader.into_inner().into_inner();
    let tail_len = offset.min(JOB_TAIL_BYTES as u64);
    let mut tail = vec![0; tail_len as usize];
    file.seek(SeekFrom::Start(offset - tail_len))?;
    file.read_exact(&mut tail)?;
    Ok(JobCursor {
        offset,
        carry,
        tail,
    })
}

fn parse_chunk(carry: &mut Vec<u8>, chunk: &[u8]) -> Vec<crate::agent::archive::JobLine> {
    if chunk.is_empty() && carry.is_empty() {
        return Vec::new();
    }
    let mut merged = Vec::with_capacity(carry.len() + chunk.len());
    merged.extend_from_slice(carry);
    merged.extend_from_slice(chunk);
    carry.clear();
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, byte) in merged.iter().enumerate() {
        if *byte != b'\n' {
            continue;
        }
        let mut line = &merged[start..idx];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len().saturating_sub(1)];
        }
        if let Some(row) = parse_line(line) {
            out.push(row);
        }
        start = idx + 1;
    }
    if start < merged.len() {
        carry.extend_from_slice(&merged[start..]);
    }
    out
}

fn parse_carry_line(lines: &mut Vec<crate::agent::archive::JobLine>, carry: &mut Vec<u8>) {
    if let Some(row) = parse_line(carry) {
        lines.push(row);
        carry.clear();
    }
}

fn parse_line(raw: &[u8]) -> Option<crate::agent::archive::JobLine> {
    if raw.is_empty() {
        return None;
    }
    let text = match crate::agent::archive::job_log_utf8(raw) {
        Some(text) => std::borrow::Cow::Borrowed(text),
        None => String::from_utf8_lossy(raw),
    };
    crate::agent::archive::parse_job_line(text.trim_end_matches('\r'))
}

fn can_incremental(path: &Path, cursor: &JobCursor, next_len: u64) -> bool {
    // The stamp changed; an unchanged length can hide a rewrite before the tail.
    if next_len <= cursor.offset {
        return false;
    }
    if cursor.offset == 0 {
        return true;
    }
    if cursor.tail.is_empty() {
        return true;
    }
    let start = cursor.offset.saturating_sub(cursor.tail.len() as u64);
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut probe = vec![0u8; cursor.tail.len()];
    if file.read_exact(&mut probe).is_err() {
        return false;
    }
    probe == cursor.tail
}

fn read_range(path: &Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    if end <= start {
        return Ok(Vec::new());
    }
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut chunk = Vec::with_capacity((end - start) as usize);
    file.take(end - start).read_to_end(&mut chunk)?;
    Ok(chunk)
}

fn read_tail(path: &Path, end: u64) -> Vec<u8> {
    let Ok(bytes) = read_range(path, end.saturating_sub(JOB_TAIL_BYTES as u64), end) else {
        return Vec::new();
    };
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{query, JobQuery};
    use std::fs::{self, FileTimes, OpenOptions};
    use std::io::Write;
    use std::time::Duration;

    const INITIAL: &str = "100\tfirst\towner\trunner\tqueued\tDo work\t\t\t\ttask\troom\t\n";
    const DONE: &str = "200\tfirst\towner\trunner\tdone\tDo work\tOK\t\t\ttask\troom\t\n";
    const REPLACEMENT: &str = "100\tother\towner\trunner\tqueued\tDo work\t\t\t\ttask\troom\t\n";

    #[test]
    fn job_replay_preserves_invalid_utf8_replacement_and_crlf() {
        let row = parse_line(b"100\tfirst\towner\trunner\tdone\tWork \xff\tOK\r").unwrap();
        assert_eq!(row.task, "Work \u{fffd}");
        assert_eq!(row.result, "OK");
    }

    #[test]
    fn startup_history_replays_progress_but_rereads_if_the_file_changed() {
        let fixture = Fixture::new("history-replay", "");
        let path = fixture.data.join("hist.json");
        let history = |id: &str| {
            serde_json::json!({
                "room": [{
                    "t": "prog", "job_id": id, "asker": "owner", "runner": "runner",
                    "phase": "done", "scope": "room", "text": "finished", "ts": 100,
                }],
            })
        };
        let initial = history("first");
        fs::write(&path, initial.to_string()).unwrap();
        let mut replay = HistoryReplay::capture(&fixture.data);
        let items: Vec<rumi_core::protocol::Hist> =
            serde_json::from_value(initial["room"].clone()).unwrap();
        replay.collect(&items);
        let mut seed = HistoryReplay::capture(&fixture.data);
        seed.collect(&items);
        seed.events[0].result = "in-memory replay".into();
        let state = State::load_archive(&fixture.data, Some(seed));
        assert_eq!(state.rows["first"].result, "in-memory replay");

        fs::write(&path, history("replacement").to_string()).unwrap();
        let state = State::load_archive(&fixture.data, Some(replay));
        assert!(!state.rows.contains_key("first"));
        assert_eq!(state.rows["replacement"].result, "finished");
        fs::remove_file(path).unwrap();
    }

    struct Fixture {
        data: PathBuf,
        jobs: PathBuf,
        cache: Cache,
    }

    impl Fixture {
        fn new(name: &str, contents: &str) -> Self {
            let data =
                std::env::temp_dir().join(format!("rumi-jobs-{name}-{}", std::process::id()));
            fs::create_dir(&data).unwrap();
            let jobs = data.join("log/jobs");
            fs::create_dir(jobs.parent().unwrap()).unwrap();
            fs::write(&jobs, contents).unwrap();
            enable(&data);
            let cache = stores().lock().unwrap().get(&data).unwrap().clone();
            Self { data, jobs, cache }
        }

        fn refresh(&self) {
            refresh(&self.data, &self.cache);
            let mut cached: Vec<_> =
                read_rows(&self.data, |rows| rows.values().cloned().collect()).unwrap();
            cached.sort_by(|a, b| a.id.cmp(&b.id));
            let mut disk: Vec<_> = super::super::run::archive_events(&self.data)
                .into_iter()
                .map(|(id, mut events)| {
                    events.sort_by_key(|ev| (ev.ts, ev.rank));
                    super::super::run::fold(&id, &events)
                })
                .collect();
            disk.sort_by(|a, b| a.id.cmp(&b.id));
            assert_eq!(cached, disk);
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            stores().lock().unwrap().remove(&self.data);
            fs::remove_file(&self.jobs).unwrap();
            fs::remove_dir(self.jobs.parent().unwrap()).unwrap();
            fs::remove_dir(&self.data).unwrap();
        }
    }

    #[test]
    fn context_size_is_recomputed_after_a_record_is_replaced() {
        let mut state = State::default();
        let mut record = TaskRecord {
            id: "task".into(),
            goal: "initial goal".into(),
            ..Default::default()
        };
        state.record(record.clone());
        assert!(state.bytes.is_empty());
        let before = state.context_bytes("task").unwrap();
        record.goal.push_str(" with new details");
        state.record(record.clone());
        let after = state.context_bytes("task").unwrap();
        assert_ne!(before, after);
        assert_eq!(after, super::super::context::measured_bytes(&record));
    }

    #[test]
    fn jobs_append_advances_cursor_and_folds_new_event() {
        let fixture = Fixture::new("append", INITIAL);
        let offset = fixture.cache.lock().unwrap().jobs.offset;
        OpenOptions::new()
            .append(true)
            .open(&fixture.jobs)
            .unwrap()
            .write_all(DONE.as_bytes())
            .unwrap();
        let len = fs::metadata(&fixture.jobs).unwrap().len();
        assert!(can_incremental(
            &fixture.jobs,
            &fixture.cache.lock().unwrap().jobs,
            len
        ));

        fixture.refresh();

        let state = fixture.cache.lock().unwrap();
        assert_eq!(state.jobs.offset, offset + DONE.len() as u64);
        assert_eq!(state.rows["first"].phase, "done");
        assert_eq!(state.rows["first"].result, "OK");
    }

    #[test]
    fn jobs_loaded_at_start_keep_an_incomplete_line_for_the_next_append() {
        let split = DONE.find("owner").unwrap();
        let fixture = Fixture::new("startup-partial", &format!("{INITIAL}{}", &DONE[..split]));
        {
            let state = fixture.cache.lock().unwrap();
            assert_eq!(state.rows["first"].phase, "queued");
            assert_eq!(state.jobs.carry, DONE[..split].as_bytes());
        }
        OpenOptions::new()
            .append(true)
            .open(&fixture.jobs)
            .unwrap()
            .write_all(&DONE.as_bytes()[split..])
            .unwrap();

        fixture.refresh();

        let state = fixture.cache.lock().unwrap();
        assert_eq!(state.rows["first"].phase, "done");
        assert_eq!(state.events["first"].len(), 2);
        assert!(state.jobs.carry.is_empty());
    }

    #[test]
    fn jobs_truncate_rebuilds_without_removed_events() {
        let fixture = Fixture::new("truncate", &format!("{INITIAL}{DONE}"));
        OpenOptions::new()
            .write(true)
            .open(&fixture.jobs)
            .unwrap()
            .set_len(INITIAL.len() as u64)
            .unwrap();

        fixture.refresh();

        let state = fixture.cache.lock().unwrap();
        assert_eq!(state.jobs.offset, INITIAL.len() as u64);
        assert_eq!(state.rows["first"].phase, "queued");
        assert_eq!(state.events["first"].len(), 1);
    }

    #[test]
    fn jobs_same_length_rewrite_rebuilds_on_mtime_change() {
        let unchanged_tail = INITIAL.replace("Do work", &"x".repeat(JOB_TAIL_BYTES));
        let fixture = Fixture::new("rewrite", &format!("{INITIAL}{unchanged_tail}"));
        let (len, mtime) = stamp(&fixture.jobs).unwrap();
        fs::write(&fixture.jobs, format!("{REPLACEMENT}{unchanged_tail}")).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&fixture.jobs)
            .unwrap()
            .set_times(FileTimes::new().set_modified(mtime.unwrap() + Duration::from_secs(2)))
            .unwrap();
        assert_eq!(stamp(&fixture.jobs).unwrap().0, len);
        assert_eq!(
            read_tail(&fixture.jobs, len),
            fixture.cache.lock().unwrap().jobs.tail
        );

        fixture.refresh();

        let state = fixture.cache.lock().unwrap();
        assert_eq!(state.jobs.offset, len);
        assert_eq!(state.events["first"].len(), 1);
        assert_eq!(state.rows["other"].phase, "queued");
    }

    #[tokio::test]
    async fn tui_jobs_cache_matches_disk_after_external_append_and_truncate() {
        let data = std::env::temp_dir().join(format!("rumi-tui-jobs-{}", std::process::id()));
        let jobs = data.join("log/jobs");
        fs::create_dir_all(jobs.parent().unwrap()).unwrap();
        let line = INITIAL.replace("Do work", &"x".repeat(64 * 1024));
        let archive = line.repeat(128);
        fs::write(&jobs, &archive).unwrap();
        let filter = JobQuery {
            id: Some("first".into()),
            limit: 1,
        };
        let expected = query(&data, &filter);
        assert_eq!(expected[0].phase, "queued");

        let tui = TuiJobsCache::open(data.clone()).await.unwrap();
        assert!(
            with(&data, |_| ()).is_none(),
            "TUI must not cache task records"
        );
        assert_eq!(query(&data, &filter), expected);
        assert_eq!(query(&data, &filter), expected);

        OpenOptions::new()
            .append(true)
            .open(&jobs)
            .unwrap()
            .write_all(DONE.as_bytes())
            .unwrap();
        let updated = query(&data, &filter);
        assert_eq!(updated[0].phase, "done");
        assert_eq!(updated[0].result, "OK");
        let state = tui_stores().lock().unwrap().get(&data).cloned().unwrap();
        assert_eq!(
            state.lock().unwrap().jobs.offset,
            (archive.len() + DONE.len()) as u64
        );

        fs::write(&jobs, &line).unwrap();
        assert_eq!(query(&data, &filter), expected);
        drop(tui);
        assert!(read_rows(&data, HashMap::len).is_none());
        assert_eq!(query(&data, &filter), expected);
        fs::remove_file(&jobs).unwrap();
        fs::remove_dir(jobs.parent().unwrap()).unwrap();
        fs::remove_dir(&data).unwrap();
    }
}
