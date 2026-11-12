use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_TASK_FILES: usize = 400;
const MAX_BLOCKED_SCAN: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Cursor {
    pub watermark_ms: u64,
    pub last_run_id: String,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RunOptions {
    pub dry: bool,
    pub task: String,
    pub from: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Finding {
    pub task_id: String,
    pub level: String,
    pub code: String,
    pub summary: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FixCard {
    pub key: String,
    pub level: String,
    pub title: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RunReport {
    pub id: String,
    pub at_ms: u64,
    pub options: RunOptions,
    pub scanned: usize,
    pub changed: usize,
    pub findings: Vec<Finding>,
    pub cards: Vec<FixCard>,
    pub note: String,
    pub next_watermark_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Status {
    pub cursor: Cursor,
    pub latest_run: String,
}

pub fn status(data: &Path) -> io::Result<Status> {
    let cursor = load_cursor(data)?;
    Ok(Status {
        latest_run: cursor.last_run_id.clone(),
        cursor,
    })
}

pub fn show(data: &Path, id: Option<&str>) -> io::Result<RunReport> {
    let run_id = if let Some(id) = id.filter(|id| !id.trim().is_empty()) {
        id.trim().to_string()
    } else {
        let cursor = load_cursor(data)?;
        if cursor.last_run_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "没有 audit 运行记录",
            ));
        }
        cursor.last_run_id
    };
    let bytes = std::fs::read(run_path(data, &run_id))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("audit 记录损坏: {e}")))
}

pub fn run(data: &Path, options: RunOptions) -> io::Result<RunReport> {
    let mut cursor = load_cursor(data)?;
    let now = crate::protocol::now_ms();
    let run_id = crate::protocol::nid();
    let mut report = RunReport {
        id: run_id.clone(),
        at_ms: now,
        options: options.clone(),
        ..Default::default()
    };
    let task_files = collect_task_files(data, &options, cursor.watermark_ms)?;
    let mut cards = BTreeMap::<String, FixCard>::new();
    let mut changed = 0usize;
    let mut max_seen = cursor.watermark_ms;
    for file in task_files {
        max_seen = max_seen.max(file.modified_ms);
        let mut rec = load_task_record(&file.path)?;
        if options.task.is_empty() && rec.updated_ms <= cursor.watermark_ms {
            continue;
        }
        if !options.from.is_empty() && rec.source.from != options.from {
            continue;
        }
        report.scanned += 1;
        let mut task_changed = false;
        if rec.status == crate::jobs::task::TaskStatus::Running && rec.jobs.is_empty() {
            report.findings.push(Finding {
                task_id: rec.id.clone(),
                level: "g1".into(),
                code: "running_without_jobs".into(),
                summary: "running 但没有关联 job".into(),
                changed: !options.dry,
            });
            if !options.dry {
                rec.status = crate::jobs::task::TaskStatus::Paused;
                rec.result = "audit 校准：running 但无活跃 job，已标记 paused".into();
                rec.updated_ms = now;
                crate::jobs::task::save(data, &rec)?;
                task_changed = true;
            }
            cards
                .entry("running_without_jobs".into())
                .or_insert(FixCard {
                    key: "running_without_jobs".into(),
                    level: "G1".into(),
                    title: "【rumi dev】｜running 任务无活跃 job 自动校准".into(),
                    summary: "自动校准任务状态，避免假 running".into(),
                });
        }
        if rec.status == crate::jobs::task::TaskStatus::Blocked
            && rec.result.contains("工作目录挂载")
        {
            cards.entry("missing_mount".into()).or_insert(FixCard {
                key: "missing_mount".into(),
                level: "G2".into(),
                title: "【rumi dev】｜执行者工作目录挂载缺失治理".into(),
                summary: "阻塞任务显示工作目录挂载缺失，需补齐挂载策略".into(),
            });
        }
        if task_changed {
            changed += 1;
        }
    }
    report.changed = changed;
    report.cards = cards.into_values().collect();
    report.next_watermark_ms = if options.dry {
        cursor.watermark_ms
    } else {
        max_seen.max(now)
    };
    if report.findings.is_empty() && report.cards.is_empty() {
        report.note = "无新发现".into();
    }
    ensure_dirs(data)?;
    if !options.dry {
        cursor.watermark_ms = max_seen.max(now);
    }
    cursor.last_run_id = run_id.clone();
    cursor.updated_ms = now;
    write_json(run_path(data, &run_id), &report)?;
    write_json(cursor_path(data), &cursor)?;
    Ok(report)
}

#[derive(Debug)]
struct TaskFile {
    path: PathBuf,
    id: String,
    modified_ms: u64,
}

fn collect_task_files(
    data: &Path,
    options: &RunOptions,
    watermark: u64,
) -> io::Result<Vec<TaskFile>> {
    let dir = data.join("log/task");
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(files);
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let id = id.to_string();
        if !safe_id(&id) {
            continue;
        }
        let modified_ms = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|ts| ts.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |dur| dur.as_millis() as u64);
        files.push(TaskFile {
            path,
            id,
            modified_ms,
        });
    }
    files.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();
    if !options.task.is_empty() {
        if let Some(hit) = files.into_iter().find(|f| f.id == options.task) {
            selected.push(hit);
        }
        return Ok(selected);
    }
    for file in &files {
        if file.modified_ms > watermark {
            seen.insert(file.id.clone());
            selected.push(TaskFile {
                path: file.path.clone(),
                id: file.id.clone(),
                modified_ms: file.modified_ms,
            });
            if selected.len() >= MAX_TASK_FILES {
                break;
            }
        }
    }
    for file in files.into_iter().take(MAX_BLOCKED_SCAN) {
        if selected.len() >= MAX_TASK_FILES || seen.contains(&file.id) {
            continue;
        }
        let rec = load_task_record(&file.path)?;
        if rec.status == crate::jobs::task::TaskStatus::Blocked {
            seen.insert(file.id.clone());
            selected.push(file);
        }
    }
    Ok(selected)
}

fn load_task_record(path: &Path) -> io::Result<crate::jobs::task::TaskRecord> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("任务快照损坏: {e}")))
}

fn ensure_dirs(data: &Path) -> io::Result<()> {
    std::fs::create_dir_all(data.join("log/audit/runs"))
}

fn cursor_path(data: &Path) -> PathBuf {
    data.join("log/audit/cursor.json")
}

fn run_path(data: &Path, id: &str) -> PathBuf {
    data.join("log/audit/runs").join(format!("{id}.json"))
}

fn load_cursor(data: &Path) -> io::Result<Cursor> {
    let path = cursor_path(data);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Cursor::default()),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("audit cursor 损坏: {e}"),
        )
    })
}

fn write_json<T: Serialize>(path: PathBuf, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    std::fs::write(path, bytes)
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let data = std::env::temp_dir().join(format!("rumi-audit-run-{}", crate::protocol::nid()));
        std::fs::create_dir_all(data.join("log/task")).unwrap();
        data
    }

    fn save_task(
        data: &Path,
        id: &str,
        status: crate::jobs::task::TaskStatus,
        from: &str,
        jobs: Vec<&str>,
    ) {
        let now = crate::protocol::now_ms();
        let rec = crate::jobs::task::TaskRecord {
            id: id.into(),
            title: id.into(),
            goal: "g".into(),
            source: crate::jobs::task::TaskSource {
                from: from.into(),
                ..Default::default()
            },
            status,
            jobs: jobs.into_iter().map(|s| s.to_string()).collect(),
            created_ms: now,
            updated_ms: now,
            ..Default::default()
        };
        crate::jobs::task::save(data, &rec).unwrap();
    }

    #[test]
    fn audit_incremental_and_dry_do_not_mutate_task() {
        let data = fixture();
        save_task(
            &data,
            "fiction-running",
            crate::jobs::task::TaskStatus::Running,
            "fiction-user",
            vec![],
        );
        let dry = run(
            &data,
            RunOptions {
                dry: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dry
            .findings
            .iter()
            .any(|f| f.code == "running_without_jobs"));
        let rec = crate::jobs::task::load(&data, "fiction-running").unwrap();
        assert_eq!(rec.status, crate::jobs::task::TaskStatus::Running);
        let real = run(&data, RunOptions::default()).unwrap();
        assert_eq!(real.changed, 1);
        let rec = crate::jobs::task::load(&data, "fiction-running").unwrap();
        assert_eq!(rec.status, crate::jobs::task::TaskStatus::Paused);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn audit_watermark_skips_unchanged_records() {
        let data = fixture();
        save_task(
            &data,
            "fiction-a",
            crate::jobs::task::TaskStatus::Running,
            "fiction-user",
            vec![],
        );
        let first = run(&data, RunOptions::default()).unwrap();
        assert!(first.scanned >= 1);
        let second = run(&data, RunOptions::default()).unwrap();
        assert_eq!(second.scanned, 0);
        std::fs::remove_dir_all(data).unwrap();
    }
}
