//! hub 内的定时任务调度。
//!
//! 每 30 秒读一遍 `log/cron/*.json`：到点走现有执行队列，运行和结果只记在 Cron。
//! 错过多个周期只补最近一次；触发前先原子写 `last_due`，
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

mod progress;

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
    def.runs.iter().any(|run| {
        !run.job_id.is_empty() && run.status == RunStatus::Started
    }) || def.last().is_some_and(|run| run.status == RunStatus::Started)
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
        } else if busy(def)
            && (def.on_overlap == OnOverlap::Skip || def.watch.is_some() || def.self_heal.is_some())
        {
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
        TaskStatus::NotExecuted => Some(RunStatus::Skipped),
        _ => None,
    }
}

fn render_run(def: &CronDef, run: &CronRun, dry: bool) -> String {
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
    out.push_str("本轮运行只记入 Cron；不要为本轮或例行跟进创建任务卡。有验收项就逐项核对；没有业务变化不更新例行账本。\n");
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
    out.push_str(progress::REPORT);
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

    /// 兼容旧任务卡；无卡运行重启后若执行已丢失，不重放未知副作用。
    fn cron_refresh(&mut self, def: &mut CronDef, now: i64) -> bool {
        let pending: Vec<CronRun> = def
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Started)
            .cloned()
            .collect();
        let mut changed = false;
        let mut ledger = None;
        for mut run in pending {
            if !run.job_id.is_empty() {
                if self.jobs.contains_key(&run.job_id) {
                    continue;
                }
                let entries = ledger.get_or_insert_with(|| cron::load_runs(&self.cron_log(), &def.id));
                if let Some(receipt) = entries.iter().find(|entry| {
                    entry.run_id == run.run_id
                        && entry.job_id == run.job_id
                        && entry.status != RunStatus::Started
                }) {
                    def.record(receipt.clone());
                    changed = true;
                    continue;
                }
                run.status = RunStatus::Failed;
                run.reason = "执行已中断，未收到结果；不会自动重跑本次运行".into();
            } else {
                let Some(rec) = crate::dispatch_log::task::load(&self.data, &run.task_id) else {
                    continue;
                };
                let Some(status) = run_status(&rec) else {
                    continue;
                };
                run.status = status;
                run.reason = rec.result.trim().to_string();
            }
            run.ended_at = now;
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
            // 迁移存量待放行记录：关闭旧摘要，交回常规调度处理。
            if let Some(wait) = def
                .last()
                .filter(|run| run.status == RunStatus::AwaitConfirm)
                .cloned()
            {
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
            let (mut decision, next) = decide(&def, now);
            if let Decision::Skip { due, trigger, .. } = &decision {
                if self.cron_deferred.get(&def.id) == Some(due)
                    && !(busy(&def)
                        && (def.on_overlap == OnOverlap::Skip
                            || def.watch.is_some()
                            || def.self_heal.is_some()))
                {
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

    /// 排入 Cron 专用执行槽，不创建任务卡。
    /// 执行者是 rumi 或已配置 bot 时由本进程拉起，不要求其以在线设备连着。
    /// 一时派不出去返回 false：调用方不记 skipped、不占这次应运行时刻，稍后补跑。
    fn cron_fire(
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
        let inspection = (|| {
            let gated = def.watch.is_some() || def.self_heal.is_some();
            let history = if gated {
                cron::read_runs(&self.cron_log(), &def.id)
                    .map_err(|error| format!("读取调度历史：{error}"))?
            } else {
                Vec::new()
            };
            let watch_due = if let Some(watch) = &def.watch {
                run.input_version = progress::input_version(&self.data, def, watch)?;
                progress::should_review(&history, &run.input_version, now, watch.recheck_minutes)
            } else {
                false
            };
            let signatures = match &def.self_heal {
                Some(gate) => self.self_heal_digest(def, gate, &history, now)?,
                None => None,
            };
            let forced = matches!(trigger, Trigger::Manual | Trigger::Dry);
            let runnable = !gated || forced || watch_due || signatures.is_some();
            if runnable {
                if let Some(watch) = &def.watch {
                    if watch_due || forced {
                        run.output_versions = progress::output_versions(&self.data, watch)?;
                    } else {
                        run.input_version.clear();
                    }
                }
            }
            Ok::<_, String>((runnable, watch_due, signatures))
        })();
        let (watch_due, signatures) = match inspection {
            Ok((true, watch_due, signatures)) => (watch_due, signatures),
            Ok((false, _, _)) => {
                // This was an observation, not an execution or a new baseline.
                run.status = RunStatus::NoChange;
                run.reason = if def.watch.is_none() {
                    "没有新的或达到升级条件的失败签名，本次不派发"
                } else {
                    "观察输入无变化且未到复查时间，本次不派发"
                }
                .into();
                run.input_version.clear();
                run.ended_at = now;
                self.cron_record(def, run);
                return true;
            }
            Err(error) => {
                run.status = RunStatus::Failed;
                run.reason = format!("派发前核对失败：{error}");
                run.ended_at = now;
                self.cron_record(def, run);
                return true;
            }
        };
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
        let mut text = render_run(def, &run, dry);
        if let Some((sigs, digest)) = signatures {
            run.sigs = sigs;
            text.push_str(&digest);
        } else if def.self_heal.is_some() {
            text.push_str("\nHub 未发现需处理的失败签名，跳过签名环；不要重新扫描旧签名。\n");
        }
        if let Some(watch) = &def.watch {
            if !watch_due && !matches!(trigger, Trigger::Manual | Trigger::Dry) {
                text.push_str("\n观察输入未变，跳过普通跟进环。\n");
            } else {
                text.push_str(&format!(
                    "\n普通跟进环已触发。观察任务：{}；观察笔记：{}；允许计为交付的输出笔记：{}。\n",
                    watch.task_ids.join("、"),
                    watch.notes.join("、"),
                    watch.output_notes.join("、")
                ));
            }
        }
        let mut flags = AskFlags::task(None);
        flags.cron = true;
        flags.submission_id = format!(
            "{}{}:{}",
            crate::dispatch_log::task::CRON_SUBMISSION,
            def.id,
            run.run_id
        );
        flags.edit = self.edit_granted(&owner, &runner);
        let Some(job_id) = self.assign(&runner, Scope::Room, &owner, None, text, flags) else {
            return false;
        };
        run.job_id = job_id.clone();
        let mut next = def.clone();
        next.record(run.clone());
        if let Err(error) = cron::save(&self.cron_log(), &next) {
            crate::log_err(&self.data, &format!("定时任务 {} 无法保存运行：{error}", def.id));
            self.jobs.remove(&job_id);
            let _ = self.save_queue();
            return false;
        }
        self.cron_record(def, run);
        true
    }

    pub(super) fn settle_cron_job(&mut self, job: &Job, phase: Phase, text: &str) {
        use crate::agent::job_loop;
        use rumi_core::protocol::{QUEUE_SKIPPED, STOPPED};

        let Some(id) = crate::dispatch_log::task::cron_of(&job.submission_id) else {
            crate::log_err(&self.data, &format!("定时运行 {} 缺少 Cron 来源", job.id));
            return;
        };
        let Some(mut def) = cron::load(&self.cron_log(), id) else {
            crate::log_err(
                &self.data,
                &format!("定时运行 {} 无法回写：定义 {id} 不可读", job.id),
            );
            return;
        };
        let Some(mut run) = def
            .runs
            .iter()
            .find(|run| run.job_id == job.id && run.status == RunStatus::Started)
            .cloned()
        else {
            crate::log_err(&self.data, &format!("定时运行 {} 找不到待收口记录", job.id));
            return;
        };
        let structured = text.trim_start().starts_with(['{', '`']);
        let (status, reason) = if phase == Phase::Error && text == STOPPED {
            (RunStatus::Stopped, text.to_string())
        } else if phase == Phase::Error && text.starts_with(QUEUE_SKIPPED) {
            (RunStatus::Skipped, text.to_string())
        } else if phase != Phase::Done {
            (RunStatus::Failed, text.to_string())
        } else if let Some(reason) = job_loop::guard_reason(text) {
            (RunStatus::Failed, reason)
        } else if structured {
            progress::settle(&self.data, &run, text)
                .unwrap_or_else(|error| (RunStatus::Failed, error))
        } else if let Some(claim) = crate::dispatch_log::task::unsupported_completion(
            &self.data, &job.id, text,
        ) {
            (
                RunStatus::Failed,
                format!("完成声明未验证：{claim}缺少本轮对应的成功工具回执"),
            )
        } else if !run.input_version.is_empty() || !run.sigs.is_empty() {
            (
                RunStatus::Failed,
                "带观察门槛的定时运行缺少结构化结论".into(),
            )
        } else if job_loop::has_explicit_conclusion(text) {
            (RunStatus::Checked, text.to_string())
        } else {
            (RunStatus::Failed, format!("定时运行缺少明确结论：{text}"))
        };
        run.status = status;
        run.reason = reason.trim().to_string();
        run.ended_at = now_ms() as i64;
        self.cron_record(&mut def, run);
        self.cron_save(&def);
        self.publish_crons();
    }

    /// 自愈复盘：代码汇总窗口内的失败签名，去掉已复盘、已建卡、已修复的，只剩新签名才派发。
    fn self_heal_digest(
        &self,
        def: &CronDef,
        gate: &cron::SelfHeal,
        runs: &[CronRun],
        now: i64,
    ) -> Result<Option<(Vec<String>, String)>, String> {
        use crate::dispatch_log::{health, task};
        let window_ms = i64::from(gate.window_hours.max(1)) * 3_600_000;
        let counted = |run: &&CronRun| {
            run.trigger != Trigger::Dry
                && (run.status.observed() || run.status == RunStatus::Started)
        };
        // 离线错过的时段也要覆盖：从上次成功运行算起，最多回看 SELF_HEAL_MAX_WINDOWS 个窗口。
        let last_ok = runs
            .iter()
            .filter(|run| {
                run.status.observed() && !run.sigs.is_empty() && run.trigger != Trigger::Dry
            })
            .map(|run| run.fired_at)
            .max();
        let mut since = now - window_ms;
        if let Some(at) = last_ok {
            since = since.min(at).max(now - window_ms * SELF_HEAL_MAX_WINDOWS);
        }
        let mut reviewed = std::collections::BTreeMap::new();
        for run in runs.iter().filter(counted) {
            for key in &run.sigs {
                reviewed
                    .entry(key.as_str())
                    .and_modify(|at: &mut i64| *at = (*at).max(run.ended_at))
                    .or_insert(run.ended_at);
            }
        }
        let data = self.data.clone();
        let own = def.id.clone();
        // 复盘自己的运行和它派出的修复不计，避免自激。
        let own_jobs: HashSet<_> = runs.iter().map(|run| run.job_id.as_str()).collect();
        let skip = |job: &str| {
            if own_jobs.contains(job) {
                return true;
            }
            let id = task::owner(&data, job).unwrap_or_else(|| job.to_string());
            task::load(&data, &id).is_some_and(|record| {
                task::cron_of(&record.source.submission_id) == Some(own.as_str())
            })
        };
        let stats = health::scan(&self.data, since.max(0) as u64, skip)?;
        if stats.is_empty() {
            return Ok(None);
        }
        let fixes = std::env::current_dir()
            .map(|repo| health::fixes_in_git(&repo))
            .unwrap_or_default();
        let mut fresh = Vec::new();
        let mut keys = Vec::new();
        let mut triggers = Vec::new();
        for stat in stats {
            if !stat.qualifies(gate.min_count, gate.min_threads) {
                continue;
            }
            let sig = &stat.sig;
            let (key, reason) = if let Some((sha, at)) = fixes.get(sig) {
                if !stat.event_times.iter().any(|time| time > at) {
                    continue;
                }
                (format!("{sig}@{sha}"), format!("修复提交 {sha} 后再次出现"))
            } else if let Some(&at) = reviewed.get(sig.as_str()) {
                let count = stat
                    .event_times
                    .iter()
                    .filter(|&&time| time > at.max(0) as u64)
                    .count();
                if at == 0 || gate.repeat_count == 0 || count < gate.repeat_count as usize {
                    continue;
                }
                (format!("{sig}@repeat"), format!("已复盘后新增 {count} 次"))
            } else {
                (sig.clone(), "首次达到复盘门槛".into())
            };
            if reviewed.contains_key(key.as_str()) {
                continue;
            }
            triggers.push(format!("- {sig}：{reason}\n"));
            keys.push(key);
            fresh.push(stat);
            if fresh.len() == SELF_HEAL_MAX_SIGS {
                break;
            }
        }
        if fresh.is_empty() {
            return Ok(None);
        }
        let hours = ((now - since).max(0) / 3_600_000).max(1) as u64;
        let mut digest = health::digest(&fresh, hours);
        digest.push_str("\n触发原因：\n");
        digest.extend(triggers);
        Ok(Some((keys, digest)))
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
        let mut no_dispatch = None;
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
                if def
                    .runs
                    .iter()
                    .any(|run| !run.job_id.is_empty() && run.status == RunStatus::Started)
                {
                    return Err("定时任务正在运行，等本轮收口后再删除".into());
                }
                std::fs::remove_file(cron::dir(&log).join(format!("{}.json", def.id)))
                    .map_err(|error| format!("删除失败：{error}"))?;
                self.publish_crons();
                return Ok(format!("定时任务 {id} 已删除"));
            }
            CronAction::Run | CronAction::Dry => {
                if !machine_ok(&self.machine, &def.machine) {
                    return Err(format!("这条只在「{}」执行，本机不跑", def.machine));
                }
                if busy(&def)
                    && (def.on_overlap == OnOverlap::Skip
                        || def.watch.is_some()
                        || def.self_heal.is_some())
                {
                    return Err("上次运行未结束，先处理上一次".into());
                }
                let trigger = if action == CronAction::Dry {
                    Trigger::Dry
                } else {
                    Trigger::Manual
                };
                if !self.cron_fire(&mut def, now, trigger, now, action == CronAction::Dry) {
                    return Err("现在没法拉起执行，请稍后重试".into());
                }
                no_dispatch = def
                    .last()
                    .filter(|run| run.job_id.is_empty() && run.status != RunStatus::Started)
                    .map(|run| run.reason.clone());
            }
        }
        self.cron_save(&def);
        self.publish_crons();
        if matches!(action, CronAction::Run | CronAction::Dry) {
            self.schedule();
        }
        Ok(match no_dispatch {
            Some(reason) => format!("定时任务 {id} 未派发：{reason}"),
            None => format!("定时任务 {id} 已{}", verb(action)),
        })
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
        if let Some(watch) = &def.watch {
            progress::validate(watch)?;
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
