//! 定时任务定义与运行记录（docs/plan/cron.md B 节）。
//!
//! 定义存 `log/cron/<id>.json`（写临时文件再 rename），运行记录追加 `log/cron/runs/<id>.jsonl`。
//! 字段全带 serde 默认，旧文件缺字段也能读。本模块只管数据，不调度。

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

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

/// 到点生成普通任务用的任务卡模板。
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
    Failed,
    AwaitConfirm,
    /// 用户手动终止，不计入连续失败。
    Stopped,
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
    pub status: RunStatus,
    pub reason: String,
    pub ended_at: i64,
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
    pub enabled: bool,
    pub dry_run: bool,
    pub confirm_first: bool,
    pub created_by: CreatedBy,
    /// 调度器缓存的下次运行（ms）；0 = 未算。
    pub next_run: i64,
    /// 最近一次已触发的应运行时刻，用于跨重启去重。
    pub last_due: i64,
    pub fail_streak: u32,
    pub paused_reason: String,
    /// 最近 RECENT_RUNS 条摘要，最新在后。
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
            enabled: true,
            dry_run: false,
            confirm_first: true,
            created_by: CreatedBy::default(),
            next_run: 0,
            last_due: 0,
            fail_streak: 0,
            paused_reason: String::new(),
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
            RunStatus::Ok => self.fail_streak = 0,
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
        let extra = self.runs.len().saturating_sub(RECENT_RUNS);
        self.runs.drain(..extra);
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
    if !safe_id(cron_id) {
        return Vec::new();
    }
    let text = std::fs::read_to_string(dir(log).join("runs").join(format!("{cron_id}.jsonl")))
        .unwrap_or_default();
    let mut out: Vec<CronRun> = Vec::new();
    for run in text
        .lines()
        .filter_map(|l| serde_json::from_str::<CronRun>(l).ok())
    {
        match out.iter_mut().find(|r| r.run_id == run.run_id) {
            Some(old) => *old = run,
            None => out.push(run),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("rumi-cron-{}", crate::protocol::nid()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn run(id: &str, status: RunStatus) -> CronRun {
        CronRun {
            run_id: id.into(),
            cron_id: "c-1".into(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn cron_def_old_json_defaults() {
        let def: CronDef = serde_json::from_str(r#"{"id":"c-1","name":"x","future":1}"#).unwrap();
        assert_eq!(def.tz, "Asia/Shanghai");
        assert!(def.enabled && def.confirm_first);
        assert_eq!(def.on_miss, OnMiss::RunOnce);
        assert_eq!(def.on_overlap, OnOverlap::Skip);
        assert_eq!(def.on_fail.pause_after, 3);
        assert_eq!(def.schedule.expr, "0 3 * * *");
    }

    #[test]
    fn save_load_roundtrip_and_bad_id() {
        let log = tmp();
        let def = CronDef {
            id: "c-daily".into(),
            name: "每日归档".into(),
            ..Default::default()
        };
        save(&log, &def).unwrap();
        assert_eq!(load(&log, "c-daily").unwrap(), def);
        std::fs::write(dir(&log).join("bad.json"), "{").unwrap();
        assert_eq!(load_all(&log), vec![def.clone()]);
        assert!(save(
            &log,
            &CronDef {
                id: "../x".into(),
                ..def
            }
        )
        .is_err());
        assert!(load(&log, "../x").is_none());
        let _ = std::fs::remove_dir_all(&log);
    }

    #[test]
    fn runs_append_and_latest_wins() {
        let log = tmp();
        append_run(&log, &run("r1", RunStatus::Started)).unwrap();
        append_run(&log, &run("r2", RunStatus::Skipped)).unwrap();
        append_run(&log, &run("r1", RunStatus::Ok)).unwrap();
        let runs = load_runs(&log, "c-1");
        assert_eq!(runs.len(), 2);
        assert_eq!(
            (runs[0].run_id.as_str(), runs[0].status),
            ("r1", RunStatus::Ok)
        );
        let _ = std::fs::remove_dir_all(&log);
    }

    #[test]
    fn fail_streak_auto_pauses_and_stop_not_counted() {
        let mut def = CronDef::default();
        def.record(run("a", RunStatus::Failed));
        def.record(run("b", RunStatus::Stopped));
        def.record(run("c", RunStatus::Failed));
        assert!(def.enabled);
        def.record(run("d", RunStatus::Failed));
        assert!(!def.enabled && def.paused_reason.contains("3"));
        def.enabled = true;
        def.record(run("e", RunStatus::Ok));
        assert_eq!(def.fail_streak, 0);
    }

    #[test]
    fn recent_runs_capped_and_updated_in_place() {
        let mut def = CronDef::default();
        for i in 0..25 {
            def.record(run(&format!("r{i}"), RunStatus::Started));
        }
        assert_eq!(def.runs.len(), RECENT_RUNS);
        assert_eq!(def.runs[0].run_id, "r5");
        def.record(run("r24", RunStatus::Ok));
        assert_eq!(def.runs.len(), RECENT_RUNS);
        assert_eq!(def.last().unwrap().status, RunStatus::Ok);
    }
}
