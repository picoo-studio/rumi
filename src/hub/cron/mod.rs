//! hub 内的定时任务调度。
//!
//! 每 30 秒读一遍 `log/cron/*.json`：到点就按任务卡模板建一个普通任务（source=cron），
//! 走现有派发、任务卡和验收链路。错过多个周期只补最近一次；触发前先原子写 `last_due`，
//! 同一应运行时刻跨重启也只触发一次。上次运行未结束本次跳过并记录。
//! 新建或更新后按计划直接运行，不再先放行。执行者是 rumi 或已配置 bot 时由本进程拉起，
//! 不要求其以在线设备连着；一时派不出去不记 skipped，等能跑时再补。
//! 失败不重试，连续失败到 `on_fail.pause_after` 次自动暂停；用户手动终止不计入。
//!
//! 机器归属：`machine` 与本机机器名比对（不区分大小写，互相包含即算），本机机器名依次取
//! 环境变量 `RUMI_MACHINE`、macOS 电脑名（`scutil --get ComputerName`）、`hostname`。
//! 例：`Mac Studio` 命中电脑名「briefguo的Mac Studio」，不命中「SM0397的MacBook Air」。
//! `machine` 为空或本机名都取不到时不执行。

use std::sync::Weak;

use crate::dispatch_log::cron::{self, CronDef, CronRun, OnMiss, OnOverlap, RunStatus, Trigger};
use crate::dispatch_log::cron_expr;
use crate::dispatch_log::task::TaskStatus;
use rumi_core::protocol::CronAction;

use super::*;

pub(super) const TICK_MS: i64 = 30_000;

/// 自愈复盘离线后最多回看几个汇总窗口。
const SELF_HEAL_MAX_WINDOWS: i64 = 7;
/// 自愈复盘一次最多交给模型的新签名数，其余留到下一轮。
const SELF_HEAL_MAX_SIGS: usize = 5;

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
}

/// 上次运行还没结束。
pub(super) fn busy(def: &CronDef) -> bool {
    def.last()
        .is_some_and(|run| run.status == RunStatus::Started)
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
    // 自愈复盘错过运行总是补跑一次，不看 on_miss。
    let decision =
        if trigger == Trigger::Catchup && def.on_miss == OnMiss::Skip && def.self_heal.is_none() {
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
        } else {
            Decision::Fire { due, trigger }
        };
    (decision, next)
}

/// 任务终态 → 运行状态；未结束返回 None。手动终止（cancelled / 已删）记 Stopped，不计失败。
pub(super) fn run_status(rec: &crate::dispatch_log::task::TaskRecord) -> Option<RunStatus> {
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
    render_card_text(def, run, dry)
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
    pub(super) fn run_data_prune(&mut self, now: i64) {
        if self.last_prune_ms > 0 && now.saturating_sub(self.last_prune_ms) < 24 * 3600 * 1000 {
            return;
        }
        match super::prune::run(&self.data, now as u64) {
            Ok(summary) => {
                self.last_prune_ms = now;
                if summary.changed() {
                    crate::log_err(&self.data, &format!("数据清理完成：{}", summary.describe()));
                }
            }
            Err(error) => {
                self.last_prune_ms = now;
                crate::log_err(&self.data, &format!("数据清理失败：{error}"));
            }
        }
    }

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
            // 定时属于后台 lane：系统消息只广播，不进房间历史。
            self.note_live(&format!(
                "定时任务「{}」本次运行失败（连续 {} 次），不自动重试",
                def.name, def.fail_streak
            ));
        }
        if was_on && !def.enabled {
            self.note_live(&format!("定时任务「{}」{}", def.name, def.paused_reason));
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
            let Some(rec) = crate::dispatch_log::task::load(&self.data, &run.task_id) else {
                continue;
            };
            let Some(status) = run_status(&rec) else {
                continue;
            };
            run.status = status;
            run.ended_at = now;
            run.reason = rec.result.trim().to_string();
            self.cron_record(def, run);
            changed = true;
        }
        changed
    }

    pub(super) fn cron_tick(&mut self, now: i64) {
        self.run_data_prune(now);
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
            // 存量待放行视为已放行，由这次调度直接开跑；不改磁盘里的历史字段以外的定义。
            if let Some(wait) = def
                .last()
                .filter(|run| run.status == RunStatus::AwaitConfirm)
                .cloned()
            {
                def.confirm_first = false;
                let mut closed = wait.clone();
                closed.status = RunStatus::Stopped;
                closed.reason = "已按新规则自动放行".into();
                closed.ended_at = now;
                self.cron_record(&mut def, closed);
                if def.last_due >= wait.due_at {
                    def.last_due = wait.due_at.saturating_sub(1);
                }
                def.next_run = wait.due_at;
                changed = true;
            }
            if def.confirm_first {
                def.confirm_first = false;
                changed = true;
            }
            let (mut decision, next) = decide(&def, now);
            if let Decision::Skip { due, trigger, .. } = &decision {
                if self.cron_deferred.get(&def.id) == Some(due) {
                    decision = Decision::Fire {
                        due: *due,
                        trigger: *trigger,
                    };
                }
            }
            if next != def.next_run {
                def.next_run = next;
                changed = true;
            }
            let due = match &decision {
                Decision::Idle => None,
                Decision::Fire { due, .. } | Decision::Skip { due, .. } => Some(*due),
            };
            if let Some(due) = due {
                // 先落 last_due 再动作：中途崩了也不会对同一时刻再触发。
                // 派不出去时再把 last_due 改回去，下个 tick 继续试，不记 skipped。
                let prev_last_due = def.last_due;
                def.last_due = due;
                self.cron_save(&def);
                changed = false;
                touched = true;
                match decision {
                    Decision::Fire { due, trigger } => {
                        if !self.cron_fire(&mut def, due, trigger, now, false) {
                            def.last_due = prev_last_due;
                            def.next_run = due;
                            self.cron_deferred.insert(def.id.clone(), due);
                        } else {
                            self.cron_deferred.remove(&def.id);
                        }
                    }
                    Decision::Skip {
                        due,
                        trigger,
                        reason,
                    } => {
                        let run =
                            self.cron_run(&def, due, trigger, now, RunStatus::Skipped, reason);
                        self.cron_record(&mut def, run);
                        self.cron_deferred.remove(&def.id);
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

    /// 建 source=cron 的普通任务。
    /// 执行者是 rumi 或已配置 bot 时由本进程拉起，不要求其以在线设备连着。
    /// 一时派不出去返回 false：调用方不记 skipped、不占这次应运行时刻，稍后补跑。
    pub(super) fn cron_fire(
        &mut self,
        def: &mut CronDef,
        due: i64,
        trigger: Trigger,
        now: i64,
        dry: bool,
    ) -> bool {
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
            return true;
        }
        // 任务线还在跑就不派：cron 只占空当，不跟用户任务抢队列位。
        // 记 Skipped 而不是排队——排队会在本地攒成多条 cron 卡，把任务线挤在后面。
        // defer_when_busy=true 的卡改成延后重试：返回 false 由调用方回滚 last_due 并记 deferred，
        // 下个 tick 强制补跑，避免任务线被长任务占住时巡检整轮停摆。
        if let Some(host) = self.runner_host(&runner) {
            let busy = self.node_task_count(&host);
            if busy > 0 && !def.defer_when_busy {
                run.status = RunStatus::Skipped;
                run.reason = format!("任务线还有 {busy} 个在跑，本轮跳过");
                run.ended_at = now;
                self.cron_record(def, run);
                return true;
            }
            if busy > 0 {
                // 只在第一次推迟时广播一次，避免每个 tick 刷屏。
                if self.cron_deferred.get(&def.id) != Some(&due) {
                    self.note_live(&format!(
                        "⏰ 定时任务「{}」因任务线忙延后，空出后补跑",
                        def.name
                    ));
                }
                return false;
            }
        }
        let text = match def.self_heal.clone() {
            Some(gate) => match self.self_heal_digest(def, &gate, now) {
                Some((sigs, digest)) => {
                    run.sigs = sigs;
                    let mut text = render_card_text(def, &run, dry);
                    text.push_str(&digest);
                    text
                }
                None => {
                    run.status = RunStatus::Skipped;
                    run.reason = "没有新的失败签名，本次不派发".into();
                    run.ended_at = now;
                    self.cron_record(def, run);
                    return true;
                }
            },
            None => render_card(def, &run, dry),
        };
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.cron = true;
        flags.submission_id = format!(
            "{}{}:{}",
            crate::dispatch_log::task::CRON_SUBMISSION,
            def.id,
            run.run_id
        );
        flags.edit = rumi_core::protocol::is_rumi(&runner) && self.editors.contains(&owner);
        match self.assign(&runner, Scope::Room, &owner, None, text, flags) {
            Some(job_id) => {
                run.task_id = job_id;
                // 后台 lane：只广播系统消息，主会话 hist.json 零新增。
                self.note_live(&format!(
                    "⏰ 定时任务「{}」开始运行{}",
                    def.name,
                    if dry { "（试跑）" } else { "" }
                ));
            }
            None => {
                // 不记 skipped，留给调用方下次再试或进程起来后补跑。
                return false;
            }
        }
        self.cron_record(def, run);
        true
    }

    /// 自愈复盘：代码汇总窗口内的失败签名，去掉已复盘、已建卡、已修复的，只剩新签名才派发。
    fn self_heal_digest(
        &self,
        def: &CronDef,
        gate: &cron::SelfHeal,
        now: i64,
    ) -> Option<(Vec<String>, String)> {
        use crate::dispatch_log::{health, task};
        let window_ms = i64::from(gate.window_hours.max(1)) * 3_600_000;
        let runs = cron::load_runs(&self.cron_log(), &def.id);
        let counted = |run: &&CronRun| {
            run.trigger != Trigger::Dry && matches!(run.status, RunStatus::Ok | RunStatus::Started)
        };
        // 离线错过的时段也要覆盖：从上次成功运行算起，最多回看 SELF_HEAL_MAX_WINDOWS 个窗口。
        let last_ok = runs
            .iter()
            .filter(|run| run.status == RunStatus::Ok && run.trigger != Trigger::Dry)
            .map(|run| run.fired_at)
            .max();
        let mut since = now - window_ms;
        if let Some(at) = last_ok {
            since = since.min(at).max(now - window_ms * SELF_HEAL_MAX_WINDOWS);
        }
        let reviewed: std::collections::BTreeSet<String> = runs
            .iter()
            .filter(counted)
            .flat_map(|run| run.sigs.iter().cloned())
            .collect();
        let repo = std::env::current_dir().ok();
        let data = self.data.clone();
        let own = def.id.clone();
        // 复盘自己的运行和它派出的修复不计，避免自激。
        let skip = |job: &str| {
            let id = task::owner(&data, job).unwrap_or_else(|| job.to_string());
            task::load(&data, &id).is_some_and(|record| {
                task::cron_of(&record.source.submission_id) == Some(own.as_str())
            })
        };
        let fresh: Vec<health::SigStat> = health::scan(&self.data, since.max(0) as u64, skip)
            .into_iter()
            .filter(|stat| stat.qualifies(gate.min_count, gate.min_threads))
            .filter(|stat| !reviewed.contains(&stat.sig))
            .filter(|stat| {
                !repo
                    .as_deref()
                    .is_some_and(|repo| health::fixed_in_git(repo, &stat.sig))
            })
            .take(SELF_HEAL_MAX_SIGS)
            .collect();
        if fresh.is_empty() {
            return None;
        }
        let hours = ((now - since).max(0) / 3_600_000).max(1) as u64;
        let sigs = fresh.iter().map(|stat| stat.sig.clone()).collect();
        Some((sigs, health::digest(&fresh, hours)))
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
    ) -> Result<String, String> {
        let log = self.cron_log();
        let mut def = cron::load(&log, id).ok_or("定时任务不存在")?;
        if !self.may_manage_cron(who, &def.created_by.from) {
            return Err(cron_owner_refusal(&def.created_by.from, who));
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
                return Ok(format!("定时任务 {id} 已删除"));
            }
            CronAction::Approve => {
                // 兼容旧客户端：若还有待放行记录则自动开跑，否则说明已不再需要放行。
                def.confirm_first = false;
                if let Some(mut wait) = def
                    .last()
                    .filter(|run| run.status == RunStatus::AwaitConfirm)
                    .cloned()
                {
                    if !machine_ok(&self.machine, &def.machine) {
                        return Err(format!("这条只在「{}」执行，本机不跑", def.machine));
                    }
                    let due = wait.due_at;
                    wait.status = RunStatus::Stopped;
                    wait.reason = "已按新规则自动放行".into();
                    wait.ended_at = now;
                    self.cron_record(&mut def, wait);
                    let _ = self.cron_fire(&mut def, due, Trigger::Manual, now, false);
                    self.cron_save(&def);
                    self.publish_crons();
                    return Ok("这条定时任务已按新规则自动放行并开始运行；以后不需要再放行".into());
                }
                self.cron_save(&def);
                self.publish_crons();
                return Ok(
                    "定时任务不再需要首次放行，创建或更新后会按计划直接运行。如需立即跑一次，用 run。"
                        .into(),
                );
            }
            CronAction::Run | CronAction::Dry => {
                if !machine_ok(&self.machine, &def.machine) {
                    return Err(format!("这条只在「{}」执行，本机不跑", def.machine));
                }
                if busy(&def) && def.on_overlap == OnOverlap::Skip {
                    return Err("上次运行未结束，先处理上一次".into());
                }
                let trigger = if action == CronAction::Dry {
                    Trigger::Dry
                } else {
                    Trigger::Manual
                };
                if !self.cron_fire(&mut def, now, trigger, now, action == CronAction::Dry) {
                    return Err("现在没法拉起执行，稍后会再试，不必放行".into());
                }
            }
        }
        self.cron_save(&def);
        self.publish_crons();
        Ok(format!("定时任务 {id} 已{}", verb(action)))
    }

    /// 谁能管这条定时任务：创建人本人；工作区主人本人和代主人执行的 rumi 可以管所有人建的。
    /// 其他普通用户之间互相隔离。
    fn may_manage_cron(&self, who: &str, creator: &str) -> bool {
        self.same_identity(creator, who)
            || self.is_workspace_owner_identity(who)
            || (rumi_core::protocol::is_rumi(who) && self.editor.is_some())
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
            if !self.may_manage_cron(who, &old.created_by.from) {
                return Err(cron_owner_refusal(&old.created_by.from, who));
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
        // 更新保留原创建人：rumi 代主人改详情不改归属。
        if !updating {
            def.created_by.from = who.to_string();
        }
        if def.created_by.at <= 0 {
            def.created_by.at = now;
        }
        if def.created_by.kind.is_empty() {
            def.created_by.kind = "chat".into();
        }
        def.schedule.human = cron_expr::human(&def.schedule.expr);
        def.confirm_first = false;
        def.next_run = 0;
        def.next_run = decide(&def, now).1;
        drop(spec);
        cron::save(&log, &def).map_err(|e| format!("保存失败：{e}"))?;
        self.publish_crons();
        let next = if def.next_run > 0 {
            crate::dispatch_log::format_ts(def.next_run as u64)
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

fn cron_owner_refusal(creator: &str, who: &str) -> String {
    format!(
        "定时任务由「{creator}」创建，「{who}」不能操作：只有创建人、工作区主人或代主人执行的 rumi 可以更新、运行、试跑、暂停、恢复、删除；其他用户只能管自己建的"
    )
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
pub(super) fn item(def: &CronDef) -> rumi_core::protocol::CronItem {
    rumi_core::protocol::CronItem {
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
        confirm_first: false,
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
            .map(|run| rumi_core::protocol::CronRunItem {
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
mod permission_tests {
    use super::super::{Hub, Outbox};
    use super::{now_ms, CronDef, RunStatus, Trigger};
    use crate::dispatch_log::task::TaskStatus;
    use crate::hub::types::{AskFlags, Life};
    use crate::hub::Hist;
    use rumi_core::protocol::{Phase, Scope};
    use std::path::PathBuf;

    #[tokio::test]
    async fn workspace_owner_can_manage_other_creators_but_users_remain_isolated() {
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner.editor = Some("workspace-owner".into());
            assert!(inner.may_manage_cron("workspace-owner", "another-user"));
            assert!(inner.may_manage_cron("another-user", "another-user"));
            assert!(!inner.may_manage_cron("third-user", "another-user"));
            assert!(inner.may_manage_cron("rumi", "workspace-owner"));
            assert!(inner.may_manage_cron("rumi", "another-user"));
        }
        hub.shutdown().await;
    }

    /// 后台 job 落幕时的终态回报不得写聊天历史：此时 job 已经离开 jobs 表，闸门不能
    /// 靠「还在表里」判定；回报本身要带卡号与失败摘要，不能只剩「已停止」两字。
    #[tokio::test]
    async fn cron_terminal_report_leaves_chat_history_untouched() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.push_room(Hist::Sys {
                text: "以前的一条系统消息".into(),
                ts: 1,
                tag: String::new(),
                task_id: String::new(),
            });
            inner.scheduling = true;
            let mut def = lane_def();
            let now = now_ms() as i64;
            assert!(inner.cron_fire(&mut def, now, Trigger::Manual, now, false));
            let job_id = def.last().expect("run recorded").task_id.clone();
            let host = super::super::util::job_host(&inner.jobs[&job_id]).to_string();
            inner.jobs.get_mut(&job_id).expect("cron job enqueued").life = Life::Inflight;
            inner.finish_inflight(
                &host,
                &job_id,
                Phase::Error,
                rumi_core::protocol::STOPPED.into(),
                None,
            );
            assert!(
                !inner.jobs.contains_key(&job_id),
                "终态后 job 应离开 jobs 表"
            );
            assert_eq!(
                inner.room.len(),
                1,
                "cron 终态回报进了房间记录：{:?}",
                inner.room
            );
            assert_eq!(
                room_rows(&data).len(),
                1,
                "cron 终态回报给主会话 hist.json 加了行"
            );
            let reports = prog_texts(&inner, "cron-runner");
            let report = reports
                .iter()
                .find(|text| text.starts_with(rumi_core::protocol::STOPPED))
                .unwrap_or_else(|| panic!("没有终态回报：{reports:?}"));
            assert!(
                report.contains(&job_id) && report.contains('｜'),
                "终态回报没带卡号与失败摘要：{report}"
            );
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// `hist.json` 里房间那一段（还没写盘时当空表）。
    fn room_rows(data: &std::path::Path) -> Vec<serde_json::Value> {
        let Ok(raw) = std::fs::read(data.join("hist.json")) else {
            return Vec::new();
        };
        serde_json::from_slice::<serde_json::Value>(&raw)
            .ok()
            .and_then(|disk| disk["room"].as_array().cloned())
            .unwrap_or_default()
    }

    /// 某个客户端队列里收到的 Prog 正文（从新到旧）。
    fn prog_texts(inner: &super::super::Inner, name: &str) -> Vec<String> {
        let Some(outbox) = inner.clients.get(name) else {
            return Vec::new();
        };
        let q = outbox.inner.lock().unwrap();
        q.q.iter()
            .rev()
            .filter_map(|item| {
                serde_json::from_slice::<rumi_core::protocol::ServerMsg>(&item.frame[4..]).ok()
            })
            .filter_map(|msg| match msg {
                rumi_core::protocol::ServerMsg::Prog { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    async fn lane_hub() -> (Hub, PathBuf) {
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap();
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.editor = Some("workspace-owner".into());
            inner.clients.insert("cron-runner".into(), Outbox::new());
            let dir = data.join("log/bot");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("bots.json"), r#"[{"bot":"cron-runner"}]"#).unwrap();
        }
        (hub, data)
    }

    fn lane_def() -> CronDef {
        let mut def = CronDef {
            id: "c-lane".into(),
            name: "跟进".into(),
            runner: "cron-runner".into(),
            ..Default::default()
        };
        def.created_by.from = "workspace-owner".into();
        def.created_by.at = 1;
        def.created_by.kind = "chat".into();
        def.card.title = "跟进".into();
        def.card.goal = "把上次跟进未完成的事做一遍".into();
        def
    }

    /// cron 触发不得给主会话 hist.json 加行：触发只广播一条系统消息。
    #[tokio::test]
    async fn cron_fire_leaves_chat_history_untouched() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.push_room(Hist::Sys {
                text: "以前的一条系统消息".into(),
                ts: 1,
                tag: String::new(),
                task_id: String::new(),
            });
            let before = std::fs::read(data.join("hist.json")).unwrap();
            let mut def = lane_def();
            // 只验会话写入：不让调度真的拉起执行。
            inner.scheduling = true;
            let now = now_ms() as i64;
            assert!(inner.cron_fire(&mut def, now, Trigger::Manual, now, false));
            let after = std::fs::read(data.join("hist.json")).unwrap();
            assert_eq!(before, after, "cron 触发给主会话 hist.json 加了行");
            let run = def.last().expect("run recorded");
            assert_eq!(run.status, RunStatus::Started);
            let job = inner.jobs.get(&run.task_id).expect("cron job enqueued");
            assert!(job.background(), "定时任务必须落后台 lane");
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 任务线还有在跑的就跳过：不在本地队列里攒 cron 卡。
    #[tokio::test]
    async fn cron_skips_when_task_lane_busy() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.scheduling = true;
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            let task_id = inner
                .assign(
                    "cron-runner",
                    Scope::Room,
                    "workspace-owner",
                    None,
                    "用户自己的活".into(),
                    flags,
                )
                .unwrap();
            inner.jobs.get_mut(&task_id).unwrap().life = Life::Inflight;
            let mut def = lane_def();
            let now = now_ms() as i64;
            assert!(inner.cron_fire(&mut def, now, Trigger::Manual, now, false));
            let run = def.last().expect("run recorded");
            assert_eq!(run.status, RunStatus::Skipped);
            assert!(run.reason.contains("任务线"), "{}", run.reason);
            assert!(run.task_id.is_empty(), "跳过的运行不该建卡");
            assert!(
                inner.node_cron_count("cron-runner") == 0,
                "跳过的运行不该占 cron 槽"
            );
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// defer_when_busy=true：任务线忙时不记 skipped，返回 false 让调用方下个 tick 补跑。
    #[tokio::test]
    async fn cron_defers_when_task_lane_busy_if_flag_set() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.scheduling = true;
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            let task_id = inner
                .assign(
                    "cron-runner",
                    Scope::Room,
                    "workspace-owner",
                    None,
                    "用户自己的活".into(),
                    flags,
                )
                .unwrap();
            inner.jobs.get_mut(&task_id).unwrap().life = Life::Inflight;
            let mut def = lane_def();
            def.defer_when_busy = true;
            let now = now_ms() as i64;
            assert!(
                !inner.cron_fire(&mut def, now, Trigger::Manual, now, false),
                "延后重试要返回 false，调用方才会回滚 last_due 并补跑"
            );
            assert!(
                def.runs.is_empty(),
                "延后不算一次运行，不能留下 skipped 记录"
            );
            assert!(
                inner.node_cron_count("cron-runner") == 0,
                "延后期间不占 cron 槽"
            );
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// cron 自己派出的卡占 cron 槽，不该把自己判成任务线忙而停摆。
    #[tokio::test]
    async fn cron_own_card_does_not_count_as_task_lane() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.scheduling = true;
            let now = now_ms() as i64;
            let mut def = lane_def();
            assert!(inner.cron_fire(&mut def, now, Trigger::Manual, now, false));
            assert_eq!(def.last().expect("run recorded").status, RunStatus::Started);
            assert!(inner.cron_fire(&mut def, now + 1, Trigger::Manual, now + 1, false));
            let run = def.last().expect("run recorded");
            assert_eq!(
                run.status,
                RunStatus::Started,
                "cron 自己的卡不该挡住下一轮：{}",
                run.reason
            );
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 对话 lane 忙时，后台 lane 的条目照样能跑，不排队。
    #[tokio::test]
    async fn background_lane_does_not_queue_behind_chat() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            inner.scheduling = true;
            // 这条测的是「对话 lane 内部仍串行」，把对话槽位钉回 1。
            std::fs::write(data.join(crate::limits::CONFIG_FILE), r#"{"session":1}"#).unwrap();
            let mut chat_flags = AskFlags::task(None);
            chat_flags.chat = true;
            let chat_id = inner
                .assign(
                    "cron-runner",
                    Scope::Room,
                    "workspace-owner",
                    None,
                    "聊两句".into(),
                    chat_flags,
                )
                .unwrap();
            inner.jobs.get_mut(&chat_id).unwrap().life = Life::Inflight;
            let mut background_flags = AskFlags::task(None);
            background_flags.task = true;
            background_flags.managed = true;
            let background_id = inner
                .assign(
                    "cron-runner",
                    Scope::Room,
                    "workspace-owner",
                    None,
                    "整理跟进清单".into(),
                    background_flags,
                )
                .unwrap();
            let background = inner.jobs.get(&background_id).unwrap();
            assert!(background.background());
            assert_eq!(
                inner.waiting_reason(background),
                None,
                "后台 lane 不该等对话 lane"
            );
            // 交互 lane 自己内部仍然串行：排队的是聊天，不是后台。
            let mut next_chat = AskFlags::task(None);
            next_chat.chat = true;
            let next_chat_id = inner
                .assign(
                    "cron-runner",
                    Scope::Room,
                    "workspace-owner",
                    None,
                    "再说一句".into(),
                    next_chat,
                )
                .unwrap();
            let next_chat = inner.jobs.get(&next_chat_id).unwrap();
            let reason = inner.waiting_reason(next_chat).unwrap_or_default();
            assert!(reason.contains("等待对话任务"), "{reason}");
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// run 记录的 reason 只来自这个 job 自己的结果，不混同 session 里的聊天答复。
    #[tokio::test]
    async fn cron_run_reason_comes_from_its_own_result() {
        let (hub, data) = lane_hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let mut def = lane_def();
            inner.scheduling = true;
            let now = now_ms() as i64;
            assert!(inner.cron_fire(&mut def, now, Trigger::Manual, now, false));
            let task_id = def.last().unwrap().task_id.clone();
            // 同一条聊天线里别人的答复
            inner.push_room(Hist::Prog {
                job_id: "chat-job".into(),
                scope: Scope::Room,
                asker: "workspace-owner".into(),
                runner: "cron-runner".into(),
                to: None,
                phase: Phase::Done,
                text: "聊天答复：今天天气不错，随便聊聊".into(),
                ts: 2,
                gateway_diag: None,
                turn: None,
            });
            let mut record = crate::dispatch_log::task::load(&data, &task_id).unwrap();
            record.status = TaskStatus::Done;
            record.result = "跟进完成：3 条待办已归档".into();
            crate::dispatch_log::task::save(&data, &record).unwrap();
            let mut def = def;
            assert!(inner.cron_refresh(&mut def, now + 1));
            let run = def.last().unwrap();
            assert_eq!(run.status, RunStatus::Ok);
            assert_eq!(run.reason, "跟进完成：3 条待办已归档");
            assert!(!run.reason.contains("聊天答复"), "{}", run.reason);
            inner.scheduling = false;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
