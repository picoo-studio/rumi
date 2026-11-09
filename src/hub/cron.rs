//! hub 内的定时任务调度（docs/plan/cron.md C 节）。
//!
//! 每 30 秒读一遍 `log/cron/*.json`：到点就按任务卡模板建一个普通任务（source=cron），
//! 走现有派发、任务卡和验收链路。错过多个周期只补最近一次；触发前先原子写 `last_due`，
//! 同一应运行时刻跨重启也只触发一次。上次运行未结束（或待确认）本次跳过并记录。
//! 失败不重试，连续失败到 `on_fail.pause_after` 次自动暂停；用户手动终止不计入。
//!
//! 机器归属：`machine` 与本机机器名比对（不区分大小写，互相包含即算），本机机器名依次取
//! 环境变量 `RUMI_MACHINE`、macOS 电脑名（`scutil --get ComputerName`）、`hostname`。
//! 例：`Mac Studio` 命中电脑名「briefguo的Mac Studio」，不命中「SM0397的MacBook Air」。
//! `machine` 为空或本机名都取不到时不执行。

use std::sync::Weak;

use crate::jobs::cron::{self, CronDef, CronRun, OnMiss, OnOverlap, RunStatus, Trigger};
use crate::jobs::cron_expr;
use crate::jobs::task::TaskStatus;
use crate::protocol::CronAction;

use super::*;

#[path = "cron_improve.rs"]
mod improve;

pub(super) const TICK_MS: i64 = 30_000;

pub(super) fn machine_names() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(name) = std::env::var("RUMI_MACHINE") {
        out.push(name);
    }
    for (cmd, args) in [
        ("scutil", &["--get", "ComputerName"][..]),
        ("hostname", &[][..]),
    ] {
        if let Ok(o) = std::process::Command::new(cmd).args(args).output() {
            if o.status.success() {
                out.push(String::from_utf8_lossy(&o.stdout).into_owned());
            }
        }
    }
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn machine_ok(names: &[String], want: &str) -> bool {
    let want = want.trim().to_lowercase();
    !want.is_empty()
        && names.iter().any(|name| {
            let name = name.to_lowercase();
            name.contains(&want) || want.contains(&name)
        })
}

pub(super) async fn run_ticks(hub: Weak<Mutex<Inner>>) {
    let period = std::time::Duration::from_millis(TICK_MS as u64);
    let mut every = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        every.tick().await;
        let Some(hub) = hub.upgrade() else { return };
        hub.lock().await.cron_tick(now_ms() as i64);
    }
}

/// 一次检查对某条定义的决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Decision {
    Idle,
    Fire {
        due: i64,
        trigger: Trigger,
    },
    Skip {
        due: i64,
        trigger: Trigger,
        reason: &'static str,
    },
    Await {
        due: i64,
        trigger: Trigger,
    },
}

/// 上次运行还没结束（或在等确认）。
pub(super) fn busy(def: &CronDef) -> bool {
    def.last()
        .is_some_and(|run| matches!(run.status, RunStatus::Started | RunStatus::AwaitConfirm))
}

/// 纯规则：现在该不该跑、下次什么时候。不碰磁盘。
pub(super) fn decide(def: &CronDef, now: i64) -> (Decision, i64) {
    let (Ok(spec), Ok(tz)) = (
        cron_expr::parse(&def.schedule.expr),
        cron_expr::tz_offset(&def.tz),
    ) else {
        return (Decision::Idle, 0);
    };
    let anchor = def.created_by.at;
    let next = cron_expr::next_after(&spec, tz, now, anchor).unwrap_or(0);
    if !def.enabled || def.next_run <= 0 || now < def.next_run {
        // 新定义第一次只排期，不补跑；未到点保持原排期。
        let keep = if def.enabled && def.next_run > 0 {
            def.next_run
        } else {
            next
        };
        return (Decision::Idle, keep);
    }
    let due = if def.last_due > 0 {
        cron_expr::missed(&spec, tz, def.last_due, now, anchor)
    } else {
        cron_expr::last_at_or_before(&spec, tz, now, anchor)
    };
    let Some(due) = due else {
        return (Decision::Idle, next);
    };
    let trigger = if due > def.next_run || now - due > 2 * TICK_MS {
        Trigger::Catchup
    } else {
        Trigger::Schedule
    };
    let decision = if trigger == Trigger::Catchup && def.on_miss == OnMiss::Skip {
        Decision::Skip {
            due,
            trigger,
            reason: "错过运行时刻，按设置不补跑",
        }
    } else if busy(def) && def.on_overlap == OnOverlap::Skip {
        Decision::Skip {
            due,
            trigger,
            reason: "上次运行未结束，本次跳过",
        }
    } else if def.confirm_first {
        Decision::Await { due, trigger }
    } else {
        Decision::Fire { due, trigger }
    };
    (decision, next)
}

/// 任务终态 → 运行状态；未结束返回 None。手动终止（cancelled / 已删）记 Stopped，不计失败。
pub(super) fn run_status(rec: &crate::jobs::task::TaskRecord) -> Option<RunStatus> {
    if rec.deleted {
        return Some(RunStatus::Stopped);
    }
    match rec.status {
        TaskStatus::Done => Some(RunStatus::Ok),
        TaskStatus::Failed => Some(RunStatus::Failed),
        TaskStatus::Cancelled => Some(RunStatus::Stopped),
        _ => None,
    }
}

/// 按任务卡模板写派发文本。首行是标题（任务列表用它）。
pub(super) fn render_card(def: &CronDef, run: &CronRun, dry: bool) -> String {
    let mut out = render_card_text(def, run, dry);
    if !dry {
        out.push_str(improve::OUTPUT_CONTRACT);
    }
    out
}

fn render_card_text(def: &CronDef, run: &CronRun, dry: bool) -> String {
    let card = &def.card;
    let title = if card.title.trim().is_empty() {
        def.name.as_str()
    } else {
        card.title.trim()
    };
    let mut out = format!("{title}\n");
    if !card.goal.is_empty() {
        out.push_str(&format!("目标：{}\n", card.goal));
    }
    out.push_str(&format!(
        "来源：定时任务「{}」（{}，{}），运行 {}。\n",
        def.name, def.id, def.schedule.human, run.run_id
    ));
    if dry {
        out.push_str("本次是试跑（dry-run）：只做标了 dry 的步骤，只出清单和分析，不改数据、不建分支、不开 PR。\n");
    }
    if !card.kind.is_empty() {
        out.push_str(&format!("类型：{}\n", card.kind));
    }
    if !card.scope_note.is_empty() {
        out.push_str(&format!("范围：{}\n", card.scope_note));
    }
    if !card.no_go.is_empty() {
        out.push_str(&format!("禁区：{}\n", card.no_go.join("；")));
    }
    if !card.decisions.is_empty() {
        out.push_str("已拍板：\n");
        for d in &card.decisions {
            out.push_str(&format!("- {}：{}（{}）\n", d.q, d.choice, d.why));
        }
    }
    if !card.steps.is_empty() {
        out.push_str("步骤：\n");
        let only_dry = dry && card.steps.iter().any(|s| s.dry);
        for s in card.steps.iter().filter(|s| !only_dry || s.dry) {
            out.push_str(&format!(
                "{}. {} — {}；验收：{}",
                s.n, s.title, s.target, s.check
            ));
            if !s.deps.is_empty() {
                let deps: Vec<String> = s.deps.iter().map(u32::to_string).collect();
                out.push_str(&format!("；依赖 {}", deps.join(",")));
            }
            out.push('\n');
        }
    }
    if !card.acceptance.is_empty() {
        out.push_str("验收：\n");
        for a in &card.acceptance {
            out.push_str(&format!("- {a}\n"));
        }
    }
    out
}

impl Inner {
    fn cron_log(&self) -> PathBuf {
        self.data.join("log")
    }

    fn cron_save(&self, def: &CronDef) {
        if let Err(error) = cron::save(&self.cron_log(), def) {
            crate::log_err(
                &self.data,
                &format!("定时任务 {} 保存失败：{error}", def.id),
            );
        }
    }

    fn cron_record(&mut self, def: &mut CronDef, run: CronRun) {
        let was_on = def.enabled;
        if let Err(error) = cron::append_run(&self.cron_log(), &run) {
            crate::log_err(
                &self.data,
                &format!("定时任务 {} 运行记录失败：{error}", def.id),
            );
        }
        let failed = run.status == RunStatus::Failed;
        def.record(run);
        if failed && def.on_fail.notify {
            self.note(&format!(
                "定时任务「{}」本次运行失败（连续 {} 次），不自动重试",
                def.name, def.fail_streak
            ));
        }
        if was_on && !def.enabled {
            self.note(&format!("定时任务「{}」{}", def.name, def.paused_reason));
        }
    }

    /// 把还在跑的运行记录按任务状态回写成终态。返回是否有变化。
    fn cron_refresh(&mut self, def: &mut CronDef, now: i64) -> bool {
        let pending: Vec<CronRun> = def
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Started && !run.task_id.is_empty())
            .cloned()
            .collect();
        let mut changed = false;
        for mut run in pending {
            let Some(rec) = crate::jobs::task::load(&self.data, &run.task_id) else {
                continue;
            };
            let Some(status) = run_status(&rec) else {
                continue;
            };
            if status == RunStatus::Ok && run.trigger != Trigger::Dry {
                match improve::create(&self.data, def, &run, &rec, now as u64) {
                    Ok(ids) if !ids.is_empty() => {
                        self.note(&format!(
                            "定时任务「{}」已创建 {} 条修复计划",
                            def.name,
                            ids.len()
                        ));
                        self.publish_tasks();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        crate::log_err(&self.data, &format!("复盘建卡失败：{error}"));
                        self.note(&format!("定时任务「{}」复盘建卡失败：{error}", def.name));
                        run.status = RunStatus::Failed;
                        run.ended_at = now;
                        run.reason = format!("复盘建卡失败：{error}");
                        self.cron_record(def, run);
                        changed = true;
                        continue;
                    }
                }
            }
            run.status = status;
            run.ended_at = now;
            run.reason = crate::agent::prompt::clip_head(rec.result.trim(), 200);
            self.cron_record(def, run);
            changed = true;
        }
        changed
    }

    pub(super) fn cron_tick(&mut self, now: i64) {
        let mut touched = false;
        for mut def in cron::load_all(&self.cron_log()) {
            let mut changed = self.cron_refresh(&mut def, now);
            if !machine_ok(&self.machine, &def.machine) {
                if changed {
                    self.cron_save(&def);
                    touched = true;
                }
                continue;
            }
            if def.schedule.human.is_empty() {
                def.schedule.human = cron_expr::human(&def.schedule.expr);
                changed = true;
            }
            let (decision, next) = decide(&def, now);
            if next != def.next_run {
                def.next_run = next;
                changed = true;
            }
            let due = match &decision {
                Decision::Idle => None,
                Decision::Fire { due, .. }
                | Decision::Skip { due, .. }
                | Decision::Await { due, .. } => Some(*due),
            };
            if let Some(due) = due {
                // 先落 last_due 再动作：中途崩了也不会对同一时刻再触发。
                def.last_due = due;
                self.cron_save(&def);
                changed = false;
                touched = true;
                match decision {
                    Decision::Fire { due, trigger } => {
                        self.cron_fire(&mut def, due, trigger, now, false)
                    }
                    Decision::Skip {
                        due,
                        trigger,
                        reason,
                    } => {
                        let run =
                            self.cron_run(&def, due, trigger, now, RunStatus::Skipped, reason);
                        self.cron_record(&mut def, run);
                    }
                    Decision::Await { due, trigger } => {
                        let run = self.cron_run(
                            &def,
                            due,
                            trigger,
                            now,
                            RunStatus::AwaitConfirm,
                            "首次运行，等待放行",
                        );
                        self.cron_record(&mut def, run);
                        self.note(&format!(
                            "定时任务「{}」首次运行待确认：在定时页按 a 放行，或先按 y 试跑",
                            def.name
                        ));
                    }
                    Decision::Idle => {}
                }
                self.cron_save(&def);
            }
            if changed {
                self.cron_save(&def);
                touched = true;
            }
        }
        if touched {
            self.publish_crons();
        }
        self.schedule();
    }

    pub(super) fn cron_run(
        &self,
        def: &CronDef,
        due: i64,
        trigger: Trigger,
        now: i64,
        status: RunStatus,
        reason: &str,
    ) -> CronRun {
        CronRun {
            run_id: format!("r{}", nid()),
            cron_id: def.id.clone(),
            due_at: due,
            fired_at: now,
            trigger,
            status,
            reason: reason.to_string(),
            ended_at: if status == RunStatus::Started { 0 } else { now },
            ..Default::default()
        }
    }

    /// 建 source=cron 的普通任务。执行者不在线记 skipped，不重试。
    pub(super) fn cron_fire(
        &mut self,
        def: &mut CronDef,
        due: i64,
        trigger: Trigger,
        now: i64,
        dry: bool,
    ) {
        let mut run = self.cron_run(def, due, trigger, now, RunStatus::Started, "");
        let dry = dry || def.dry_run;
        if dry {
            run.trigger = Trigger::Dry;
        }
        let owner = def.created_by.from.trim().to_string();
        let runner = if def.runner.trim().is_empty() {
            RUMI.to_string()
        } else {
            def.runner.trim().to_string()
        };
        if owner.is_empty() {
            run.status = RunStatus::Skipped;
            run.reason = "定时任务没有发起人（created_by.from）".into();
            run.ended_at = now;
            self.cron_record(def, run);
            return;
        }
        let text = render_card(def, &run, dry);
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.loop_on = true;
        flags.submission_id = format!(
            "{}{}:{}",
            crate::jobs::task::CRON_SUBMISSION,
            def.id,
            run.run_id
        );
        flags.edit = crate::protocol::is_rumi(&runner) && self.editors.contains(&owner);
        match self.assign(&runner, Scope::Room, &owner, None, text, flags) {
            Some(job_id) => {
                run.task_id = job_id;
                self.note(&format!(
                    "定时任务「{}」开始运行{}",
                    def.name,
                    if dry { "（试跑）" } else { "" }
                ));
            }
            None => {
                run.status = RunStatus::Skipped;
                run.reason = format!("执行者 {runner} 不在线");
                run.ended_at = now;
            }
        }
        self.cron_record(def, run);
    }

    pub(super) fn send_crons(&self, name: &str) {
        if let Some(tx) = self.clients.get(name) {
            let crons = cron::load_all(&self.cron_log()).iter().map(item).collect();
            let _ = deliver(tx, &ServerMsg::Crons { crons });
        }
    }

    pub(super) fn publish_crons(&self) {
        for name in &self.cron_subscribers {
            if self.clients.contains_key(name) {
                self.send_crons(name);
            }
        }
    }

    /// Cron 页 / `rumi cron` 的操作。只有发起人能管。
    pub(super) fn cron_control(
        &mut self,
        who: &str,
        id: &str,
        action: CronAction,
    ) -> Result<(), String> {
        let log = self.cron_log();
        let mut def = cron::load(&log, id).ok_or("定时任务不存在")?;
        if def.created_by.from != who {
            return Err("只能管理自己创建的定时任务".into());
        }
        let now = now_ms() as i64;
        match action {
            CronAction::Pause => {
                def.enabled = false;
                def.paused_reason = "手动暂停".into();
            }
            CronAction::Resume => {
                def.enabled = true;
                def.fail_streak = 0;
                def.paused_reason.clear();
                // 恢复后从现在起排期，不补暂停期间的。
                def.next_run = 0;
                def.next_run = decide(&def, now).1;
            }
            CronAction::Delete => {
                std::fs::remove_file(cron::dir(&log).join(format!("{}.json", def.id)))
                    .map_err(|error| format!("删除失败：{error}"))?;
                self.publish_crons();
                return Ok(());
            }
            CronAction::Run | CronAction::Dry | CronAction::Approve => {
                if !machine_ok(&self.machine, &def.machine) {
                    return Err(format!("这条只在「{}」执行，本机不跑", def.machine));
                }
                let mut due = now;
                if action == CronAction::Approve {
                    let Some(mut wait) = def
                        .last()
                        .filter(|run| run.status == RunStatus::AwaitConfirm)
                        .cloned()
                    else {
                        return Err("没有待放行的运行".into());
                    };
                    def.confirm_first = false;
                    due = wait.due_at;
                    wait.status = RunStatus::Stopped;
                    wait.reason = "已放行".into();
                    wait.ended_at = now;
                    self.cron_record(&mut def, wait);
                } else if busy(&def) && def.on_overlap == OnOverlap::Skip {
                    return Err("上次运行未结束（或待放行），先处理上一次".into());
                }
                let trigger = if action == CronAction::Dry {
                    Trigger::Dry
                } else {
                    Trigger::Manual
                };
                self.cron_fire(&mut def, due, trigger, now, action == CronAction::Dry);
            }
        }
        self.cron_save(&def);
        self.publish_crons();
        Ok(())
    }

    /// 新建或覆盖（`ClientMsg::CronSave`）。发起人固定为 who；校验表达式与时区，算好下次运行。
    pub(super) fn cron_put(&mut self, who: &str, json: &str) -> Result<String, String> {
        let mut def: CronDef =
            serde_json::from_str(json).map_err(|e| format!("定时任务格式不对：{e}"))?;
        let spec = cron_expr::parse(&def.schedule.expr)?;
        cron_expr::tz_offset(&def.tz)?;
        if def.name.trim().is_empty() {
            return Err("定时任务缺少名称".into());
        }
        let log = self.cron_log();
        if def.id.trim().is_empty() {
            def.id = format!("c-{}", nid());
        }
        let updating = if let Some(old) = cron::load(&log, &def.id) {
            if old.created_by.from != who {
                return Err("不是创建人，不能更新定时任务".into());
            }
            def.runs = old.runs;
            def.last_due = old.last_due;
            def.fail_streak = old.fail_streak;
            def.created_by = old.created_by;
            true
        } else {
            false
        };
        let now = now_ms() as i64;
        def.created_by.from = who.to_string();
        if def.created_by.at <= 0 {
            def.created_by.at = now;
        }
        if def.created_by.kind.is_empty() {
            def.created_by.kind = "chat".into();
        }
        def.schedule.human = cron_expr::human(&def.schedule.expr);
        def.next_run = 0;
        def.next_run = decide(&def, now).1;
        drop(spec);
        cron::save(&log, &def).map_err(|e| format!("保存失败：{e}"))?;
        self.publish_crons();
        let next = if def.next_run > 0 {
            crate::jobs::format_ts(def.next_run as u64)
        } else {
            "未排期".into()
        };
        Ok(format!(
            "已{}定时任务「{}」：{}，下次运行 {next}",
            if updating { "更新" } else { "创建" },
            def.name,
            def.schedule.human
        ))
    }
}

pub(super) fn verb(action: CronAction) -> &'static str {
    match action {
        CronAction::Pause => "暂停",
        CronAction::Resume => "恢复",
        CronAction::Run => "开始运行",
        CronAction::Dry => "开始试跑",
        CronAction::Delete => "删除",
        CronAction::Approve => "放行",
    }
}

fn snake<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// 定义 → Cron 页一行。
pub(super) fn item(def: &CronDef) -> crate::protocol::CronItem {
    crate::protocol::CronItem {
        id: def.id.clone(),
        name: def.name.clone(),
        human: if def.schedule.human.is_empty() {
            cron_expr::human(&def.schedule.expr)
        } else {
            def.schedule.human.clone()
        },
        expr: def.schedule.expr.clone(),
        tz: def.tz.clone(),
        machine: def.machine.clone(),
        runner: if def.runner.is_empty() {
            RUMI.into()
        } else {
            def.runner.clone()
        },
        owner: def.created_by.from.clone(),
        enabled: def.enabled,
        dry_run: def.dry_run,
        confirm_first: def.confirm_first,
        next_run: if def.enabled { def.next_run } else { 0 },
        fail_streak: def.fail_streak,
        paused_reason: def.paused_reason.clone(),
        goal: def.card.goal.clone(),
        steps: def
            .card
            .steps
            .iter()
            .map(|s| format!("{}. {}", s.n, s.title))
            .collect(),
        acceptance: def.card.acceptance.clone(),
        runs: def
            .runs
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(|run| crate::protocol::CronRunItem {
                run_id: run.run_id.clone(),
                status: snake(&run.status),
                trigger: snake(&run.trigger),
                due_at: run.due_at,
                fired_at: run.fired_at,
                task_id: run.task_id.clone(),
                reason: run.reason.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    #[tokio::test]
    async fn cron_put_update_preserves_history_and_owner() {
        let data = std::env::temp_dir().join(format!("rumi-cron-put-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let log = data.join("log");
        let mut inner = hub.inner.lock().await;
        let mut def = CronDef {
            id: "c-fiction".into(),
            name: "虚构巡检".into(),
            machine: "fictional-node".into(),
            ..Default::default()
        };
        assert!(inner
            .cron_put("fictional-owner", &serde_json::to_string(&def).unwrap())
            .unwrap()
            .starts_with("已创建"));
        let mut old = cron::load(&log, &def.id).unwrap();
        old.created_by.kind = "slash".into();
        old.created_by.at = 123;
        old.last_due = 456;
        old.fail_streak = 2;
        old.runs.push(CronRun {
            run_id: "r-fiction".into(),
            cron_id: old.id.clone(),
            status: RunStatus::Failed,
            ..Default::default()
        });
        cron::save(&log, &old).unwrap();
        def.card.goal = "更新后的目标".into();
        def.card.acceptance = vec!["虚构检查通过".into()];
        def.card.steps = vec![crate::jobs::cron::CardStep {
            n: 1,
            title: "检查虚构节点".into(),
            ..Default::default()
        }];
        def.schedule.expr = "@every 2h".into();
        def.created_by.from = "forged-owner".into();
        def.created_by.at = 999;
        def.created_by.kind = "forged".into();
        let json = serde_json::to_string(&def).unwrap();
        let before = std::fs::read(cron::dir(&log).join(format!("{}.json", def.id))).unwrap();
        assert!(inner
            .cron_put("fictional-other", &json)
            .unwrap_err()
            .contains("不是创建人"));
        assert_eq!(
            std::fs::read(cron::dir(&log).join(format!("{}.json", def.id))).unwrap(),
            before
        );
        assert!(inner
            .cron_put("fictional-owner", &json)
            .unwrap()
            .starts_with("已更新"));
        let updated = cron::load(&log, &def.id).unwrap();
        assert_eq!(updated.id, old.id);
        assert_eq!(updated.runs, old.runs);
        assert_eq!(updated.last_due, old.last_due);
        assert_eq!(updated.fail_streak, old.fail_streak);
        assert_eq!(updated.created_by, old.created_by);
        assert_eq!(updated.card, def.card);
        assert_eq!(updated.schedule.expr, def.schedule.expr);
        assert_eq!(updated.schedule.human, cron_expr::human(&def.schedule.expr));
        assert!(updated.next_run > now_ms() as i64);
        drop(inner);
        std::fs::remove_dir_all(data).unwrap();
    }

    fn daily(next_run: i64, last_due: i64) -> CronDef {
        CronDef {
            id: "c-1".into(),
            name: "每日".into(),
            machine: "Mac Studio".into(),
            confirm_first: false,
            next_run,
            last_due,
            ..Default::default()
        }
    }

    /// 2026-11-03 03:00 上海。
    fn d3(day: i64) -> i64 {
        let base = 1_793_646_000_000; // 2026-11-02T19:00Z = 11-03 03:00 +08
        base + (day - 3) * 1440 * MIN
    }

    #[test]
    fn base_constant_is_shanghai_three_am() {
        let spec = cron_expr::parse("0 3 * * *").unwrap();
        assert_eq!(
            cron_expr::next_after(&spec, 480, d3(3) - MIN, 0),
            Some(d3(3))
        );
    }

    #[test]
    fn new_def_only_schedules_without_firing() {
        let (d, next) = decide(&daily(0, 0), d3(3) + 5 * MIN);
        assert_eq!((d, next), (Decision::Idle, d3(4)));
    }

    #[test]
    fn on_time_fires_once_and_same_due_never_again() {
        let def = daily(d3(3), d3(2));
        let (d, next) = decide(&def, d3(3) + 10_000);
        assert_eq!(
            d,
            Decision::Fire {
                due: d3(3),
                trigger: Trigger::Schedule
            }
        );
        assert_eq!(next, d3(4));
        // 重启后从磁盘读到 last_due = d3(3)：同一时刻不再触发。
        let after = daily(d3(3), d3(3));
        assert_eq!(decide(&after, d3(3) + 40_000).0, Decision::Idle);
    }

    #[test]
    fn missed_runs_catch_up_once() {
        // 11-01 跑过，hub 停到 11-05 10:00：只补 11-05 03:00 这一次。
        let def = daily(d3(2), d3(1));
        let (d, next) = decide(&def, d3(5) + 7 * 60 * MIN);
        assert_eq!(
            d,
            Decision::Fire {
                due: d3(5),
                trigger: Trigger::Catchup
            }
        );
        let after = CronDef {
            last_due: d3(5),
            next_run: next,
            ..def.clone()
        };
        assert_eq!(
            decide(&after, d3(5) + 7 * 60 * MIN + 30_000).0,
            Decision::Idle
        );
        let skip = CronDef {
            on_miss: OnMiss::Skip,
            ..def
        };
        assert!(matches!(
            decide(&skip, d3(5) + 7 * 60 * MIN).0,
            Decision::Skip { .. }
        ));
    }

    #[test]
    fn overlap_skips_and_first_run_awaits_confirm() {
        let mut def = daily(d3(3), d3(2));
        def.runs.push(CronRun {
            run_id: "a".into(),
            status: RunStatus::Started,
            ..Default::default()
        });
        assert!(
            matches!(decide(&def, d3(3)).0, Decision::Skip { reason, .. } if reason.contains("未结束"))
        );
        def.on_overlap = OnOverlap::Queue;
        assert!(matches!(decide(&def, d3(3)).0, Decision::Fire { .. }));
        let first = CronDef {
            confirm_first: true,
            ..daily(d3(3), d3(2))
        };
        assert!(matches!(decide(&first, d3(3)).0, Decision::Await { .. }));
    }

    #[test]
    fn disabled_never_fires() {
        let def = CronDef {
            enabled: false,
            ..daily(d3(3), d3(2))
        };
        assert_eq!(decide(&def, d3(3)).0, Decision::Idle);
    }

    #[test]
    fn wrong_machine_never_runs() {
        let studio = vec!["briefguo的Mac Studio".to_string(), "Mac".to_string()];
        let air = vec![
            "SM0397的MacBook Air".to_string(),
            "SMC20502.local".to_string(),
        ];
        assert!(machine_ok(&studio, "Mac Studio"));
        assert!(!machine_ok(&air, "Mac Studio"));
        assert!(!machine_ok(&studio, ""));
        assert!(!machine_ok(&[], "Mac Studio"));
    }

    #[test]
    fn manual_stop_not_counted_as_failure() {
        use crate::jobs::task::TaskRecord;
        let rec = |status| TaskRecord {
            status,
            ..Default::default()
        };
        assert_eq!(run_status(&rec(TaskStatus::Done)), Some(RunStatus::Ok));
        assert_eq!(
            run_status(&rec(TaskStatus::Failed)),
            Some(RunStatus::Failed)
        );
        assert_eq!(
            run_status(&rec(TaskStatus::Cancelled)),
            Some(RunStatus::Stopped)
        );
        assert_eq!(run_status(&rec(TaskStatus::Paused)), None);
        assert_eq!(
            run_status(&TaskRecord {
                deleted: true,
                ..Default::default()
            }),
            Some(RunStatus::Stopped)
        );
    }

    #[test]
    fn card_text_has_title_first_and_dry_note() {
        let mut def = daily(0, 0);
        def.card.title = "归档".into();
        def.card.steps.push(crate::jobs::cron::CardStep {
            n: 1,
            title: "选清单".into(),
            target: "log/task".into(),
            check: "10 条".into(),
            deps: vec![],
            dry: false,
        });
        let run = CronRun {
            run_id: "r1".into(),
            ..Default::default()
        };
        let text = render_card(&def, &run, true);
        assert!(text.starts_with("归档\n"));
        assert!(text.contains("试跑") && text.contains("1. 选清单 — log/task；验收：10 条"));
        assert!(!render_card(&def, &run, false).contains("试跑"));
    }
}

#[cfg(test)]
mod builtin_tests {
    use super::*;

    #[test]
    fn builtin_dry_card_lists_only_steps_1_3_4() {
        let def = crate::jobs::archive_clean::builtin("alice", 0);
        let run = CronRun::default();
        let dry = render_card(&def, &run, true);
        assert!(dry.contains("1. 选清单") && dry.contains("3. 分析") && dry.contains("4. 去重"));
        assert!(!dry.contains("2. 归档") && !dry.contains("5. 移除") && !dry.contains("7. 开 PR"));
        assert!(render_card(&def, &run, false).contains("7. 开 PR"));
    }
}
