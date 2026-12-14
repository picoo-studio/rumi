//! 定时任务定义与运行记录。
//!
//! 定义存 `log/cron/<id>.json`（写临时文件再 rename），运行记录追加 `log/cron/runs/<id>.jsonl`。
//! 字段全带 serde 默认，旧文件缺字段也能读。本模块只管数据，不调度。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) mod expr;
pub(crate) mod progress;
pub(crate) mod self_heal;
pub(crate) mod wizard;

/// 定义里只留最近这么多条运行摘要，全量在 jsonl。
pub const RECENT_RUNS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    /// 5 段 cron 表达式或 `@daily` / `@every 2h` 简写。
    pub expr: String,
    /// 人话，如「每天 03:00」。
    pub human: String,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            expr: "0 3 * * *".into(),
            human: "每天 03:00".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMiss {
    Skip,
    /// 错过多个周期只补一次。
    #[default]
    RunOnce,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnOverlap {
    /// 上次未结束则本次跳过并记录。
    #[default]
    Skip,
    Queue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnFail {
    pub notify: bool,
    /// 连续失败这么多次自动暂停；0 = 不自动暂停。
    pub pause_after: u32,
}

impl Default for OnFail {
    fn default() -> Self {
        Self {
            notify: true,
            pause_after: 3,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Decision {
    pub q: String,
    pub choice: String,
    pub why: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CardStep {
    pub n: u32,
    pub title: String,
    pub target: String,
    pub check: String,
    pub deps: Vec<u32>,
    /// 试跑（dry-run）时也做的步骤。没有任何步骤标 dry 时试跑照常列全部步骤。
    pub dry: bool,
}

/// 定时运行的执行说明；保留兼容旧定义的 `card` 字段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CardTemplate {
    pub title: String,
    pub goal: String,
    pub kind: String,
    pub scope_note: String,
    pub no_go: Vec<String>,
    pub decisions: Vec<Decision>,
    pub acceptance: Vec<String>,
    pub steps: Vec<CardStep>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CreatedBy {
    /// chat / slash / builtin
    pub kind: String,
    pub from: String,
    pub at: i64,
}

/// 自愈复盘的汇总口径：滚动窗口内同一失败签名出现次数或会话数达到门槛才算数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SelfHeal {
    /// 汇总窗口（小时）；与运行频率无关，跨轮次按签名去重。
    pub window_hours: u32,
    /// 同一签名在窗口内至少出现的次数。
    pub min_count: u32,
    /// 或者至少出现在这么多个会话里。
    pub min_threads: u32,
    /// Once per reviewed signature, escalate after this many new occurrences. 0 disables it.
    pub repeat_count: u32,
}

pub const SELF_HEAL_WINDOW_HOURS: u32 = 24;
pub const SELF_HEAL_MIN_COUNT: u32 = 3;
pub const SELF_HEAL_MIN_THREADS: u32 = 2;

impl Default for SelfHeal {
    fn default() -> Self {
        Self {
            window_hours: SELF_HEAL_WINDOW_HOURS,
            min_count: SELF_HEAL_MIN_COUNT,
            min_threads: SELF_HEAL_MIN_THREADS,
            repeat_count: 10,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    #[default]
    Schedule,
    Catchup,
    Manual,
    Dry,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Skipped,
    #[default]
    Started,
    Ok,
    Checked,
    NoChange,
    Progress,
    Blocked,
    Failed,
    /// 仅用于读取和迁移旧记录，不再产生。
    AwaitConfirm,
    /// 用户手动终止，不计入连续失败。
    Stopped,
}

impl RunStatus {
    pub fn observed(self) -> bool {
        matches!(
            self,
            Self::Ok | Self::Checked | Self::NoChange | Self::Progress | Self::Blocked
        )
    }
}

/// Explicit local inputs; outputs are never wake-up signals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    pub task_ids: Vec<String>,
    pub notes: Vec<String>,
    pub output_notes: Vec<String>,
    /// Full inspection interval for sources Hub cannot observe (for example merge requests); 0 disables it.
    pub recheck_minutes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LessonCandidate {
    pub signature: String,
    pub applies_when: String,
    pub recommendation: String,
    pub verify: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LessonVerdict {
    Supported,
    Contradicted,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonRecheck {
    pub signature: String,
    pub source_run: String,
    pub verdict: LessonVerdict,
    pub evidence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CronRun {
    pub run_id: String,
    pub cron_id: String,
    pub due_at: i64,
    pub fired_at: i64,
    pub trigger: Trigger,
    pub task_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    pub status: RunStatus,
    pub reason: String,
    pub ended_at: i64,
    /// 自愈复盘本次交给模型的新失败签名；运行成功后视为已复盘，之后不再重复派发。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sigs: Vec<String>,
    /// 签名超出本轮上限时，下轮沿用的扫描起点（毫秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_backlog_since: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lessons: Vec<LessonCandidate>,
    /// 本轮实际召回的候选来源，按本轮完整去重键索引。
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub lesson_sources: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lesson_rechecks: Vec<LessonRecheck>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub input_version: String,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub output_versions: std::collections::BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CronDef {
    pub id: String,
    pub name: String,
    pub schedule: Schedule,
    pub tz: String,
    /// 执行机器名（见 hub/cron.rs `machine_ok`）；空 = 任何机器都不执行。
    pub machine: String,
    /// 交给哪个 agent 跑；空按 rumi。
    pub runner: String,
    pub card: CardTemplate,
    pub on_miss: OnMiss,
    pub on_overlap: OnOverlap,
    pub on_fail: OnFail,
    /// 任务线忙时延后重试（下个 tick 补跑），而不是记一条 skipped 丢掉这一轮。
    /// 默认 false：保持「cron 只占空当」的旧行为。
    pub defer_when_busy: bool,
    pub enabled: bool,
    pub dry_run: bool,
    pub created_by: CreatedBy,
    /// 调度器缓存的下次运行（ms）；0 = 未算。
    pub next_run: i64,
    /// 最近一次已触发的应运行时刻，用于跨重启去重。
    pub last_due: i64,
    pub fail_streak: u32,
    pub paused_reason: String,
    /// 设了就是自愈复盘：到点先按失败签名做代码汇总，只有新签名才派发；错过运行总是补跑一次。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_heal: Option<SelfHeal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<Watch>,
    /// 最近运行摘要，最新在后；无卡运行尚未结束时不淘汰。
    pub runs: Vec<CronRun>,
}

impl Default for CronDef {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            schedule: Schedule::default(),
            tz: "Asia/Shanghai".into(),
            machine: String::new(),
            runner: String::new(),
            card: CardTemplate::default(),
            on_miss: OnMiss::default(),
            on_overlap: OnOverlap::default(),
            on_fail: OnFail::default(),
            defer_when_busy: false,
            enabled: true,
            dry_run: false,
            created_by: CreatedBy::default(),
            next_run: 0,
            last_due: 0,
            fail_streak: 0,
            paused_reason: String::new(),
            self_heal: None,
            watch: None,
            runs: Vec::new(),
        }
    }
}

impl CronDef {
    pub fn last(&self) -> Option<&CronRun> {
        self.runs.last()
    }

    /// 记一次运行：更新同 run_id 的摘要或追加，只留最近 RECENT_RUNS 条；按终态维护连续失败与自动暂停。
    pub fn record(&mut self, run: CronRun) {
        match run.status {
            status if status.observed() => self.fail_streak = 0,
            RunStatus::Failed => {
                self.fail_streak += 1;
                let n = self.on_fail.pause_after;
                if n > 0 && self.fail_streak >= n && self.enabled {
                    self.enabled = false;
                    self.paused_reason = format!("连续失败 {} 次，已自动暂停", self.fail_streak);
                }
            }
            _ => {}
        }
        if let Some(old) = self.runs.iter_mut().find(|r| r.run_id == run.run_id) {
            *old = run;
        } else {
            self.runs.push(run);
        }
        let mut extra = self.runs.len().saturating_sub(RECENT_RUNS);
        self.runs.retain(|run| {
            if extra > 0 && (run.job_id.is_empty() || run.status != RunStatus::Started) {
                extra -= 1;
                false
            } else {
                true
            }
        });
    }
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `log/cron` 目录。
pub fn dir(log: &Path) -> PathBuf {
    log.join("cron")
}

pub fn save(log: &Path, def: &CronDef) -> std::io::Result<()> {
    if !safe_id(&def.id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bad cron id",
        ));
    }
    let dir = dir(log);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.json", def.id));
    let tmp = dir.join(format!(".{}.json.tmp", def.id));
    let body = serde_json::to_vec_pretty(def).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, path)
}

pub fn load(log: &Path, id: &str) -> Option<CronDef> {
    if !safe_id(id) {
        return None;
    }
    let text = std::fs::read_to_string(dir(log).join(format!("{id}.json"))).ok()?;
    serde_json::from_str(&text).ok()
}

/// 全部定义，按 id 排序；坏文件跳过。
pub fn load_all(log: &Path) -> Vec<CronDef> {
    let mut out: Vec<CronDef> = std::fs::read_dir(dir(log))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            load(log, id)
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn append_run(log: &Path, run: &CronRun) -> std::io::Result<()> {
    if !safe_id(&run.cron_id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bad cron id",
        ));
    }
    let dir = dir(log).join("runs");
    std::fs::create_dir_all(&dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{}.jsonl", run.cron_id)))?;
    let line = serde_json::to_string(run).map_err(std::io::Error::other)?;
    writeln!(f, "{line}")
}

/// 全量运行记录；同 run_id 以后写的为准，保持首次出现顺序。
pub fn load_runs(log: &Path, cron_id: &str) -> Vec<CronRun> {
    read_runs(log, cron_id).unwrap_or_default()
}

pub fn read_runs(log: &Path, cron_id: &str) -> std::io::Result<Vec<CronRun>> {
    if !safe_id(cron_id) {
        return Err(std::io::Error::other("bad cron id"));
    }
    let text = match std::fs::read_to_string(dir(log).join("runs").join(format!("{cron_id}.jsonl")))
    {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut out = Vec::new();
    let mut positions = std::collections::HashMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let run: CronRun = serde_json::from_str(line).map_err(std::io::Error::other)?;
        if let Some(&index) = positions.get(&run.run_id) {
            out[index] = run;
        } else {
            positions.insert(run.run_id.clone(), out.len());
            out.push(run);
        }
    }
    Ok(out)
}
