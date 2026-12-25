//! 定时任务定义与运行记录。
//!
//! 定义存 `log/cron/<id>.json`（写临时文件再 rename），运行记录追加 `log/cron/runs/<id>.jsonl`。
//! 字段全带 serde 默认，旧文件缺字段也能读。本模块只管数据，不调度。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) mod edit;
pub(crate) mod expr;
pub(crate) mod progress;
pub(crate) const SELF_HEAL_RETIRED: &str =
    "self_heal 已下线；旧定义已停用，如需巡检请另建普通 Cron 或 watch Cron";
/// 僵尸轮兜底的结构化前缀：started 超失联租约且无执行痕迹，Hub 按失败收口，
/// 让后续轮次不再被 on_overlap: skip 永久挡掉。
pub const CRON_ZOMBIE_REAPED: &str = "定时运行僵尸轮已收口";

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
    /// 执行说明正文，原样透传到轮次卡卡面；空 = 无正文（旧定义缺省即空）。
    pub text: String,
    pub kind: String,
    pub scope_note: String,
    pub no_go: Vec<String>,
    pub decisions: Vec<Decision>,
    /// 绑定当前生效口径的作用域；global 口径始终自动带出。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub decision_scope: String,
    /// 保存/更新定时任务时由 Hub 从口径账钉下的版本快照；运行按此版本提示。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub decision_pins: Vec<crate::ledger::decision::DecisionPin>,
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

    /// 本轮没把事做成：失败，或执行器报受阻。受阻仍算一次观察（输入基线照更），
    /// 但要计入连续失败，否则结构性跑不通的 cron 会每轮受阻、永不自动暂停也不通知。
    pub fn stalled(self) -> bool {
        matches!(self, Self::Failed | Self::Blocked)
    }
}

/// Explicit local inputs; outputs are never wake-up signals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Watch {
    pub task_ids: Vec<String>,
    /// Also observe the latest business card this Cron verifiably created.
    pub follow_latest_task: bool,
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
    /// Historical `self_heal` fields remain readable in run receipts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sigs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_backlog_since: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lessons: Vec<LessonCandidate>,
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
    /// 交给哪个 agent 跑；空按 rumi。
    pub runner: String,
    pub card: CardTemplate,
    pub on_miss: OnMiss,
    pub on_overlap: OnOverlap,
    pub on_fail: OnFail,
    /// 单轮时间预算（分钟）；0 = 按节拍自动（相邻触发间隔的 70%）。到点强制收尾本轮。
    pub time_budget_minutes: u32,
    pub enabled: bool,
    pub dry_run: bool,
    pub created_by: CreatedBy,
    /// 调度器缓存的下次运行（ms）；0 = 未算。
    pub next_run: i64,
    /// 最近一次已触发的应运行时刻，用于跨重启去重。
    pub last_due: i64,
    pub fail_streak: u32,
    pub paused_reason: String,
    /// Keep the original marker so an old gated definition never becomes an ungated one.
    #[serde(rename = "self_heal", skip_serializing_if = "Option::is_none")]
    pub(crate) legacy_self_heal: Option<serde_json::Value>,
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
            runner: String::new(),
            card: CardTemplate::default(),
            on_miss: OnMiss::default(),
            on_overlap: OnOverlap::default(),
            on_fail: OnFail::default(),
            time_budget_minutes: 0,
            enabled: true,
            dry_run: false,
            created_by: CreatedBy::default(),
            next_run: 0,
            last_due: 0,
            fail_streak: 0,
            paused_reason: String::new(),
            legacy_self_heal: None,
            watch: None,
            runs: Vec::new(),
        }
    }
}

impl CronDef {
    pub(crate) fn from_input(value: serde_json::Value) -> Result<Self, String> {
        if value.get("self_heal").is_some() {
            return Err(SELF_HEAL_RETIRED.into());
        }
        serde_json::from_value(value).map_err(|error| error.to_string())
    }

    pub(crate) fn retired(&self) -> bool {
        self.legacy_self_heal.is_some()
    }

    /// 单轮时间预算（ms）：显式 `time_budget_minutes` 优先；为 0 时取本轮节拍
    /// （本轮应运行时刻到下一次应运行时刻）的 70%，给收尾与下一轮触发留出余量。
    /// 节拍算不出来时返回 0（不设边界）。
    pub fn round_budget_ms(&self, due_at: i64) -> i64 {
        if self.time_budget_minutes > 0 {
            return i64::from(self.time_budget_minutes) * 60_000;
        }
        let (Ok(spec), Ok(tz)) = (
            expr::parse(&self.schedule.expr),
            expr::tz_offset(&self.tz),
        ) else {
            return 0;
        };
        let due = if due_at > 0 {
            due_at
        } else {
            self.last_due.max(self.next_run)
        };
        let Some(next) = expr::next_after(&spec, tz, due, self.created_by.at) else {
            return 0;
        };
        let interval = next.saturating_sub(due);
        if interval <= 0 {
            return 0;
        }
        interval * AUTO_BUDGET_PERCENT / 100
    }

    pub fn last(&self) -> Option<&CronRun> {
        self.runs.last()
    }

    /// 记一次运行：更新同 run_id 的摘要或追加，只留最近 RECENT_RUNS 条；按终态维护连续失败与自动暂停。
    pub fn record(&mut self, run: CronRun) {
        match run.status {
            status if status.stalled() => {
                self.fail_streak += 1;
                let n = self.on_fail.pause_after;
                if n > 0 && self.fail_streak >= n && self.enabled {
                    self.enabled = false;
                    self.paused_reason =
                        format!("连续 {} 轮未推进（失败或受阻），已自动暂停", self.fail_streak);
                }
            }
            status if status.observed() => self.fail_streak = 0,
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

/// 单轮预算缺省取节拍的 70%（例如每 10 分钟一轮 → 7 分钟），其余留给收尾与下一轮触发。
const AUTO_BUDGET_PERCENT: i64 = 70;

/// 把毫秒写成短文案：`7 分钟`、`42 秒`、`1 小时 12 分钟`。
pub fn human_duration(ms: i64) -> String {
    let secs = (ms.max(0) + 500) / 1000;
    if secs >= 3600 {
        let hours = secs / 3600;
        let minutes = (secs % 3600) / 60;
        if minutes == 0 {
            format!("{hours} 小时")
        } else {
            format!("{hours} 小时 {minutes} 分钟")
        }
    } else if secs >= 60 {
        let minutes = secs / 60;
        let rest = secs % 60;
        if rest == 0 {
            format!("{minutes} 分钟")
        } else {
            format!("{minutes} 分 {rest} 秒")
        }
    } else {
        format!("{secs} 秒")
    }
}

/// 单轮超时强制收尾的结论：写明超时与已到进度。
pub fn timeout_reason(budget_ms: i64, elapsed_ms: i64, progress: &str) -> String {
    let progress = progress.trim();
    let progress = if progress.is_empty() {
        "无进展回报"
    } else {
        progress
    };
    format!(
        "单轮超时：超出时间预算 {}（已运行 {}），强制收尾本轮；已到进度：{}",
        human_duration(budget_ms),
        human_duration(elapsed_ms),
        progress.chars().take(160).collect::<String>()
    )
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
    let mut def: CronDef = serde_json::from_str(&text).ok()?;
    if def.retired() {
        def.enabled = false;
        def.next_run = 0;
        def.paused_reason = SELF_HEAL_RETIRED.into();
    }
    Some(def)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn run(run_id: &str, status: RunStatus) -> CronRun {
        CronRun {
            run_id: run_id.to_string(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn blocked_rounds_count_toward_auto_pause_and_progress_resets() {
        let mut def = CronDef::default();
        def.record(run("b0", RunStatus::Blocked));
        def.record(run("b1", RunStatus::Blocked));
        assert_eq!(def.fail_streak, 2);
        assert!(def.enabled, "未到 pause_after 不暂停");
        def.record(run("b2", RunStatus::Blocked));
        assert!(!def.enabled, "连续受阻到 pause_after 必须自动暂停");
        assert!(def.paused_reason.contains('3'), "{}", def.paused_reason);
        // 受阻仍是一次观察：输入基线口径不变，只是不再清零连续未推进。
        assert!(RunStatus::Blocked.observed());

        let mut other = CronDef::default();
        other.record(run("b0", RunStatus::Blocked));
        other.record(run("p0", RunStatus::Progress));
        assert_eq!(other.fail_streak, 0);
        assert!(other.enabled);
    }

    /// 盘上旧定义还带着已退役的 defer_when_busy：照旧能读，不当坏文件。
    #[test]
    fn legacy_defer_when_busy_field_is_ignored_on_load() {
        let log = std::env::temp_dir().join(format!("rumi-cron-legacy-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&log);
        let dir = dir(&log);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c-legacy.json"),
            r#"{"id":"c-legacy","name":"旧定义","schedule":{"expr":"@every 10m"},"defer_when_busy":true,"enabled":true}"#,
        )
        .unwrap();
        let def = load(&log, "c-legacy").expect("退役字段不能把老定义读成坏文件");
        assert_eq!(def.name, "旧定义");
        assert!(def.enabled);
        let saved = serde_json::to_string(&def).unwrap();
        assert!(!saved.contains("defer_when_busy"), "{saved}");
        std::fs::remove_dir_all(&log).unwrap();
    }

    /// 单轮预算：缺省取节拍的 70%（每 10 分钟 → 7 分钟），显式分钟数优先。
    #[test]
    fn round_budget_defaults_to_cadence_and_explicit_minutes_win() {
        let due = 1_700_000_000_000i64;
        let mut def = CronDef::default();
        def.schedule.expr = "@every 10m".into();
        def.created_by.at = due;
        assert_eq!(def.round_budget_ms(due), 7 * 60_000);
        def.schedule.expr = "@every 1m".into();
        assert_eq!(def.round_budget_ms(due), 42_000);
        def.time_budget_minutes = 3;
        assert_eq!(def.round_budget_ms(due), 3 * 60_000);
        assert_eq!(human_duration(7 * 60_000), "7 分钟");
        assert_eq!(human_duration(42_000), "42 秒");
    }
}
