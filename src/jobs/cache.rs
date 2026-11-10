//! Hub-only read model. CLI readers keep their on-disk semantics.
//! Successful writes replace entries; external atomic writes are refreshed off the hub lock.

use super::{task::TaskRecord, Ev, JobRecord};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

type Stamp = (u64, Option<SystemTime>);

fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()))
}

pub(super) struct State {
    pub records: HashMap<String, TaskRecord>,
    pub bytes: HashMap<String, u64>,
    pub owners: HashMap<String, String>,
    pub plans: HashMap<String, Vec<crate::protocol::Todo>>,
    events: HashMap<String, Vec<Ev>>,
    rows: HashMap<String, JobRecord>,
    files: HashMap<PathBuf, Option<Stamp>>,
}

type Cache = Arc<Mutex<State>>;

fn stores() -> &'static Mutex<HashMap<PathBuf, Cache>> {
    static STORES: OnceLock<Mutex<HashMap<PathBuf, Cache>>> = OnceLock::new();
    STORES.get_or_init(Mutex::default)
}

pub(super) fn with<T>(data: &Path, f: impl FnOnce(&mut State) -> T) -> Option<T> {
    let cache = stores().lock().unwrap().get(data).cloned()?;
    let mut state = cache.lock().unwrap();
    Some(f(&mut state))
}

impl State {
    fn record(&mut self, rec: TaskRecord) {
        self.bytes
            .insert(rec.id.clone(), super::context::measured_bytes(&rec));
        self.records.insert(rec.id.clone(), rec);
    }

    fn fold(&mut self, id: &str) {
        let events = self.events.get_mut(id).unwrap();
        events.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.rank.cmp(&b.rank)));
        self.rows.insert(id.into(), super::fold(id, events));
    }
}

pub(crate) fn enable(data: &Path) {
    let mut registry = stores().lock().unwrap();
    if registry.contains_key(data) {
        return;
    }
    let mut state = State {
        records: HashMap::new(),
        bytes: HashMap::new(),
        owners: HashMap::new(),
        plans: HashMap::new(),
        events: super::archive_events(data),
        rows: HashMap::new(),
        files: HashMap::new(),
    };
    for id in state.events.keys().cloned().collect::<Vec<_>>() {
        state.fold(&id);
    }
    for record in super::task::all_disk(data) {
        state.record(record);
    }
    for path in files(data) {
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

fn files(data: &Path) -> Vec<PathBuf> {
    let mut paths = vec![data.join("log/jobs"), data.join("hist.json")];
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
    let paths = files(data);
    let current: HashMap<_, _> = paths
        .into_iter()
        .map(|path| {
            let version = stamp(&path);
            (path, version)
        })
        .collect();
    let changed: std::collections::HashSet<_> = current
        .keys()
        .chain(state.files.keys())
        .filter(|path| current.get(*path) != state.files.get(*path))
        .cloned()
        .collect();
    let mut archive_changed = false;
    let mut history_changed = false;
    for path in changed {
        if path == data.join("log/jobs") {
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
        state.events = super::archive_events(data);
        state.rows.clear();
        for id in state.events.keys().cloned().collect::<Vec<_>>() {
            state.fold(&id);
        }
    } else if history_changed {
        for events in state.events.values_mut() {
            events.retain(|event| event.rank != 0);
        }
        state.events.retain(|_, events| !events.is_empty());
        for event in super::hist_events(data) {
            super::push_ev(&mut state.events, event);
        }
        state.rows.clear();
        for id in state.events.keys().cloned().collect::<Vec<_>>() {
            state.fold(&id);
        }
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

pub(super) fn planned(data: &Path, job: &str, items: &[crate::protocol::Todo]) {
    with(data, |state| {
        state.plans.insert(job.into(), items.to_vec());
        let path = data.join("log/plan").join(format!("{job}.json"));
        state.files.insert(path.clone(), stamp(&path));
    });
}

pub(super) fn persisted(data: &Path, event: Ev, write: impl FnOnce()) {
    let mut write = Some(write);
    if with(data, |state| {
        let path = data.join("log/jobs");
        let before = stamp(&path);
        write.take().unwrap()();
        let after = stamp(&path);
        if before != after {
            let id = event.id.clone();
            state.events.entry(id.clone()).or_default().push(event);
            state.fold(&id);
            state.files.insert(path, after);
        }
    })
    .is_none()
    {
        write.take().unwrap()();
    }
}

pub(super) fn rows(data: &Path) -> Option<Vec<JobRecord>> {
    with(data, |state| state.rows.values().cloned().collect())
}

#[cfg(test)]
fn reads() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static READS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    READS.get_or_init(Mutex::default)
}

#[cfg(test)]
pub(super) fn disk_read(data: &Path) {
    *reads().lock().unwrap().entry(data.into()).or_default() += 1;
}

#[cfg(test)]
pub(crate) fn disk_reads(data: &Path) -> usize {
    reads()
        .lock()
        .unwrap()
        .get(data)
        .copied()
        .unwrap_or_default()
}
