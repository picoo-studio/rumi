//! hub 内的定时任务调度。
//!
//! 每 30 秒读一遍 `log/cron/*.json`：到点走现有执行队列，运行和结果只记在 Cron。
//! 错过多个周期只补最近一次；触发前先原子写 `last_due`，
//! 同一应运行时刻跨重启也只触发一次。上次运行未结束本次跳过并记录。
//! 单轮超过时间预算（`time_budget_minutes` 或节拍的 70%）时强制收尾并写明超时与已到进度，
//! 本轮不再卡着 busy，后续轮次照常触发。
//! started 轮次的 job 仍在内存但超失联租约无心跳/执行痕迹时按僵尸轮收口（Failed），
//! 后续轮次不再被永久 skip；活轮靠本地/远端执行的 30s 心跳续租，不受影响。
//! 新建或更新后按计划直接运行，不再先放行。执行者是 rumi 或本地执行器 时由本进程拉起，
//! 不要求其以在线设备连着；一时派不出去不记 skipped，等能跑时再补。
//! 失败不重试，失败或受阻连续到 `on_fail.pause_after` 轮自动暂停；用户手动终止不计入。
//!
//! 机器归属：`machine` 缺省（空）即本机，不需要用户填名字；显式填写时与本机机器名
//! 精确比对（忽略首尾空白和大小写），本机机器名取环境变量 `RUMI_MACHINE`、
//! macOS 电脑名（`scutil --get ComputerName`）、`hostname` 及其短名 `hostname -s`
//! （设备身份用的就是短名）。名字对不上时到点记一条 failed 运行并按 `on_fail`
//! 通知／自动暂停，不静默跳过。

use std::sync::Weak;

use crate::integrations::cron::expr as cron_expr;
use crate::integrations::cron::{
    self, edit, progress, CronDef, CronRun, OnMiss, OnOverlap, RunStatus, Trigger,
};
use crate::ledger::task::TaskStatus;
use rumi_core::protocol::CronAction;

use super::*;

pub(super) const TICK_MS: i64 = 30_000;

pub(super) fn machine_names() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(name) = std::env::var("RUMI_MACHINE") {
        out.push(name);
    }
    for (cmd, args) in [
        ("scutil", &["--get", "ComputerName"][..]),
        ("hostname", &[][..]),
        ("hostname", &["-s"][..]),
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
    let decision = if trigger == Trigger::Catchup && def.on_miss == OnMiss::Skip {
        Decision::Skip {
            due,
            trigger,
            reason: "错过运行时刻，按设置不补跑",
        }
    } else if busy(def) && (def.on_overlap == OnOverlap::Skip || def.watch.is_some()) {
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

/// 任务终态 → 运行状态；未结束返回 None。三态下 done 记 Ok；手动暂停／已删记
/// Stopped（不计失败）；回到 todo 的旧卡按失败收口，不挡下一轮；doing 仍在途。
pub(super) fn run_status(rec: &crate::ledger::task::TaskRecord) -> Option<RunStatus> {
    if rec.deleted {
        return Some(RunStatus::Stopped);
    }
    match rec.status {
        TaskStatus::Done => Some(RunStatus::Ok),
        TaskStatus::Todo if rec.pause_req => Some(RunStatus::Stopped),
        TaskStatus::Todo => Some(RunStatus::Failed),
        TaskStatus::Doing => None,
    }
}

impl Inner {
    pub(super) fn run_data_prune(&mut self, now: i64) {
        if self.last_prune_ms > 0 && now.saturating_sub(self.last_prune_ms) < 24 * 3600 * 1000 {
            return;
        }
        super::prune::mark_run(&self.data, now);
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
        let stalled = run.status.stalled();
        def.record(run);
        if stalled && def.on_fail.notify {
            // 定时属于后台 lane：系统消息只广播，不进房间历史。
            self.note_live(&format!(
                "定时任务「{}」本次运行未推进（连续 {} 轮），不自动重试",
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
            if self.cron_settling.contains(&run.run_id) {
                continue;
            }
            if !run.job_id.is_empty() {
                if let Some(job) = self.jobs.get(&run.job_id) {
                    // 单轮时间预算：Inflight 超过预算就强制收尾本轮，不等执行端自然结束；
                    // 收尾结论写明超时与已到进度。job 摘掉后 busy() 归零，后续轮次照常触发。
                    let budget_ms = def.round_budget_ms(run.due_at);
                    let base_ms = if job.started_ms > 0 {
                        job.started_ms as i64
                    } else {
                        run.fired_at
                    };
                    let elapsed_ms = now.saturating_sub(base_ms);
                    if job.life == Life::Inflight && budget_ms > 0 && elapsed_ms >= budget_ms {
                        let job = job.clone();
                        let host = job.host.clone();
                        self.send_job_cancel(&host, job.id.clone());
                        self.jobs.remove(&job.id);
                        self.local_job_cancels.remove(&job.id);
                        run.status = RunStatus::Failed;
                        run.reason = cron::timeout_reason(budget_ms, elapsed_ms, &job.status);
                        run.ended_at = now;
                        self.cron_record(def, run);
                        changed = true;
                        continue;
                    }
                    // 僵尸轮兜底：job 还挂在内存里，但 Inflight 超过失联租约仍无
                    // 心跳/进度/受理痕迹——执行已丢失。不收口会永远 busy，后续每轮
                    // 被 on_overlap: skip 挡掉。活轮靠 30s 心跳续租，不受影响。
                    let stale = job.life == Life::Inflight
                        && (now as u64).saturating_sub(self.latest_liveness_ts(job))
                            > super::jobs::RUNNER_HEARTBEAT_LEASE_MS;
                    if stale {
                        let job = job.clone();
                        self.jobs.remove(&job.id);
                        self.local_job_cancels.remove(&job.id);
                        run.status = RunStatus::Failed;
                        run.reason = format!(
                            "{}：started 超过 {}s 失联租约无心跳与执行痕迹，执行已丢失，按失败收口，不自动重跑本轮",
                            cron::CRON_ZOMBIE_REAPED,
                            super::jobs::RUNNER_HEARTBEAT_LEASE_MS / 1000,
                        );
                        run.ended_at = now;
                        self.cron_record(def, run);
                        changed = true;
                    }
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
                if def.retired() {
                    run.status = RunStatus::Stopped;
                    run.reason = cron::SELF_HEAL_RETIRED.into();
                } else {
                    run.status = RunStatus::Failed;
                    run.reason = "执行已中断，未收到结果；不会自动重跑本次运行".into();
                }
            } else {
                let Some(rec) = crate::ledger::task::load(&self.data, &run.task_id) else {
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
            if def.retired() {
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
                    && !(busy(&def) && (def.on_overlap == OnOverlap::Skip || def.watch.is_some()))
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
    /// 执行者是 rumi 或本地执行器 时由本进程拉起，不要求其以在线设备连着。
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
        let mut watched_tasks = String::new();
        let inspection = (|| {
            let Some(watch) = &def.watch else {
                return Ok::<_, String>(true);
            };
            progress::validate(watch)?;
            let history = cron::read_runs(&self.cron_log(), &def.id)
                .map_err(|error| format!("读取调度历史：{error}"))?;
            let task_ids = progress::watched_tasks(watch, &history);
            run.input_version = progress::input_version(&self.data, def, watch, &task_ids)?;
            let waiting_for_first_task = watch.follow_latest_task
                && task_ids.is_empty()
                && watch.notes.is_empty()
                && watch.recheck_minutes == 0;
            let watch_due = waiting_for_first_task
                || progress::should_review(
                    &history,
                    &run.input_version,
                    now,
                    watch.recheck_minutes,
                );
            let forced = matches!(trigger, Trigger::Manual | Trigger::Dry);
            if watch_due || forced {
                run.output_versions = progress::output_versions(&self.data, watch)?;
                watched_tasks = task_ids.into_iter().collect::<Vec<_>>().join("、");
            }
            Ok(watch_due || forced)
        })();
        match inspection {
            Ok(true) => {}
            Ok(false) => {
                // This was an observation, not an execution or a new baseline.
                run.status = RunStatus::NoChange;
                run.reason = "观察输入无变化且未到复查时间，本次不派发".into();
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
        }
        // cron 走独立执行槽（waiting_reason 的 job.cron 分支按 node_cron_limit 单独放行），
        // 与任务线互不占位：任务线上有卡在跑也照常到点派发，不记 Skipped。
        // 真正派不出去时（槽位满、执行器不可用）assign 返回 None，这里返回 false
        // 由调用方回滚 last_due 并记 deferred，下个 tick 补跑。
        let mut text = crate::prompts::cron::render_run(def, &run, dry);
        if let Some(watch) = &def.watch {
            text.push_str(&crate::prompts::cron::watch_triggered_notice(
                &watched_tasks,
                &watch.notes.join("、"),
            ));
        }
        progress::append_report(&mut text, &run);
        let mut flags = AskFlags::task(None);
        flags.cron = true;
        flags.submission_id = format!(
            "{}{}:{}",
            crate::ledger::task::CRON_SUBMISSION,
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
        use super::execution_report;
        use rumi_core::protocol::{QUEUE_SKIPPED, STOPPED};

        let Some(id) = crate::ledger::task::cron_of(&job.submission_id) else {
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
        let (status, reason) = if phase == Phase::Error && text == STOPPED {
            (RunStatus::Stopped, text.to_string())
        } else if phase == Phase::Error && text.starts_with(QUEUE_SKIPPED) {
            (RunStatus::Skipped, text.to_string())
        } else if phase == Phase::Error
            && text.starts_with(rumi_core::protocol::CRON_WORKTREE_PREP_FAILED)
            && def.runs.iter().any(|other| {
                other.run_id != run.run_id
                    && !other.job_id.is_empty()
                    && other.status == RunStatus::Started
            })
        {
            // 撞 worktree 管理锁且上一轮 job 仍在跑（started 未 end）：本轮跳过，
            // 不计 fail_streak、不触发自动暂停；原文保留供核对。上一轮已结束时
            // 不落入此分支，仍按 Failed 走 on_fail（死锁接管在 repo_policy 内完成）。
            (
                RunStatus::Skipped,
                format!("{text}；上一轮运行未结束，本轮跳过，不计入连续失败"),
            )
        } else if phase != Phase::Done {
            (RunStatus::Failed, text.to_string())
        } else if let Some(reason) = execution_report::guard_reason(text) {
            (RunStatus::Failed, reason)
        } else if text.trim().is_empty() {
            (RunStatus::Failed, format!("定时运行缺少明确结论：{text}"))
        } else {
            // 有可用模型网关：终稿自然话交给 Rig typed prompt 异步抽取。
            // 没有配置：保持旧的无模型兜底——无观察门槛记 Checked，带门槛记缺结构化结论。
            match crate::agent::llm::SessionCompletion::configured(&self.data) {
                Ok(Some(_)) => {
                    self.cron_settling.insert(run.run_id.clone());
                    self.spawn_cron_settlement(&def, &run, text);
                    return;
                }
                Ok(None) if run.input_version.is_empty() => (RunStatus::Checked, text.to_string()),
                Ok(None) => (
                    RunStatus::Failed,
                    "带观察门槛的定时运行缺少结构化结论".into(),
                ),
                Err(error) => (RunStatus::Failed, error),
            }
        };
        run.status = status;
        run.reason = reason.trim().to_string();
        run.ended_at = now_ms() as i64;
        self.cron_record(&mut def, run);
        self.cron_save(&def);
        self.publish_crons();
    }

    /// 把终稿自然话交给 Rig typed prompt 抽取 CronConclusion；结果经 LocalJobEvent 回主循环。
    fn spawn_cron_settlement(&self, def: &CronDef, run: &CronRun, text: &str) {
        let data = self.data.clone();
        let tx = self.local_job_tx.clone();
        let cron_id = def.id.clone();
        let run_id = run.run_id.clone();
        let run = run.clone();
        let text = text.to_string();
        tokio::spawn(async move {
            let extracted = async {
                let session = crate::agent::llm::SessionCompletion::load(&data)?;
                let conclusion =
                    crate::agent::llm::extract_cron_conclusion(&session, &run, text.clone()).await?;
                progress::settle_conclusion(&data, &run, &conclusion)
            }
            .await;
            // 无观察门槛的旧语义：抽取失败时不把一条本来能算 checked 的普通终稿判成失败。
            let result = match extracted {
                Ok(settlement) => Ok(settlement),
                Err(_) if run.input_version.is_empty() && !text.trim().is_empty() => {
                    Ok(progress::Settlement {
                        status: RunStatus::Checked,
                        reason: text.trim().to_string(),
                        task_id: None,
                    })
                }
                Err(error) => Err(error),
            };
            let _ = tx.send(LocalJobEvent::CronSettled {
                cron_id,
                run_id,
                result,
            });
        });
    }

    /// 异步抽取回执：重新读取定义与运行，套用 Settlement；task_id 仍以结构化回执为准。
    pub(super) fn finish_cron_settlement(
        &mut self,
        cron_id: &str,
        run_id: &str,
        result: Result<progress::Settlement, String>,
    ) {
        self.cron_settling.remove(run_id);
        let Some(mut def) = cron::load(&self.cron_log(), cron_id) else {
            crate::log_err(
                &self.data,
                &format!("定时运行结论无法回写：定义 {cron_id} 不可读"),
            );
            return;
        };
        let Some(mut run) = def
            .runs
            .iter()
            .find(|run| run.run_id == run_id && run.status == RunStatus::Started)
            .cloned()
        else {
            crate::log_err(
                &self.data,
                &format!("定时运行结论找不到待收口记录：{cron_id}/{run_id}"),
            );
            return;
        };
        let (status, reason) = match result {
            Ok(settlement) => {
                if let Some(task_id) = settlement.task_id {
                    run.task_id = task_id;
                }
                (settlement.status, settlement.reason)
            }
            Err(error) => (RunStatus::Failed, error),
        };
        run.status = status;
        run.reason = reason.trim().to_string();
        run.ended_at = now_ms() as i64;
        self.cron_record(&mut def, run);
        self.cron_save(&def);
        self.publish_crons();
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
        if def.retired() && action != CronAction::Delete {
            return Err(cron::SELF_HEAL_RETIRED.into());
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
                if busy(&def) && (def.on_overlap == OnOverlap::Skip || def.watch.is_some()) {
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

    /// 创建期干跑校验：只做静态可运行性核对（字段、步骤、机器、执行器登记与后端配置），
    /// 不派发、不写盘、不执行任何步骤，因此没有真实副作用。不通过就不落盘，
    /// 不留「建了但永远跑不动」的定时任务。执行器会话内的工具面无法静态证明，
    /// 这里核到「后端可拉起」为止（process 模板按派发同款 argv 校验）。
    fn cron_create_check(&self, def: &CronDef) -> Result<(), String> {
        edit::validate_def(def).map_err(|error| format!("创建校验失败：{error}"))?;
        edit::validate_steps(&def.card.steps)
            .map_err(|error| format!("创建校验失败：{error}"))?;
        let runner = if def.runner.trim().is_empty() {
            RUMI.to_string()
        } else {
            def.runner.trim().to_string()
        };
        self.ensure_task_executor(&runner)
            .map_err(|error| format!("创建校验失败：{error}"))?;
        if let Some(why) = self.assignee_rejection(&runner) {
            return Err(format!("创建校验失败：{why}"));
        }
        // 与 assign_checked 同款：本进程拉起的外部执行器，后端配置必须可解析。
        if self.runner_host(&runner).as_deref() == Some(HUB_CHAT_HOST)
            && self.uses_external_executor(&runner)
        {
            let backend = self.external_backend(&runner).map_err(|error| {
                format!("创建校验失败：执行器 {runner} 后端不可用：{error}")
            })?;
            if let super::external_executor::Backend::Process(_, process) = backend {
                let text = crate::prompts::cron::render_run(def, &CronRun::default(), false);
                process.argv(&text).map_err(|error| {
                    format!("创建校验失败：执行器 {runner} 无法接收定时正文：{error}")
                })?;
            }
        }
        Ok(())
    }

    /// 新建或覆盖（`ClientMsg::CronSave`）。发起人固定为 who；校验表达式与时区，算好下次运行。
    pub(super) fn cron_put(&mut self, who: &str, json: &str) -> Result<String, String> {
        let value = serde_json::from_str(json).map_err(|e| format!("定时任务格式不对：{e}"))?;
        let mut def = CronDef::from_input(value)?;
        let spec = cron_expr::parse(&def.schedule.expr)?;
        cron_expr::tz_offset(&def.tz)?;
        if def.name.trim().is_empty() {
            return Err("定时任务缺少名称".into());
        }
        // machine 缺省即本机（machine_ok 对空值放行）；跨机才需要显式填名字。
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
            if old.retired() {
                return Err(cron::SELF_HEAL_RETIRED.into());
            }
            def.runs = old.runs;
            def.last_due = old.last_due;
            def.fail_streak = old.fail_streak;
            def.created_by = old.created_by;
            true
        } else {
            false
        };
        // 创建先干跑校验再落盘：不可运行就创建失败，盘上不留定义。
        // 更新（覆盖已有 id）沿用原校验，不改动存量定义的行为。
        if !updating {
            self.cron_create_check(&def)?;
        }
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
            crate::ledger::format_ts(def.next_run as u64)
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

    /// 对话工具 `rumi_cron` 的本地写入口：与人工通道共用 `cron_put`/`cron_control`
    /// 的鉴权与落盘，归属仍由 `may_manage_cron` 判。
    pub(in crate::hub) fn cron_tool_local(
        &mut self,
        request: crate::agent::tools::cron::CronToolRequest,
    ) -> Result<serde_json::Value, String> {
        use crate::agent::tools::cron::CronToolRequest;
        use crate::integrations::cron::edit;
        let log = self.cron_log();
        match request {
            CronToolRequest::Put { def, from } => {
                let who = self.cron_actor(from.as_deref())?;
                let note = self.cron_put(&who, &def)?;
                Ok(serde_json::json!({"phase":"saved","status":"ok","note":note}))
            }
            CronToolRequest::Patch { id, patch, from } => {
                let who = self.cron_actor(from.as_deref())?;
                let (def, changed) = edit::update_def(&log, &id, patch)?;
                let text = serde_json::to_string(&def).map_err(|error| error.to_string())?;
                let note = self.cron_put(&who, &text)?;
                Ok(edit::with_update_receipt(
                    serde_json::json!({"phase":"updated","status":"ok","note":note}),
                    changed,
                ))
            }
            CronToolRequest::Control { id, action, from } => {
                let who = self.cron_actor(from.as_deref())?;
                let note = self.cron_control(&who, &id, action)?;
                Ok(serde_json::json!({"phase":"controlled","status":"ok","note":note}))
            }
        }
    }

    /// 工具发起人：显式 from 优先，否则工作区主人；都没有就拒，不冒充创建人。
    fn cron_actor(&self, from: Option<&str>) -> Result<String, String> {
        from.map(str::trim)
            .filter(|who| !who.is_empty())
            .map(str::to_string)
            .or_else(|| self.editor.clone().filter(|who| !who.is_empty()))
            .ok_or_else(|| "缺少发起人，且工作区没有主人".into())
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
        goal: match (def.card.goal.trim(), def.card.text.trim()) {
            ("", "") => def.card.title.trim().to_string(),
            (g, "") => g.to_string(),
            ("", t) => t.to_string(),
            (g, t) if t.contains(g) => t.to_string(),
            (g, t) => format!("{g}\n\n{t}"),
        },
        steps: def
            .card
            .steps
            .iter()
            .map(|s| format!("{}. {}", s.n, s.title))
            .collect(),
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
