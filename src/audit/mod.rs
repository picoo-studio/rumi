//! 任务审核与校准：按任务日志增量扫盘，规则检查，保守校准，沉淀机制卡。
//! 不走 `jobs::task::all` / `list` / `load_all`，也不遍历 `log/t`。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::jobs::task::{self, SourceKind, TaskKind, TaskRecord, TaskSource, TaskStatus};
use crate::protocol::{device_agent_target, nid, now_ms, StepStatus, TaskStep, RUMI};

pub const STREAK_LIMIT: u32 = 3;
pub const PROPOSALS_FILE: &str = "log/audit/proposals.jsonl";
pub const CURSOR_FILE: &str = "log/audit/cursor.json";
pub const RUNS_DIR: &str = "log/audit/runs";

/// 热路径传入的现场快照。不在引擎里读 job 档案。
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub live_jobs: HashSet<String>,
    pub rumi_dev: HashSet<String>,
    /// agent 名 → 已挂载设备。
    pub agent_devices: HashMap<String, BTreeSet<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub dry: bool,
    pub task_id: String,
    pub from: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cursor {
    #[serde(default)]
    pub scanned_ms: u64,
    /// 非终态任务，下次即使文件没改也再看。
    #[serde(default)]
    pub watched: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Grade {
    G1,
    G2,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    StaleRunning,
    EmptyContinue,
    SameError,
    Duplicate,
    FileConflict,
    UnmetDep,
    RumiDevRoute,
    IdentityRoute,
    Strategy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub kind: FindingKind,
    pub task_id: String,
    pub summary: String,
    pub grade: Grade,
    #[serde(default)]
    pub proposal_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Proposal {
    pub key: String,
    pub grade: Grade,
    pub title: String,
    #[serde(default)]
    pub task_id: String,
    pub created: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Run {
    pub id: String,
    pub at: u64,
    pub dry: bool,
    pub from: String,
    #[serde(default)]
    pub task_id: String,
    pub scanned: usize,
    pub findings: Vec<Finding>,
    pub calibrated: Vec<String>,
    pub proposals: Vec<Proposal>,
    pub summary: String,
}

#[derive(Debug, Deserialize)]
struct Slim {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: TaskStatus,
    #[serde(default)]
    runner: String,
    #[serde(default)]
    execution_device: String,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    merged_from: Vec<String>,
    #[serde(default)]
    jobs: Vec<String>,
    #[serde(default)]
    empty_continue_streak: u32,
    #[serde(default)]
    technical_continue_streak: u32,
    #[serde(default)]
    deleted: bool,
}

pub fn task_dir(data: &Path) -> PathBuf {
    data.join("log/task")
}

pub fn cursor_path(data: &Path) -> PathBuf {
    data.join(CURSOR_FILE)
}

pub fn runs_dir(data: &Path) -> PathBuf {
    data.join(RUNS_DIR)
}

pub fn load_cursor(data: &Path) -> Cursor {
    let Ok(bytes) = std::fs::read(cursor_path(data)) else {
        return Cursor::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save_cursor(data: &Path, cursor: &Cursor) -> std::io::Result<()> {
    let path = cursor_path(data);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(cursor).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, path)
}

pub fn load_run(data: &Path, id: &str) -> Option<Run> {
    let bytes = std::fs::read(runs_dir(data).join(format!("{id}.json"))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn latest_run(data: &Path) -> Option<Run> {
    let Ok(entries) = std::fs::read_dir(runs_dir(data)) else {
        return None;
    };
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let ms = file_mtime_ms(&path);
        if best.as_ref().is_none_or(|(prev, _)| ms >= *prev) {
            best = Some((ms, path));
        }
    }
    let bytes = std::fs::read(best?.1).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn save_run(data: &Path, run: &Run) -> std::io::Result<()> {
    let dir = runs_dir(data);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", run.id));
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(run).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(tmp, path)
}

pub fn format_run(run: &Run) -> String {
    let mut lines = vec![run.summary.clone()];
    if !run.findings.is_empty() {
        lines.push(String::new());
        for finding in &run.findings {
            lines.push(format!(
                "- [{}] {}: {}",
                grade_label(finding.grade),
                finding.task_id,
                finding.summary
            ));
        }
    }
    if !run.calibrated.is_empty() {
        lines.push(format!("已校准: {}", run.calibrated.join(", ")));
    }
    for proposal in &run.proposals {
        if proposal.created {
            lines.push(format!(
                "沉淀 {} {}: {}",
                grade_label(proposal.grade),
                proposal.task_id,
                proposal.title
            ));
        }
    }
    lines.join("\n")
}

fn grade_label(grade: Grade) -> &'static str {
    match grade {
        Grade::G1 => "G1",
        Grade::G2 => "G2",
    }
}

fn file_mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_terminal(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
    )
}

fn has_live_job(jobs: &[String], live: &HashSet<String>) -> bool {
    jobs.iter().any(|id| live.contains(id))
}

fn slim_of(path: &Path) -> Option<Slim> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<Slim>(&bytes).ok()
}

fn list_task_files(data: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(task_dir(data)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect()
}

/// 选出本次要打开的任务文件：mtime 新于游标、监视中的未完成项、或指定 id。
pub fn select_paths(data: &Path, cursor: &Cursor, task_id: &str) -> Vec<PathBuf> {
    let wanted = task_id.trim();
    let watched: HashSet<&str> = cursor.watched.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for path in list_task_files(data) {
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        if !wanted.is_empty() {
            if id == wanted {
                out.push(path);
            }
            continue;
        }
        if watched.contains(id.as_str()) || file_mtime_ms(&path) > cursor.scanned_ms {
            out.push(path);
        }
    }
    out
}

fn existing_keys(data: &Path) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(data.join(PROPOSALS_FILE)) else {
        return HashSet::new();
    };
    let mut keys = HashSet::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(key) = value.get("key").and_then(|v| v.as_str()) {
            if !key.is_empty() {
                keys.insert(key.to_string());
            }
        }
    }
    keys
}

fn append_proposal_key(
    data: &Path,
    key: &str,
    grade: Grade,
    task_id: &str,
    at: u64,
) -> std::io::Result<()> {
    let path = data.join(PROPOSALS_FILE);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::json!({
        "key": key,
        "grade": grade,
        "task_id": task_id,
        "at": at,
    });
    let mut body = std::fs::read_to_string(&path).unwrap_or_default();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&format!("{line}\n"));
    std::fs::write(path, body)
}

fn pause_task(data: &Path, id: &str, why: &str) -> std::io::Result<bool> {
    let Some(mut rec) = task::load(data, id) else {
        return Ok(false);
    };
    if rec.status != TaskStatus::Running {
        return Ok(false);
    }
    rec.status = TaskStatus::Paused;
    rec.pause_req = false;
    rec.updated_ms = now_ms();
    rec.events.push(TaskStep {
        n: rec.events.len() as u32 + 1,
        title: why.into(),
        status: StepStatus::Done,
        started_ms: rec.updated_ms,
        ended_ms: rec.updated_ms,
        ..Default::default()
    });
    task::save(data, &rec)?;
    Ok(true)
}

fn create_proposal_task(
    data: &Path,
    from: &str,
    title: &str,
    goal: &str,
    run_id: &str,
) -> std::io::Result<String> {
    let id = nid();
    let now = now_ms();
    let rec = TaskRecord {
        id: id.clone(),
        title: title.into(),
        goal: goal.into(),
        original_request: goal.into(),
        source: TaskSource {
            kind: SourceKind::Audit,
            from: from.into(),
            submission_id: format!("audit:{run_id}"),
        },
        status: TaskStatus::Planned,
        kind: TaskKind::Planned,
        runner: device_agent_target("*", "rumi-dev", RUMI),
        created_ms: now,
        updated_ms: now,
        acceptance: vec![
            "只验与本次改动相关的测试，并确认编译通过。".into(),
            "全量测试只记录，不作为本卡门槛。".into(),
        ],
        ..Default::default()
    };
    task::save(data, &rec)?;
    Ok(id)
}

fn maybe_create_audit_task(data: &Path, run: &Run) -> std::io::Result<()> {
    if run.dry
        || (run.findings.is_empty()
            && run.calibrated.is_empty()
            && run.proposals.iter().all(|p| !p.created))
    {
        return Ok(());
    }
    let now = now_ms();
    let rec = TaskRecord {
        id: run.id.clone(),
        title: format!("【审核】任务审核 {}", &run.id),
        goal: run.summary.clone(),
        original_request: format_run(run),
        source: TaskSource {
            kind: SourceKind::Audit,
            from: run.from.clone(),
            submission_id: format!("audit:{}", run.id),
        },
        status: TaskStatus::Done,
        kind: TaskKind::Simple,
        result: format_run(run),
        created_ms: now,
        updated_ms: now,
        ..Default::default()
    };
    task::save(data, &rec)
}

fn agent_of_runner(runner: &str) -> String {
    let text = runner.trim();
    if text.is_empty() {
        return String::new();
    }
    text.rsplit(['/', '@'])
        .next()
        .unwrap_or(text)
        .trim()
        .to_string()
}

fn looks_like_rumi_code(slim: &Slim) -> bool {
    let blob = format!("{} {}", slim.title, slim.resources.join(" "));
    let lower = blob.to_lowercase();
    lower.contains("rumi")
        && (lower.contains("src/")
            || blob.contains("修改 rumi")
            || blob.contains("rumi 修改")
            || blob.contains("【修复卡】")
            || blob.contains("【机制】"))
}

fn check_one(slim: &Slim, snap: &Snapshot) -> Vec<Finding> {
    if slim.deleted || slim.id.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let live = has_live_job(&slim.jobs, &snap.live_jobs);
    if slim.status == TaskStatus::Running && !live {
        out.push(Finding {
            kind: FindingKind::StaleRunning,
            task_id: slim.id.clone(),
            summary: "标记为运行中，但现场没有对应的活 job".into(),
            grade: Grade::G1,
            proposal_key: "stale-running-liveness".into(),
        });
    }
    if slim.status == TaskStatus::Running && slim.empty_continue_streak >= STREAK_LIMIT {
        out.push(Finding {
            kind: FindingKind::EmptyContinue,
            task_id: slim.id.clone(),
            summary: format!(
                "连续空转 {} 轮，应由机制停止续跑",
                slim.empty_continue_streak
            ),
            grade: Grade::G1,
            proposal_key: "empty-continue-gate".into(),
        });
    }
    if slim.status == TaskStatus::Running && slim.technical_continue_streak >= STREAK_LIMIT {
        out.push(Finding {
            kind: FindingKind::SameError,
            task_id: slim.id.clone(),
            summary: format!(
                "同一技术错误连续 {} 轮，应由机制停止续跑",
                slim.technical_continue_streak
            ),
            grade: Grade::G1,
            proposal_key: "same-error-gate".into(),
        });
    }
    if looks_like_rumi_code(slim) && !slim.execution_device.is_empty() && !snap.rumi_dev.is_empty()
    {
        let device = slim.execution_device.trim();
        if !snap.rumi_dev.iter().any(|name| name == device) {
            out.push(Finding {
                kind: FindingKind::RumiDevRoute,
                task_id: slim.id.clone(),
                summary: format!("rumi 代码修改落到非 rumi-dev 设备 {device}"),
                grade: Grade::G2,
                proposal_key: "rumi-dev-route".into(),
            });
        }
    }
    let agent = agent_of_runner(&slim.runner);
    if !agent.is_empty() && !slim.execution_device.is_empty() {
        if let Some(devices) = snap.agent_devices.get(&agent) {
            if !devices.is_empty() && !devices.contains(&slim.execution_device) {
                out.push(Finding {
                    kind: FindingKind::IdentityRoute,
                    task_id: slim.id.clone(),
                    summary: format!("执行者 {agent} 的身份不在设备 {}", slim.execution_device),
                    grade: Grade::G2,
                    proposal_key: format!("identity-route:{agent}"),
                });
            }
        }
    }
    out
}

fn pair_key(kind: &str, a: &str, b: &str) -> String {
    let (left, right) = if a <= b { (a, b) } else { (b, a) };
    format!("{kind}:{left}:{right}")
}

fn check_cross(items: &[&Slim]) -> Vec<Finding> {
    let mut out = Vec::new();
    let active: Vec<&&Slim> = items
        .iter()
        .filter(|s| !s.deleted && !is_terminal(s.status) && s.status != TaskStatus::Paused)
        .collect();
    for i in 0..active.len() {
        for j in (i + 1)..active.len() {
            let a = active[i];
            let b = active[j];
            let same_title = !a.title.trim().is_empty() && a.title.trim() == b.title.trim();
            let overlap: Vec<_> = a
                .resources
                .iter()
                .filter(|r| !r.is_empty() && b.resources.contains(r))
                .cloned()
                .collect();
            if same_title {
                out.push(Finding {
                    kind: FindingKind::Duplicate,
                    task_id: a.id.clone(),
                    summary: format!("与 {} 标题相同，可能重复", b.id),
                    grade: Grade::G2,
                    proposal_key: pair_key("duplicate", &a.id, &b.id),
                });
            }
            if !overlap.is_empty()
                && matches!(a.status, TaskStatus::Running | TaskStatus::Queued)
                && matches!(b.status, TaskStatus::Running | TaskStatus::Queued)
            {
                out.push(Finding {
                    kind: FindingKind::FileConflict,
                    task_id: a.id.clone(),
                    summary: format!("与 {} 同时占用 {}", b.id, overlap.join(", ")),
                    grade: Grade::G2,
                    proposal_key: pair_key("file-conflict", &a.id, &b.id),
                });
            }
        }
    }
    let by_id: HashMap<&str, &Slim> = items.iter().map(|s| (s.id.as_str(), *s)).collect();
    for item in items {
        if item.deleted || is_terminal(item.status) || item.status == TaskStatus::Paused {
            continue;
        }
        if matches!(item.status, TaskStatus::Running | TaskStatus::Queued) {
            for dep in &item.depends_on {
                let unmet = match by_id.get(dep.as_str()) {
                    Some(rec) => rec.status != TaskStatus::Done,
                    None => true,
                };
                if unmet {
                    out.push(Finding {
                        kind: FindingKind::UnmetDep,
                        task_id: item.id.clone(),
                        summary: format!("依赖 {dep} 尚未完成"),
                        grade: Grade::G2,
                        proposal_key: format!("unmet-dep:{}:{dep}", item.id),
                    });
                }
            }
        }
        if !item.merged_from.is_empty() && !is_terminal(item.status) {
            out.push(Finding {
                kind: FindingKind::Strategy,
                task_id: item.id.clone(),
                summary: format!(
                    "由 {} 合并而来但仍未结束，需确认是否应停止被合并源",
                    item.merged_from.join(", ")
                ),
                grade: Grade::G2,
                proposal_key: format!("merged-source:{}", item.id),
            });
        }
    }
    out
}

fn proposal_title(finding: &Finding) -> (String, String) {
    match finding.kind {
        FindingKind::EmptyContinue => (
            "【机制】空转续跑应由机制停止".into(),
            "连续空返回达到上限时，机制直接停止续跑，不再依赖人工巡检。".into(),
        ),
        FindingKind::SameError => (
            "【机制】同一技术错误连续出现应由机制停止续跑".into(),
            "同一技术错误连续出现且无新证据时，机制直接停止续跑。".into(),
        ),
        FindingKind::StaleRunning => (
            "【机制】无活 job 的运行中任务应在核对时转为暂停".into(),
            "重启或重连核对后，没有对应活 job 的 running 任务应转为 paused，而不是一直显示在跑。"
                .into(),
        ),
        FindingKind::RumiDevRoute => (
            "【机制】rumi 代码修改必须路由到 rumi-dev 设备".into(),
            "标了 rumi 代码修改的任务不得落到非 rumi-dev 设备执行。".into(),
        ),
        FindingKind::IdentityRoute => (
            "【机制】身份相关任务必须落到持有该身份的设备".into(),
            "执行者的身份在哪台设备，任务就落到哪台；离线则等待，不改派到别人的登录态。".into(),
        ),
        _ => (
            format!("【审核】{}", finding.summary),
            format!("{}（任务 {}）", finding.summary, finding.task_id),
        ),
    }
}

fn should_precipitate(finding: &Finding) -> bool {
    finding.grade == Grade::G1
        || matches!(
            finding.kind,
            FindingKind::RumiDevRoute | FindingKind::IdentityRoute
        )
}

fn slim_from_id(data: &Path, id: &str) -> Option<Slim> {
    slim_of(&task_dir(data).join(format!("{id}.json")))
}

/// 执行一次审核。`snap` 由 hub 传入现场活 job；CLI 走 hub，不在本机盲扫。
pub fn run(data: &Path, snap: &Snapshot, opts: &Options) -> std::io::Result<Run> {
    let cursor = load_cursor(data);
    let started = now_ms();
    let run_id = nid();
    let paths = select_paths(data, &cursor, &opts.task_id);
    let mut slims = Vec::new();
    for path in &paths {
        if let Some(mut slim) = slim_of(path) {
            if slim.id.is_empty() {
                slim.id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
            }
            slims.push(slim);
        }
    }
    let refs: Vec<&Slim> = slims.iter().collect();
    let mut findings = Vec::new();
    for slim in &slims {
        findings.extend(check_one(slim, snap));
    }
    findings.extend(check_cross(&refs));
    findings.sort_by(|a, b| {
        a.task_id
            .cmp(&b.task_id)
            .then(a.proposal_key.cmp(&b.proposal_key))
    });
    findings.dedup_by(|a, b| a.task_id == b.task_id && a.proposal_key == b.proposal_key);

    let mut calibrated = Vec::new();
    if !opts.dry {
        for finding in &findings {
            let why = match finding.kind {
                FindingKind::StaleRunning => "audit: 无活 job，运行中改为暂停",
                FindingKind::EmptyContinue => "audit: 连续空转，运行中改为暂停",
                FindingKind::SameError => "audit: 同一技术错误连续出现，运行中改为暂停",
                _ => continue,
            };
            if pause_task(data, &finding.task_id, why)? {
                calibrated.push(finding.task_id.clone());
            }
        }
        calibrated.sort();
        calibrated.dedup();
    }

    let mut keys = existing_keys(data);
    let mut proposals = Vec::new();
    if !opts.dry {
        let mut seen = HashSet::new();
        for finding in &findings {
            let key = finding.proposal_key.clone();
            if key.is_empty() || !seen.insert(key.clone()) || !should_precipitate(finding) {
                continue;
            }
            if keys.contains(&key) {
                proposals.push(Proposal {
                    key,
                    grade: finding.grade,
                    title: proposal_title(finding).0,
                    task_id: String::new(),
                    created: false,
                });
                continue;
            }
            let (title, goal) = proposal_title(finding);
            let task_id = create_proposal_task(data, &opts.from, &title, &goal, &run_id)?;
            append_proposal_key(data, &key, finding.grade, &task_id, started)?;
            keys.insert(key.clone());
            proposals.push(Proposal {
                key,
                grade: finding.grade,
                title,
                task_id,
                created: true,
            });
        }
    }

    let mut watched = BTreeSet::new();
    for id in &cursor.watched {
        if let Some(rec) = slim_from_id(data, id) {
            if !rec.deleted && !is_terminal(rec.status) {
                watched.insert(id.clone());
            }
        }
    }
    for slim in &slims {
        if !slim.deleted && !is_terminal(slim.status) {
            watched.insert(slim.id.clone());
        }
    }

    let created = proposals.iter().filter(|p| p.created).count();
    let summary = if findings.is_empty() && calibrated.is_empty() && created == 0 {
        "无新发现".into()
    } else {
        format!(
            "扫了 {} 条，发现 {} 项，校准 {} 条，沉淀 {} 张",
            slims.len(),
            findings.len(),
            calibrated.len(),
            created
        )
    };

    let report = Run {
        id: run_id,
        at: started,
        dry: opts.dry,
        from: opts.from.clone(),
        task_id: opts.task_id.trim().to_string(),
        scanned: slims.len(),
        findings,
        calibrated,
        proposals,
        summary,
    };
    save_run(data, &report)?;
    if !opts.dry {
        maybe_create_audit_task(data, &report)?;
        save_cursor(
            data,
            &Cursor {
                scanned_ms: started,
                watched: watched.into_iter().collect(),
            },
        )?;
    }
    Ok(report)
}

pub fn status_text(data: &Path) -> String {
    let cursor = load_cursor(data);
    let last = latest_run(data);
    let scanned = if cursor.scanned_ms == 0 {
        "尚未跑过".into()
    } else {
        crate::jobs::format_ts(cursor.scanned_ms)
    };
    let mut lines = vec![format!("游标 {scanned}，监视 {} 条", cursor.watched.len())];
    if let Some(run) = last {
        lines.push(format!(
            "最近一次 {}{}：{}",
            run.id,
            if run.dry { "（预演）" } else { "" },
            run.summary
        ));
    } else {
        lines.push("还没有审核记录".into());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-audit-{}", nid()));
        std::fs::create_dir_all(task_dir(&dir)).unwrap();
        dir
    }

    fn save_rec(data: &Path, rec: TaskRecord) {
        task::save(data, &rec).unwrap();
    }

    fn base(id: &str, status: TaskStatus) -> TaskRecord {
        let now = now_ms();
        TaskRecord {
            id: id.into(),
            title: id.into(),
            goal: "保持目标不变".into(),
            acceptance: vec!["验收甲".into()],
            status,
            created_ms: now,
            updated_ms: now,
            ..Default::default()
        }
    }

    #[test]
    fn audit_incremental_scan_skips_unchanged_terminal_and_ignores_job_archive() {
        let data = tmp();
        let mut done = base("fiction-done", TaskStatus::Done);
        done.title = "已完成的旧任务".into();
        save_rec(&data, done);
        let mut stale = base("fiction-stale", TaskStatus::Running);
        stale.jobs = vec!["job-gone".into()];
        stale.title = "僵死运行".into();
        save_rec(&data, stale);
        let archive = data.join("log/t");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join("huge.job"), vec![b'x'; 64 * 1024]).unwrap();

        save_cursor(
            &data,
            &Cursor {
                scanned_ms: now_ms().saturating_add(60_000),
                watched: vec!["fiction-stale".into()],
            },
        )
        .unwrap();

        let report = run(
            &data,
            &Snapshot::default(),
            &Options {
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.scanned, 1);
        assert!(report.findings.iter().any(|f| f.task_id == "fiction-stale"));
        assert!(report.findings.iter().all(|f| f.task_id != "fiction-done"));
        assert!(archive.join("huge.job").exists());
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_calibrates_stale_running_and_preserves_goal() {
        let data = tmp();
        let mut rec = base("fiction-stale-running", TaskStatus::Running);
        rec.goal = "不得改目标".into();
        rec.acceptance = vec!["不得改验收".into()];
        rec.jobs = vec!["missing-job".into()];
        save_rec(&data, rec);
        let report = run(
            &data,
            &Snapshot::default(),
            &Options {
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report
            .calibrated
            .contains(&"fiction-stale-running".to_string()));
        let after = task::load(&data, "fiction-stale-running").unwrap();
        assert_eq!(after.status, TaskStatus::Paused);
        assert_eq!(after.goal, "不得改目标");
        assert_eq!(after.acceptance, vec!["不得改验收".to_string()]);
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_dry_run_does_not_calibrate_or_write_cursor() {
        let data = tmp();
        let mut rec = base("fiction-dry-stale", TaskStatus::Running);
        rec.jobs = vec!["missing".into()];
        save_rec(&data, rec);
        let report = run(
            &data,
            &Snapshot::default(),
            &Options {
                dry: true,
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report.dry);
        assert!(report.calibrated.is_empty());
        assert_eq!(
            task::load(&data, "fiction-dry-stale").unwrap().status,
            TaskStatus::Running
        );
        assert_eq!(load_cursor(&data).scanned_ms, 0);
        assert!(latest_run(&data).is_some());
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_live_job_keeps_running_and_never_auto_starts() {
        let data = tmp();
        let mut running = base("fiction-live", TaskStatus::Running);
        running.jobs = vec!["live-job".into()];
        save_rec(&data, running);
        let mut cancelled = base("fiction-cancelled", TaskStatus::Cancelled);
        cancelled.title = "已取消，不要自动启动".into();
        save_rec(&data, cancelled);
        let mut paused = base("fiction-paused", TaskStatus::Paused);
        paused.title = "暂停的也不自动启动".into();
        save_rec(&data, paused);
        let mut snap = Snapshot::default();
        snap.live_jobs.insert("live-job".into());
        let report = run(
            &data,
            &snap,
            &Options {
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!report.calibrated.iter().any(|id| id == "fiction-live"));
        assert_eq!(
            task::load(&data, "fiction-live").unwrap().status,
            TaskStatus::Running
        );
        assert_eq!(
            task::load(&data, "fiction-cancelled").unwrap().status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            task::load(&data, "fiction-paused").unwrap().status,
            TaskStatus::Paused
        );
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_empty_continue_pauses_and_dedupes_mechanism_card() {
        let data = tmp();
        let mut rec = base("fiction-loop", TaskStatus::Running);
        rec.empty_continue_streak = 5;
        rec.jobs = vec!["loop-job".into()];
        save_rec(&data, rec);
        let mut snap = Snapshot::default();
        snap.live_jobs.insert("loop-job".into());
        let first = run(
            &data,
            &snap,
            &Options {
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(first.calibrated.contains(&"fiction-loop".to_string()));
        assert!(first
            .proposals
            .iter()
            .any(|p| p.key == "empty-continue-gate" && p.created));
        let second = run(
            &data,
            &snap,
            &Options {
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!second
            .proposals
            .iter()
            .any(|p| p.created && p.key == "empty-continue-gate"));
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_flags_file_conflict_and_unmet_dep() {
        let data = tmp();
        let mut a = base("fiction-a", TaskStatus::Queued);
        a.resources = vec!["file:src/fiction.rs".into()];
        a.title = "改同一文件甲".into();
        let mut b = base("fiction-b", TaskStatus::Queued);
        b.resources = vec!["file:src/fiction.rs".into()];
        b.title = "改同一文件乙".into();
        b.depends_on = vec!["fiction-missing-dep".into()];
        save_rec(&data, a);
        save_rec(&data, b);
        let report = run(
            &data,
            &Snapshot::default(),
            &Options {
                dry: true,
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::FileConflict));
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::UnmetDep && f.task_id == "fiction-b"));
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn audit_flags_rumi_dev_misroute_without_hardcoded_ids() {
        let data = tmp();
        let mut rec = base("fiction-misroute", TaskStatus::Planned);
        rec.title = "【修复卡】修 rumi 调度".into();
        rec.resources = vec!["file:src/hub/dispatch.rs".into()];
        rec.execution_device = "fiction-other-box".into();
        save_rec(&data, rec);
        let mut snap = Snapshot::default();
        snap.rumi_dev.insert("fiction-dev-box".into());
        let report = run(
            &data,
            &snap,
            &Options {
                dry: true,
                from: "织".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(report
            .findings
            .iter()
            .any(|f| f.kind == FindingKind::RumiDevRoute && f.task_id == "fiction-misroute"));
        std::fs::remove_dir_all(&data).ok();
    }
}
