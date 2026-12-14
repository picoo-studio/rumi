//! Hub 消息路由、离线队列、runner 心跳与分片回放。
//! 共享工作区请求由 `workspace` 处理。

use super::*;
mod workspace;

const TURN_CHUNK_ACTION: &str = "turn_chunk";
const RUNNER_HEARTBEAT_ACTION: &str = "job_heartbeat";
const OFFLINE_QUEUE_REROUTE_MS_DEFAULT: u64 = 60_000;
const OFFLINE_QUEUE_REROUTE_ENV: &str = "RUMI_OFFLINE_QUEUE_REROUTE_MS";

#[derive(Deserialize)]
struct TurnChunkMeta {
    seq: u64,
    source: String,
    done: bool,
}

impl Inner {
    pub(super) fn offline_queue_reroute_ms(&self) -> u64 {
        std::env::var(OFFLINE_QUEUE_REROUTE_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(OFFLINE_QUEUE_REROUTE_MS_DEFAULT)
    }

    fn format_wait_window(ms: u64) -> String {
        if ms >= 3_600_000 {
            format!("{} 小时", (ms + 3_599_999) / 3_600_000)
        } else {
            format!("{} 分钟", (ms + 59_999) / 60_000)
        }
    }

    fn is_repository_card(text: &str) -> bool {
        crate::repo_policy::is_repository_card(text)
    }

    fn identity_pin_reason(&self, job: &Job) -> Option<&'static str> {
        for text in [&job.goal, &job.text] {
            let body = rumi_core::protocol::unquoted(text);
            if body
                .split(|c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c))
                .any(|token| {
                    token
                        .strip_prefix('@')
                        .is_some_and(|target| valid_name(target))
                })
            {
                return Some("显式 @ 指定 bot，不改派");
            }
            if self.identity_server_hint(text).is_some()
                || super::link_mcp::detect(&self.data, text).is_some_and(|binding| {
                    !super::link_mcp::devices_for_binding(&self.data, &binding).is_empty()
                })
            {
                return Some("需要原设备的身份/登录态，不改派");
            }
        }
        None
    }

    pub(super) fn offline_queue_pin_reason(&self, job: &Job) -> Option<&'static str> {
        if job.submission_id.starts_with("manual-continue:") {
            return Some("手动继续绑定原会话，不改派");
        }
        self.identity_pin_reason(job).or_else(|| {
            (!Self::is_repository_card(&job.goal)).then_some("未声明为仅需仓库的卡，不改派")
        })
    }

    fn preflight_issue_for_dispatch(&self, runner: &str, text: &str) -> Option<String> {
        self.identity_runner_rejection(runner, text)
    }

    fn block_queued_job_with_confirmation(&mut self, job_id: &str, reason: &str) {
        let Some(job) = self.jobs.get(job_id).cloned() else {
            return;
        };
        if let Some(task_id) = crate::ledger::task::owner(&self.data, job_id) {
            if let Some(mut record) = crate::ledger::task::load(&self.data, &task_id) {
                crate::ledger::task::archive_confirmation(&mut record);
                record.confirmation = Some(rumi_core::protocol::TaskConfirmation {
                    withdrawn: false,
                    step: 0,
                    question: rumi_core::protocol::TaskQuestion {
                        id: job_id.to_string(),
                        version: format!("{task_id}:{}", now_ms()),
                        title: "派发前预检未通过".into(),
                        allow_input: true,
                        ..Default::default()
                    },
                    answer: None,
                });
                crate::ledger::task::bind_confirmation(&mut record);
                record.status = crate::ledger::task::TaskStatus::Blocked;
                record.result = reason.to_string();
                record.updated_ms = now_ms();
                if let Err(error) = crate::ledger::task::save(&self.data, &record) {
                    crate::log_err(&self.data, &format!("任务待确认保存失败：{error}"));
                    return;
                }
            }
        }
        self.jobs.remove(job_id);
        if let Err(message) = self.save_queue() {
            self.review_error(&job.asker, &message);
        }
        self.mark_blocked(&job, reason);
        self.publish_tasks();
    }

    pub(super) fn reroute_queued_jobs(&mut self, now: u64, reroute_ms: u64) {
        let clocks: Vec<_> = self
            .jobs
            .values()
            .map(|job| {
                let offline = job.life == Life::Queued
                    && !job.cron_only()
                    && !interactive(&self.data, job)
                    && !job.held
                    && job.rumi
                    && rumi_core::protocol::is_device_agent_target(&shown_runner(job))
                    && self.runner_host(&shown_runner(job)).is_none()
                    && self.offline_queue_pin_reason(job).is_none();
                (
                    job.id.clone(),
                    offline.then_some(job.offline_since_ms.unwrap_or(now)),
                )
            })
            .filter(|(id, since)| self.jobs[id].offline_since_ms != *since)
            .collect();
        if !clocks.is_empty() {
            let originals: Vec<_> = clocks.iter().map(|(id, _)| self.jobs[id].clone()).collect();
            for (id, since) in clocks {
                self.jobs.get_mut(&id).unwrap().offline_since_ms = since;
            }
            if let Err(message) = self.save_queue() {
                for job in originals {
                    self.jobs.insert(job.id.clone(), job);
                }
                crate::log_err(&self.data, &message);
                return;
            }
        }
        let due: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.offline_since_ms
                    .is_some_and(|since| now.saturating_sub(since) >= reroute_ms)
            })
            .map(|job| job.id.clone())
            .collect();
        for id in due {
            let Some(job) = self.jobs.get(&id).cloned() else {
                continue;
            };
            self.reroute_offline_repository_job(&job, reroute_ms);
        }
    }

    pub(super) fn expire_verification_repairs(&mut self, now: u64, timeout_ms: u64) {
        use crate::ledger::task::{self, TaskStatus};

        let waiting = task::matching(&self.data, |record| {
            !record.deleted
                && record.verification_repair_attempted
                && !record.awaiting_receipt_review()
                && !record.pause_req
                && matches!(record.status, TaskStatus::Paused | TaskStatus::Queued)
        });
        let mut changed = false;
        for mut record in waiting {
            let waiting_since =
                task::verification_return_ms(&self.data, &record).max(record.updated_ms);
            if now.saturating_sub(waiting_since) < timeout_ms {
                continue;
            }
            let jobs = self
                .jobs
                .values()
                .filter(|job| card_owner(&self.data, job).as_deref() == Some(record.id.as_str()));
            if jobs.clone().any(|job| job.life == Life::Inflight) {
                continue;
            }
            let queued: Vec<_> = jobs.cloned().collect();
            for job in &queued {
                self.jobs.remove(&job.id);
            }
            if !queued.is_empty() {
                if let Err(error) = self.save_queue() {
                    for job in queued {
                        self.jobs.insert(job.id.clone(), job);
                    }
                    crate::log_err(&self.data, &error);
                    continue;
                }
            }
            let note = "验收退回后等待执行器补验超时，已停止排队，可重新指派或由 Hub 补验";
            record.status = TaskStatus::Blocked;
            record.needs_orchestrator = true;
            record.result = crate::ledger::task_fold::with_note(&record.result, note);
            record.updated_ms = now;
            if let Err(error) = task::save(&self.data, &record) {
                if !queued.is_empty() {
                    for job in queued {
                        self.jobs.insert(job.id.clone(), job);
                    }
                    if let Err(error) = self.save_queue() {
                        crate::log_err(&self.data, &error);
                    }
                }
                crate::log_err(&self.data, &format!("补验超时保存失败：{error}"));
                continue;
            }
            for job in queued {
                self.archive_card(&job, "blocked", note, false, None);
            }
            task::append_log(&self.data, &record.id, "verify_timeout", None, "", note);
            changed = true;
        }
        if changed {
            self.publish_tasks();
        }
    }

    fn reroute_offline_repository_job(&mut self, job: &Job, timeout_ms: u64) {
        let Some((_, original_device, agent)) =
            rumi_core::protocol::device_agent_parts(&job.runner)
        else {
            return;
        };
        let mut candidates: Vec<_> = self
            .device_backends()
            .into_iter()
            .filter_map(|row| {
                let (_, device, name) = rumi_core::protocol::device_agent_parts(&row.name)?;
                if device == original_device
                    || !(name == agent
                        || rumi_core::protocol::is_rumi(&name)
                            && rumi_core::protocol::is_rumi(&agent))
                {
                    return None;
                }
                let host = self.runner_host(&row.name)?;
                if self.draining_runners.contains(&host)
                    || self
                        .preflight_issue_for_dispatch(&row.name, &job.goal)
                        .is_some()
                    || self
                        .preflight_issue_for_dispatch(&row.name, &job.text)
                        .is_some()
                {
                    return None;
                }
                Some((row.name, host))
            })
            .collect();
        let Some(host) = self.idle_runner_host(
            candidates.iter().map(|(_, host)| host.clone()).collect(),
            job.rumi,
        ) else {
            return;
        };
        candidates.sort();
        let Some((runner, _)) = candidates
            .into_iter()
            .find(|(_, candidate)| *candidate == host)
        else {
            return;
        };
        let reason = format!(
            "原设备 {original_device} 离线超过 {}，仓库卡自动改派到 {runner}（预检通过）",
            Self::format_wait_window(timeout_ms)
        );
        let current = self.jobs.get_mut(&job.id).unwrap();
        current.runner = runner;
        current.host.clear();
        current.execution_device.clear();
        current.offline_since_ms = None;
        if let Err(message) = self.save_queue() {
            self.jobs.insert(job.id.clone(), job.clone());
            self.review_error(&job.asker, &message);
            return;
        }
        self.remember_job(&job.id, "queued", &reason);
        self.record_guard(job, &reason);
        self.note_fallback_reason(&job.id, &reason);
    }

    pub(super) fn on_task_event(
        &mut self,
        name: &str,
        job_id: &str,
        action: &str,
        target: &str,
        result: &str,
    ) -> String {
        if action == crate::task_ops::CONTINUE_ACTION {
            let who = if target.is_empty() { name } else { target };
            let reply = self.continue_task(who, job_id, result);
            self.send_to(
                name,
                &match reply {
                    Ok(text) => ServerMsg::Sys {
                        text,
                        ts: now_ms(),
                        tag: String::new(),
                        task_id: String::new(),
                    },
                    Err(message) => ServerMsg::Err { message },
                },
            );
            return name.to_string();
        }
        let Some(job) = self.jobs.get(job_id) else {
            return name.to_string();
        };
        if job_host(job) != name || !matches!(job.life, Life::Inflight | Life::Queued) {
            return name.to_string();
        }
        if action == crate::agent::followup::INJECTED_ACTION {
            self.followup_injected(job_id, target);
            return name.to_string();
        }
        if action == RUNNER_HEARTBEAT_ACTION {
            if let Some(job) = self.jobs.get_mut(job_id) {
                job.heartbeat_ms = now_ms();
            }
            return name.to_string();
        }
        if action == TURN_CHUNK_ACTION {
            let job = job.clone();
            if let Err(error) = self.on_turn_chunk(&job, target, result) {
                crate::log_err(&self.data, &error);
            }
            return name.to_string();
        }
        if action == crate::task_ops::AIDE_SESSION_ACTION {
            use crate::ledger::task;
            let manual_aide = job
                .submission_id
                .starts_with(crate::task_ops::CONTINUE_SUBMISSION_PREFIX)
                && matches!(
                    crate::task_ops::ContinueRequest::decode(&job.text),
                    Ok(Some(request)) if request.kind == "aide"
                );
            let outcome = task::owner(&self.data, job_id)
                .and_then(|id| task::load(&self.data, &id))
                .filter(|record| {
                    job.life == Life::Inflight
                        && !job.chat
                        && !job.foreground
                        && !record.deleted
                        && record.status != task::TaskStatus::Cancelled
                        && (manual_aide || task::runs_on_aide(record))
                })
                .ok_or_else(|| "此执行批次不是 AIDE 任务，不能登记会话".to_string())
                .and_then(|record| {
                    task::bind_aide_execution(&self.data, &record.id, target)
                        .map_err(|error| format!("AIDE 会话登记失败：{error}"))
                });
            let error = match outcome {
                Ok(()) => {
                    self.publish_tasks();
                    None
                }
                Err(message) => {
                    crate::log_err(&self.data, &message);
                    Some(message)
                }
            };
            let ack = ServerMsg::AideSessionReceipt {
                job_id: job_id.into(),
                session_id: target.into(),
                error,
            };
            if name == HUB_CHAT_HOST {
                crate::client::execution::receive_aide_session_ack(&ack);
            } else {
                self.send_to(name, &ack);
            }
            return name.to_string();
        }
        if action == "llm_session" {
            if job.cron_only() {
                return name.to_string();
            }
            if job.runner == "copilot" && job.life == Life::Inflight {
                if let Some(job) = self.jobs.get_mut(job_id) {
                    job.copilot_session = target.to_string();
                }
            }
            if let Some(id) = crate::ledger::task::owner(&self.data, job_id) {
                if let Err(error) = crate::ledger::task::add_external_link(
                    &self.data,
                    &id,
                    rumi_core::protocol::TaskExternalLink {
                        kind: "llm".into(),
                        r#ref: target.into(),
                        open: format!("llm --resume {target}"),
                        label: "LLM 会话".into(),
                    },
                ) {
                    crate::log_err(&self.data, &error.to_string());
                }
            }
            self.publish_tasks();
            return name.to_string();
        }
        let cron_only = job.cron_only();
        if let Err(error) = crate::ledger::task::record_tool_event(
            &self.data,
            job_id,
            action,
            target,
            result,
            &job.runner,
        ) {
            crate::log_err(&self.data, &error);
        }
        if !cron_only {
            self.publish_tasks();
        }
        name.to_string()
    }

    /// 卡上没有运行体时，追问该用哪个控制动作把它拉起来。
    ///
    /// 暂停的走 `resume`，待开始／排队中的走 `start`；`blocked`（在等回答）与已结束的卡不走这条——
    /// 重启会盖掉待确认问题或重跑已验收的活，它们仍走原来的「续跑一轮」。
    fn restart_action(status: &str) -> Option<rumi_core::protocol::TaskAction> {
        use rumi_core::protocol::TaskAction;
        match status {
            "paused" => Some(TaskAction::Resume),
            "planned" | "queued" => Some(TaskAction::Start),
            _ => None,
        }
    }

    /// 追问一个任务：只挂在这个任务自己的任务线上。
    /// 任务在跑：插进正在执行的这一轮；在排队：起跑时带上；已结束：在任务线上续跑一轮。
    pub(super) fn continue_task(
        &mut self,
        who: &str,
        id: &str,
        text: &str,
    ) -> Result<String, String> {
        let task_id = crate::task_ops::resolve_task_id(&self.data, id).ok_or("任务不存在")?;
        let id = task_id.as_str();
        let record = crate::ledger::task::load(&self.data, id).ok_or("任务不存在")?;
        let who = if crate::ledger::control::same_requester_identity(&record.source.from, who)
        {
            who.to_string()
        } else if self.acts_for_owner(who, &record.source.from) {
            // 代主人续跑：以原提出人的身份入队，不改掉任务的提出人。
            record.source.from.clone()
        } else {
            return Err(format!(
                "只能由原任务提出人继续；任务由工作区主人提出时，主人本人或代主人执行的 rumi 也可以（当前「{who}」，提出人「{}」）",
                record.source.from
            ));
        };
        match crate::task_ops::card_command(text)? {
            Some(crate::task_ops::CardCommand::Reassign { runner, note }) => {
                self.reassign_task(&who, id, runner, note)?;
                return Ok(format!("任务 {id} 已改派给 {runner}；未启动原执行的续跑轮"));
            }
            Some(crate::task_ops::CardCommand::Verify) => {
                return self.start_receipt_recheck(&who, &record);
            }
            None => {}
        }
        if record.awaiting_receipt_review() {
            return Err(record.receipt_review_notice());
        }
        if record.status == crate::ledger::task::TaskStatus::NotExecuted {
            return Err("原操作未执行，任务已结束；前置条件变化后请新建任务".into());
        }
        let who = who.as_str();
        if text
            .trim_start()
            .strip_prefix('@')
            .and_then(|line| line.split_once(' '))
            .and_then(|(_, rest)| rest.strip_prefix("请接手任务 "))
            .is_some_and(|tail| {
                tail == id
                    || tail
                        .strip_prefix(id)
                        .is_some_and(|rest| rest.starts_with('：'))
            })
        {
            return Err("文本交接已退役；请用 reassign 指定新执行者".into());
        }
        let live_job = self.task_job(id)?;
        let running = live_job.as_ref().is_some_and(|job_id| {
            self.jobs
                .get(job_id)
                .is_some_and(|job| job.life == Life::Inflight)
        });
        // 暂停的卡还挂着一个 held 的 job：也算没有运行体，追问要把它拉起来而不是投进去。
        let held = live_job
            .as_ref()
            .is_some_and(|job_id| self.jobs.get(job_id).is_some_and(|job| job.held));
        // 卡上没有运行体（待开始／暂停）：追问不是投递，是「带上输入重启」。
        let restart = (live_job.is_none() || held)
            .then(|| Self::restart_action(record.status.as_str()))
            .flatten();
        // 没在跑但卡上已有排队的一轮：不重启（会多拉出一轮），只把要求并进卡。
        let merge_into_card = restart.is_some() || (live_job.is_some() && !running);
        // 补充线索/证据要能到模型：执行端只在 job 存活期间接追问，卡片一结一轮就暂停，
        // 下一轮的模型只看得到卡。所以先落进需求更新，后续每个 job 的任务线程都带得上。
        if !text.trim().is_empty() && !is_continue_hint(text) {
            let update = crate::ledger::task::RequirementUpdate {
                source: who.to_string(),
                text: text.trim().to_string(),
                acceptance: String::new(),
            };
            if merge_into_card {
                // 卡正文里要看得见这条要求：走 merge，`新增要求（来源 …）` 落在 goal 末尾，
                // 起跑／重启后的这一轮模型读得到；`record` 只进旁挂列表，正文一个字不变。
                crate::ledger::task::merge_requirement(&self.data, id, update)?;
            } else {
                let _ = crate::ledger::task::record_requirement(&self.data, id, update);
            }
        }
        if let Some(job_id) = live_job {
            return self.follow_running(who, id, &job_id, text);
        }
        // 待开始／暂停的卡：要求已追加进卡，按当前状态重启，不新建卡、不改原有目标与验收。
        // 重启没成（任务链不完整等）就退回下面原有的「续跑一轮」：追问不能悄悄丢。
        if let Some(action) = restart {
            match self.control_task(who, id, action, None) {
                Ok(status) => {
                    return Ok(format!(
                        "任务 {id} 已带上这条追问{}（状态 {status}）；未新建卡",
                        crate::ledger::control::verb(action)
                    ))
                }
                Err(error) => {
                    crate::log_err(&self.data, &format!("追问重启 {id} 未成：{error}"));
                    // 暂停中的卡还挂着 held 的 job：这时候再走下面的「续跑一轮」会多拉出一轮，
                    // 宁愿把原因交回去，也不让同一张卡两份活并行。
                    if held {
                        return Err(format!("追问没能重启任务 {id}：{error}"));
                    }
                }
            }
        }
        let request = crate::task_ops::continue_request(&record, Some(text))?;
        if self.runner_host(&record.runner).is_none() {
            return Err("原执行器不在线；未改派、未新建会话".into());
        }
        if record.jobs.is_empty() {
            let bound = crate::ledger::task::on_job(
                &self.data,
                &crate::ledger::task::JobEvent {
                    id: &record.id,
                    from: &record.source.from,
                    runner: &record.runner,
                    phase: record.status.as_str(),
                    text: &record.goal,
                    result: &record.result,
                    kind: "task",
                    scope: &record.scope,
                    ts: now_ms(),
                    ..Default::default()
                },
            )
            .ok_or("无法绑定原任务执行链；未发送")?;
            crate::ledger::task::save(&self.data, &bound)
                .map_err(|error| format!("原任务绑定保存失败：{error}"))?;
        }
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = false;
        flags.parent = record
            .jobs
            .last()
            .cloned()
            .unwrap_or_else(|| record.id.clone());
        flags.goal = Some(record.goal.clone());
        flags.priority = record.priority;
        flags.resources = record.resources.clone();
        flags.depends_on = record.depends_on.clone();
        flags.submission_id = format!(
            "{}{id}",
            crate::task_ops::CONTINUE_SUBMISSION_PREFIX,
            id = nid()
        );
        let scope = if record.scope == "dm" {
            Scope::Dm
        } else {
            Scope::Room
        };
        let peer = (scope == Scope::Dm).then(|| record.runner.clone());
        let job_id = self
            .assign(&record.runner, scope, who, peer, request.encode(), flags)
            .ok_or("继续请求未入队")?;
        crate::ledger::task::append_log(
            &self.data,
            id,
            "continue_input",
            None,
            &job_id,
            &request.text,
        );
        Ok(format!(
            "任务 {id} 已收到追问：在这个任务自己的上下文里续跑，结果回写同卡"
        ))
    }

    fn start_receipt_recheck(
        &mut self,
        who: &str,
        record: &crate::ledger::task::TaskRecord,
    ) -> Result<String, String> {
        self.queue_receipt_recheck(who, record, false)
    }

    pub(super) fn queue_receipt_recheck(
        &mut self,
        who: &str,
        record: &crate::ledger::task::TaskRecord,
        automatic: bool,
    ) -> Result<String, String> {
        let id = &record.id;
        let receipt = record
            .receipt_ref()
            .filter(|_| record.awaiting_receipt_review())
            .ok_or("本卡没有待独立复核的交付回执")?;
        self.ensure_independent_verify_allowed(who, record)?;
        if self.is_task_assignee(RUMI, &record.runner)
            || rumi_core::protocol::device_agent_parts(&record.runner)
                .is_some_and(|(_, _, agent)| rumi_core::protocol::is_rumi(&agent))
        {
            return Err("Rumi 是原执行器；请由独立验收方只读核对后提交 rumi_task.verify".into());
        }
        let submission_id = format!(
            "receipt-recheck:{id}:{}:{}",
            receipt.dispatch_id, receipt.receipt_id
        );
        if self
            .jobs
            .values()
            .any(|job| job.submission_id == submission_id)
        {
            return Ok(format!("任务 {id} 的当前回执已有独立复核在处理"));
        }
        self.check_receipt_review(record)?;
        let mut flags = AskFlags::task(None);
        flags.chat = true;
        flags.submission_id = submission_id;
        flags.defer_schedule = automatic;
        let prompt = format!(
            "{}只读复核任务 {id} 的回执 {}",
            if automatic { "自动" } else { "手动" },
            receipt.receipt_id,
        );
        flags.receipt_review = Some(ReceiptReview {
            task_id: id.clone(),
            receipt,
            checks: record.acceptance.clone(),
            evidence: Vec::new(),
            checked: Vec::new(),
        });
        self.assign_checked(RUMI, Scope::Dm, who, Some(RUMI.into()), prompt, flags)?;
        Ok(format!(
            "任务 {id} 已请求独立复核；原执行不重跑，复核结果会写回任务卡"
        ))
    }

    /// 任务还有在跑或排队的 job：追问写进任务线；在跑的同时投给执行端，下一次模型调用前插入。
    fn follow_running(
        &mut self,
        who: &str,
        task_id: &str,
        job_id: &str,
        text: &str,
    ) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("追问内容不能为空".into());
        }
        let Some(job) = self.jobs.get(job_id) else {
            return Err("任务的执行项已不在；请稍后再追问".into());
        };
        // 进程内自己跑的那一轮也算在执行：`HUB_CHAT_HOST` 走进程内直投，不再排除。
        let running = job.life == Life::Inflight;
        let host = job_host(job).to_string();
        let in_process = host == HUB_CHAT_HOST;
        let followup_id = format!("fu-{}", nid());
        crate::ledger::task::append_log(
            &self.data,
            task_id,
            "followup_input",
            None,
            &followup_id,
            text,
        );
        let reply = if running {
            self.followups
                .entry(job_id.to_string())
                .or_default()
                .push(PendingFollowup {
                    id: followup_id.clone(),
                    task_id: task_id.to_string(),
                    who: who.to_string(),
                    text: text.to_string(),
                    chat: false,
                    runner: job.runner.clone(),
                    scope: job.scope,
                    to: job.to.clone(),
                });
            // 本进程自己跑的那轮：直接投进进程内收件箱，和对话线
            // `attach_chat_followup` 同一条路；别的执行端按连接投递。
            let delivered = if in_process {
                crate::agent::followup::push(job_id, &followup_id, text);
                true
            } else if self.clients.contains_key(&host) {
                self.send_to(
                    &host,
                    &ServerMsg::Followup {
                        job_id: job_id.to_string(),
                        id: followup_id.clone(),
                        text: text.to_string(),
                    },
                );
                true
            } else {
                false
            };
            // 定位用：Followup 到底发给了哪条连接、有没有送到。没送到就如实回执，
            // 别再说「下一次模型调用前插入」——那条追问只能等轮末续跑带上。
            crate::ledger::task::append_log(
                &self.data,
                task_id,
                "followup_route",
                None,
                &followup_id,
                &format!("host={host} in_process={in_process} delivered={delivered}"),
            );
            if delivered {
                format!("任务 {task_id} 正在执行：追问会在它下一次模型调用前插入这一轮")
            } else {
                format!(
                    "任务 {task_id} 正在执行，但执行端连接不在；这条追问已记在任务线，这一轮结束时会带进下一轮"
                )
            }
        } else {
            format!("任务 {task_id} 在排队：开始执行时会带上这条追问")
        };
        self.publish_tasks();
        Ok(reply)
    }

    /// 执行端确认追问已插入。
    fn followup_injected(&mut self, job_id: &str, followup_id: &str) {
        let Some(list) = self.followups.get_mut(job_id) else {
            return;
        };
        let Some(pos) = list.iter().position(|item| item.id == followup_id) else {
            return;
        };
        let item = list.remove(pos);
        if list.is_empty() {
            self.followups.remove(job_id);
        }
        if !item.chat {
            crate::ledger::task::append_log(
                &self.data,
                &item.task_id,
                "followup_injected",
                None,
                &item.id,
                "",
            );
        }
    }

    /// 对话线：把新话插进同一 session 正在跑的那一轮，不另开 job。
    /// 气泡旁补一句房间提示，看得出这句是插进进行中的那一轮。
    pub(super) fn attach_chat_followup(&mut self, job_id: &str, who: &str, text: &str) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let host = job_host(job).to_string();
        let runner = job.runner.clone();
        let scope = job.scope;
        let to = job.to.clone();
        let followup_id = format!("fu-{}", nid());
        self.followups
            .entry(job_id.to_string())
            .or_default()
            .push(PendingFollowup {
                id: followup_id.clone(),
                task_id: job_id.to_string(),
                who: who.to_string(),
                text: text.to_string(),
                chat: true,
                runner: runner.clone(),
                scope,
                to,
            });
        if host == HUB_CHAT_HOST {
            // 本进程自己跑的那轮：直接投进进程内收件箱。
            crate::agent::followup::push(job_id, &followup_id, text);
        } else {
            self.send_to(
                &host,
                &ServerMsg::Followup {
                    job_id: job_id.to_string(),
                    id: followup_id.clone(),
                    text: text.to_string(),
                },
            );
        }
        let shown = if runner.trim().is_empty() {
            job_id.to_string()
        } else {
            runner
        };
        let note = format!("这条消息已排入 {shown} 的当前会话：等下一次推理；若本轮结束则接续");
        if scope == Scope::Room {
            self.note(&note);
        } else {
            let msg = ServerMsg::Sys {
                text: note,
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            };
            self.send_person(who, &msg);
        }
    }

    /// 本轮未确认注入的追问，按原会话或任务合并续接。
    pub(super) fn requeue_followups(&mut self, leftovers: Vec<PendingFollowup>) {
        let mut groups: Vec<(String, String, Vec<PendingFollowup>)> = Vec::new();
        let mut chats: Vec<PendingFollowup> = Vec::new();
        for item in leftovers {
            if item.chat {
                if let Some(first) = chats.iter_mut().find(|first| {
                    first.runner == item.runner
                        && first.scope == item.scope
                        && first.to == item.to
                        && first.who == item.who
                }) {
                    first.text.push_str("\n\n");
                    first.text.push_str(&item.text);
                } else {
                    chats.push(item);
                }
                continue;
            }
            match groups
                .iter_mut()
                .find(|(task, who, _)| *task == item.task_id && *who == item.who)
            {
                Some((_, _, items)) => items.push(item),
                None => groups.push((item.task_id.clone(), item.who.clone(), vec![item])),
            }
        }
        for item in chats {
            let mut flags = AskFlags::task(None);
            flags.chat = true;
            flags.submission_id = format!("chat-followup:{}", nid());
            if let Err(message) = self.assign_checked(
                &item.runner,
                item.scope,
                &item.who,
                item.to,
                item.text,
                flags,
            ) {
                crate::log_err(
                    &self.data,
                    &format!("会话 {} 未注入的追问续接失败：{message}", item.task_id),
                );
            }
        }
        for (task_id, who, items) in groups {
            for item in &items {
                crate::ledger::task::append_log(
                    &self.data,
                    &task_id,
                    "followup_requeued",
                    None,
                    &item.id,
                    &item.text,
                );
            }
            let text = items
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            if let Err(message) = self.continue_task(&who, &task_id, &text) {
                crate::log_err(
                    &self.data,
                    &format!("追问续跑失败（任务 {task_id}）：{message}"),
                );
                self.send_person(
                    &who,
                    &ServerMsg::Err {
                        message: format!("任务 {task_id} 的追问没能续跑：{message}"),
                    },
                );
            }
        }
    }

    fn on_turn_chunk(&mut self, job: &Job, target: &str, result: &str) -> Result<(), String> {
        let meta: TurnChunkMeta =
            serde_json::from_str(target).map_err(|error| format!("全文块元数据不合法：{error}"))?;
        if meta.seq == 0 || meta.source.trim().is_empty() {
            return Err("全文块序号或来源不合法".into());
        }
        let seen = self.turn_chunk_seq.get(&job.id).copied().unwrap_or(0);
        if meta.seq <= seen {
            return Ok(());
        }
        let rec = crate::agent::archive::open_turn(
            &self.data,
            &job.id,
            &job.asker,
            if job.sent_text.is_empty() {
                &job.text
            } else {
                &job.sent_text
            },
        )
        .ok_or("全文块无法打开日志文件")?;
        if seen == 0 {
            rec.section(
                "source",
                &format!("runner={} device={}", job.runner, meta.source),
            );
        }
        rec.append_raw(result);
        if meta.done {
            rec.section("relay", "done");
        }
        self.turn_chunk_seq.insert(job.id.clone(), meta.seq);
        Ok(())
    }

    /// 计划没写进卡：留痕，并把原因回给执行端。
    /// `rumi_plan` 工具早已返回成功，只有这条回执能让模型在下一轮看见失败原因。
    /// 只在执行端就是本 job 的持有者时投递——门禁失败常因 job 已经不在执行，那时没人可收。
    fn reject_plan_with_receipt(&mut self, host: &str, job_id: &str, reason: &str) {
        crate::ledger::task::reject_plan(&self.data, job_id, host, reason);
        if self
            .jobs
            .get(job_id)
            .is_some_and(|job| job_host(job) == host)
        {
            self.send_to(
                host,
                &ServerMsg::PlanRejected {
                    job_id: job_id.to_string(),
                    reason: reason.to_string(),
                },
            );
        }
    }

    /// plan 压栈时的「塞种子」判定：同一批工作不要再开一条线。
    ///
    /// 双门槛（任一不过就不动作）：
    /// 1. `similar_request` 认为 plan 目标与候选任务同一意图；
    /// 2. 步骤标题双字覆盖率 ≥ `STEP_OVERLAP_THRESHOLD`。
    /// 误塞比多开贵，所以候选必须唯一，else 宁可多开。
    fn seed_plan_requirement(
        &mut self,
        job_id: &str,
        plan: &[rumi_core::protocol::Todo],
        meta: Option<&rumi_core::protocol::PlanMeta>,
    ) {
        use crate::ledger::task::{self, RequirementUpdate, TaskStatus};
        let Some(owner) = task::owner(&self.data, job_id) else {
            return;
        };
        let plan_goal = meta
            .map(|meta| meta.goal.trim().to_string())
            .filter(|goal| !goal.is_empty())
            .or_else(|| self.jobs.get(job_id).map(|job| job.goal.trim().to_string()))
            .unwrap_or_default();
        if plan_goal.is_empty() {
            return;
        }
        let titles: Vec<String> = plan
            .iter()
            .map(|item| item.title.trim().to_string())
            .filter(|title| !title.is_empty())
            .collect();
        if titles.is_empty() {
            return;
        }
        let runner = self
            .jobs
            .get(job_id)
            .map(|job| job.runner.clone())
            .unwrap_or_default();
        let mut candidates: Vec<_> = task::list(&self.data)
            .into_iter()
            .filter(|record| {
                record.id != owner
                    && !record.deleted
                    && record.runner == runner
                    && matches!(
                        record.status,
                        TaskStatus::Queued
                            | TaskStatus::Running
                            | TaskStatus::Paused
                            | TaskStatus::Planned
                    )
                    && (task::similar_request(&record.original_request, &plan_goal)
                        || task::similar_request(&record.goal, &plan_goal))
                    && task::step_overlap(&titles, &record.steps) >= task::STEP_OVERLAP_THRESHOLD
            })
            .collect();
        if candidates.len() != 1 {
            return;
        }
        let candidate = candidates.pop().unwrap();
        let update = RequirementUpdate {
            source: format!("plan {job_id}"),
            text: plan_goal,
            acceptance: String::new(),
        };
        if let Err(error) = task::seed_requirement(&self.data, &candidate.id, update) {
            // 塞不进（状态不对、goal 到顶、重复）都只留痕，不影响本次 plan 已写入。
            crate::log_err(
                &self.data,
                &format!("plan 种子跳过 {}: {error}", candidate.id),
            );
        }
    }

    pub(super) fn on_client(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
            ClientMsg::PromoteTask {} => {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "会话不再自动转任务；请用 rumi_task create 建卡".into(),
                    },
                );
                return name.into();
            }
            ClientMsg::McpConfig { config } => {
                self.sync_mcp_config(name, config);
                return name.into();
            }
            ClientMsg::RunnerDrain { id } => {
                if id.is_empty() || id.len() > 128 {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "排空请求 id 无效".into(),
                        },
                    );
                } else if self.seats.get(name).is_some_and(|seat| {
                    seat.agent && seat.session == crate::client::runner::SESSION
                }) {
                    self.draining_runners.insert(name.to_string());
                    self.send_to(name, &ServerMsg::RunnerDrainAck { id });
                    self.schedule();
                } else {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "只有 Runner 可以排空自身".into(),
                        },
                    );
                }
                return name.into();
            }
            ClientMsg::Devices {
                id,
                action,
                target,
                text,
                from,
            } => {
                self.devices_request(name, id, action, target, text, from);
                return name.into();
            }
            ClientMsg::DevicePong { id } => {
                self.device_pong(name, &id);
                return name.into();
            }
            ClientMsg::DeviceStatus {
                sha,
                update_state,
                update_error,
                deployment,
            } => {
                let mut warning = None;
                if let Some(seat) = self.seats.get_mut(name) {
                    let previous = std::mem::take(&mut seat.sha);
                    let reported = sha.trim();
                    if reported != previous {
                        warning = build_mismatch_warning(reported);
                    }
                    if matches!(
                        update_state.as_str(),
                        "ci_pending" | "ci_red" | "activation_pending"
                    ) {
                        self.freshness_sent
                            .retain(|(device, _)| device != &seat.device);
                    }
                    seat.sha = sha.trim().to_string();
                    seat.update_state = update_state.trim().to_string();
                    seat.update_error = update_error.trim().to_string();
                    if let Some(deployment) = deployment {
                        seat.deployment = Some(deployment);
                    }
                    self.fanout(&self.presence(), None);
                }
                if let Some(text) = warning {
                    let ts = now_ms();
                    self.send_to(
                        name,
                        &ServerMsg::Sys {
                            text,
                            ts,
                            tag: String::new(),
                            task_id: String::new(),
                        },
                    );
                }
                return name.into();
            }
            _ => {}
        }
        if self.silent.contains(name) {
            return self.on_dispatch(name, msg);
        }

        if self.is_extra(name) {
            match &msg {
                ClientMsg::Grant { .. } | ClientMsg::Rumi { .. } => {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "这台不能改房间，用占着名字的那台".into(),
                        },
                    );
                    return name.to_string();
                }
                _ => {}
            }
        }
        let who = self.person_of(name);
        let (msg, images) = match msg {
            ClientMsg::Ask {
                text,
                to,
                runner,
                images,
                id,
            } => {
                let aide_command =
                    super::session_route::direct(&text).is_some_and(|route| route.private_chat());
                let error = if aide_command {
                    Some("AIDE 命令不接受输入框图片；请用 upload 和 send-json".into())
                } else if images.is_empty() {
                    Some("没有图片".to_string())
                } else if to.is_some() && runner.is_some() {
                    Some("私信图片不能指定其他执行者".to_string())
                } else {
                    validate_images(&images).err()
                };
                if let Some(message) = error {
                    self.reject_chat(name, &accept_line_id(&id), message);
                    return name.to_string();
                }
                let text = if text.trim().is_empty() {
                    crate::prompts::runtime::IMAGE_ONLY_REQUEST.to_string()
                } else {
                    text
                };
                let msg = if let Some(to) = to {
                    ClientMsg::Dm {
                        to,
                        text,
                        ask: true,
                        id,
                    }
                } else {
                    ClientMsg::Say {
                        text,
                        ask: true,
                        runner,
                        id,
                    }
                };
                (msg, images)
            }
            ClientMsg::Say { text, ask: true, id, .. }
                if super::session_route::direct(&text).is_some_and(|route| route.private_chat()) =>
            {
                (
                    ClientMsg::Dm { to: RUMI.into(), text, ask: true, id },
                    Vec::new(),
                )
            }
            msg => (msg, Vec::new()),
        };
        match msg {
            ClientMsg::RunnerDrain { .. }
            | ClientMsg::PromoteTask {}
            | ClientMsg::Devices { .. }
            | ClientMsg::DevicePong { .. }
            | ClientMsg::DeviceStatus { .. } => unreachable!(),
            ClientMsg::TurnStats { job_id, stats } => {
                self.note_turn_stats(name, &job_id, stats);
            }
            ClientMsg::TaskAnswerWithdraw { answer } => {
                let reply = self.withdraw_task_answer(&who, &answer);
                self.send_to(
                    name,
                    &ServerMsg::TaskAnswerWithdrawReceipt {
                        answer,
                        accepted: reply.is_ok(),
                        error: reply.err(),
                    },
                );
            }
            ClientMsg::Ruminate {
                id,
                prompt_template,
                pair,
            } => {
                self.ruminate(name, id, prompt_template, *pair);
            }
            ClientMsg::Tasks => {
                self.task_subscribers.insert(name.to_string());
                self.send_tasks(name);
            }
            ClientMsg::DeletedTasks => self.send_deleted_tasks(name),
            // 并卡已下线：「把新要求塞进存量任务」走 merge_requirement / seed_requirement，
            // 不改任务身份。协议变体保留，旧客户端不会因未知消息被断连。
            ClientMsg::TaskMerge { .. } => self.send_to(
                name,
                &ServerMsg::Err {
                    message: "并卡已下线：请用续派新增要求，或另开独立任务".into(),
                },
            ),
            ClientMsg::Crons => {
                self.cron_subscribers.insert(name.to_string());
                self.send_crons(name);
            }
            ClientMsg::Task {
                text,
                runner,
                to,
                priority,
                resources,
                depends_on,
            } => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "任务或对话不能为空".into(),
                        },
                    );
                    return name.to_string();
                }
                let resources = match super::scheduler::normalize_resources(resources) {
                    Ok(resources) => resources,
                    Err(message) => {
                        self.send_to(name, &ServerMsg::Err { message });
                        return name.to_string();
                    }
                };
                let raw = runner.trim().to_string();
                let resolved = if raw.is_empty() {
                    self.resolve_unqualified_room_runner(name, &text, &resources, true)
                } else {
                    self.resolve_runner_for_resources(Some(&raw), &resources)
                        .map(|runner| (runner, None))
                };
                let (runner, fallback_reason) = match resolved {
                    Ok(resolved) => resolved,
                    Err(message) => {
                        self.send_to(name, &ServerMsg::Err { message });
                        return name.to_string();
                    }
                };
                if let Some(message) = self.identity_runner_rejection(&runner, &text) {
                    self.send_to(name, &ServerMsg::Err { message });
                    return name.to_string();
                }
                let _ = self.start_independent(
                    name,
                    &who,
                    text,
                    runner,
                    to,
                    false,
                    priority,
                    resources,
                    depends_on,
                    fallback_reason,
                    true,
                    None,
                );
            }
            ClientMsg::TaskCreate { .. } => self.send_to(
                name,
                &ServerMsg::Err {
                    message: "任务工具建卡须使用静默连接".into(),
                },
            ),
            ClientMsg::Talk { text, runner, to } => {
                let _ = self.start_independent(
                    name,
                    &who,
                    text,
                    runner,
                    to,
                    false,
                    0,
                    Vec::new(),
                    Vec::new(),
                    None,
                    true,
                    None,
                );
            }
            ClientMsg::Plan {
                job_id,
                items,
                meta,
                meta_only,
            } => {
                if self.jobs.get(&job_id).is_some_and(|job| {
                    job.cron_only() && job_host(job) == name && job.life == Life::Inflight
                }) {
                    self.reject_plan_with_receipt(name, &job_id, "本轮只记 Cron 结果，不写任务卡计划");
                    return name.to_string();
                }
                if self.jobs.get(&job_id).is_some_and(|job| {
                    job_host(job) == name && job.life == Life::Inflight && !job.chat
                }) {
                    let validation = crate::agent::tools::plan::validate(&items).and_then(|()| {
                        crate::ledger::task::validate_plan_results(
                            &self.data,
                            &job_id,
                            (!meta_only).then_some(items.as_slice()),
                            meta.as_ref(),
                        )
                    });
                    match validation {
                        Ok(()) if meta_only => {
                            if let Some(job) = self.jobs.get(&job_id) {
                                let agent = super::util::shown_runner(job);
                                if crate::ledger::task::on_plan_update(
                                    &self.data,
                                    &job_id,
                                    &agent,
                                    None,
                                    meta.as_ref(),
                                )
                                .is_none()
                                {
                                    self.reject_plan_with_receipt(
                                        name,
                                        &job_id,
                                        "任务内容保存失败",
                                    );
                                    self.send_to(
                                        name,
                                        &ServerMsg::Err {
                                            message: "任务核对与计划保存失败，详见错误日志".into(),
                                        },
                                    );
                                    return name.to_string();
                                }
                            }
                            self.publish_tasks();
                        }
                        Ok(()) => {
                            if let Err(error) =
                                crate::ledger::save_plan(&self.data, &job_id, &items)
                            {
                                let message = format!("任务计划保存失败：{error}");
                                self.reject_plan_with_receipt(name, &job_id, &message);
                                self.send_to(name, &ServerMsg::Err { message });
                            } else {
                                if let Some(job) = self.jobs.get(&job_id) {
                                    let agent = super::util::shown_runner(job);
                                    if crate::ledger::task::on_plan_update(
                                        &self.data,
                                        &job_id,
                                        &agent,
                                        Some(&items),
                                        meta.as_ref(),
                                    )
                                    .is_none()
                                    {
                                        self.reject_plan_with_receipt(
                                            name,
                                            &job_id,
                                            "任务步骤保存失败",
                                        );
                                        self.send_to(
                                            name,
                                            &ServerMsg::Err {
                                                message: "任务核对与计划保存失败，详见错误日志"
                                                    .into(),
                                            },
                                        );
                                        return name.to_string();
                                    }
                                }
                                self.relay_plan(&job_id, items.clone());
                                self.seed_plan_requirement(&job_id, &items, meta.as_ref());
                                self.publish_tasks();
                            }
                        }
                        Err(message) => {
                            self.reject_plan_with_receipt(name, &job_id, &message);
                            self.send_to(name, &ServerMsg::Err { message });
                        }
                    }
                } else {
                    let reason = match self.jobs.get(&job_id) {
                        None => "执行已结束",
                        Some(job) if job_host(job) != name => "不属于当前执行",
                        Some(job) if job.life != Life::Inflight => "任务不在执行中",
                        Some(job) if job.chat => "对话会话不写任务卡",
                        Some(_) => "不属于当前执行",
                    };
                    self.reject_plan_with_receipt(name, &job_id, reason);
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: format!("计划未写入任务卡：{reason}"),
                        },
                    );
                }
            }
            ClientMsg::TaskEvent {
                job_id,
                action,
                target,
                result,
            } => {
                let target = if action == crate::task_ops::CONTINUE_ACTION {
                    name
                } else {
                    &target
                };
                self.on_task_event(name, &job_id, &action, target, &result);
            }
            ClientMsg::Ask { .. } => unreachable!("image requests are normalized by on_client"),
            ClientMsg::Join { .. } => {}
            ClientMsg::McpConfig { .. } => {}
            ClientMsg::Assign {
                text,
                runner,
                from,
                priority,
                resources,
                depends_on,
                to,
            } => {
                return self.dispatch(
                    name, text, runner, from, priority, resources, depends_on, to,
                );
            }
            ClientMsg::Rename { name: next } => return self.rename(name, &next),
            ClientMsg::Grant { name: who, on } => return self.grant(name, &who, on),
            ClientMsg::Rumi { to, text } => return self.rumi_say(name, &to, &text),
            ClientMsg::Clear { to } => return self.clear(name, to),
            ClientMsg::Compact { to } => {
                let _ = to;
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "/compact 已移除".into(),
                    },
                );
                return name.to_string();
            }
            ClientMsg::CompactResult { id, summary, error } => {
                let _ = (id, summary, error);
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "/compact 已移除".into(),
                    },
                );
                return name.to_string();
            }
            ClientMsg::Retry { job_id, images } => {
                if let Err(message) = self.retry_job(name, &who, &job_id, images) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::Say {
                text,
                ask,
                runner,
                id,
            } => {
                let legacy_replay = super::session_route::replayable_text(&text);
                let text = legacy_replay.unwrap_or(&text).to_string();
                let id = accept_line_id(&id);
                if text.trim().is_empty() {
                    if id.starts_with("chat-v1-") {
                        self.reject_chat(name, &id, "消息不能为空".into());
                    }
                    return name.to_string();
                }
                if self.replay_line(name, &who, &id, Scope::Room, None) {
                    return name.to_string();
                }
                let raw = runner.filter(|r| !r.trim().is_empty());
                let (runner, fallback_reason) = if ask {
                    if let Some(explicit) = raw.as_deref() {
                        match self.resolve_runner_for_resources(Some(explicit), &[]) {
                            Ok(runner) => (runner, None),
                            Err(message) => {
                                self.reject_chat(name, &id, message);
                                return name.to_string();
                            }
                        }
                    } else if images.is_empty() && super::session_route::direct(&text).is_some() {
                        (RUMI.into(), None)
                    } else {
                        match self.resolve_unqualified_room_runner(name, &text, &[], false) {
                            Ok(resolved) => resolved,
                            Err(message) => {
                                self.reject_chat(name, &id, message);
                                return name.to_string();
                            }
                        }
                    }
                } else {
                    (raw.unwrap_or_default(), None)
                };
                if ask
                    && legacy_replay.is_some()
                    && !id.starts_with("chat-v1-")
                    && !text.contains('\n')
                    && self.jobs.values().any(|job| {
                        job.chat
                            && job.scope == Scope::Room
                            && job.asker == who
                            && job.text == text
                            && job.images == images
                            && shown_runner(job) == runner
                    })
                {
                    self.send_to(
                        name,
                        &ServerMsg::Msg {
                            id,
                            scope: Scope::Room,
                            from: who.clone(),
                            to: None,
                            text,
                            ts: now_ms(),
                            tag: String::new(),
                            task_id: String::new(),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = image_caption(&text, &images);
                let tag = self.source_tag(&who).to_string();
                let entry = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Room,
                    from: who.clone(),
                    to: None,
                    text: shown.clone(),
                    ts,
                    tag: tag.clone(),
                    task_id: String::new(),
                };
                if let Err(error) = self.accept_chat(entry) {
                    crate::log_err(&self.data, &format!("聊天消息保存失败：{error}"));
                    self.reject_chat(name, &id, "Hub 未保存消息，请稍后重试".into());
                    return name.to_string();
                }
                self.fanout(
                    &ServerMsg::Msg {
                        id: id.clone(),
                        scope: Scope::Room,
                        from: who.clone(),
                        to: None,
                        text: shown,
                        ts,
                        tag,
                        task_id: String::new(),
                    },
                    None,
                );
                if ask
                    && self
                        .duplicate_submission(
                            &runner,
                            Scope::Room,
                            &who,
                            None,
                            &text,
                            &images,
                            &id,
                            None,
                        )
                        .is_some()
                {
                    return name.to_string();
                }
                let assigned = if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id.clone();
                    flags.chat = true;
                    self.assign(&runner, Scope::Room, &who, None, text, flags)
                } else {
                    None
                };
                // 建了卡：这条发言收成一行系统通知，卡号挂上去。没建卡（闲聊）就不动。
                if let Some(job_id) = assigned.as_deref() {
                    self.tag_assign_for_job(job_id);
                }
                if let (Some(job_id), Some(reason)) = (assigned, fallback_reason.as_deref()) {
                    self.note_fallback_reason(&job_id, reason);
                }
            }
            ClientMsg::Dm { to, text, ask, id } => {
                let to = to.trim().to_string();
                let legacy_replay = super::session_route::replayable_text(&text);
                let text = legacy_replay.unwrap_or(&text).to_string();
                let id = accept_line_id(&id);
                if to.is_empty() || text.trim().is_empty() {
                    self.reject_chat(name, &id, "用法 /dm 名字 内容".into());
                    return name.to_string();
                }
                if self.replay_line(name, &who, &id, Scope::Dm, Some(&to)) {
                    return name.to_string();
                }
                if to == who {
                    self.reject_chat(name, &id, "不能私信自己".into());
                    return name.to_string();
                }
                let local_aide = ask
                    && to == RUMI
                    && super::session_route::direct(&text).is_some_and(|route| route.private_chat());
                if !local_aide && !self.live(&to) {
                    self.reject_chat(name, &id, format!("{to} 不在线"));
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = local_aide
                    .then(|| super::session_route::aide_chat_text(&text))
                    .flatten()
                    .unwrap_or_else(|| image_caption(&text, &images));
                let tag = if local_aide {
                    rumi_core::protocol::TAG_AIDE_CHAT
                } else {
                    self.source_tag(&who)
                }
                .to_string();
                let hist = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown.clone(),
                    ts,
                    tag: tag.clone(),
                    task_id: String::new(),
                };
                if let Err(error) = self.accept_chat(hist) {
                    crate::log_err(&self.data, &format!("聊天消息保存失败：{error}"));
                    self.reject_chat(name, &id, "Hub 未保存消息，请稍后重试".into());
                    return name.to_string();
                }
                let msg = ServerMsg::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown,
                    ts,
                    tag,
                    task_id: String::new(),
                };
                self.send_person(&who, &msg);
                self.send_person(&to, &msg);
                if ask
                    && self
                        .duplicate_submission(
                            &to,
                            Scope::Dm,
                            &who,
                            Some(&to),
                            &text,
                            &images,
                            &id,
                            None,
                        )
                        .is_some()
                {
                    return name.to_string();
                }
                if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id.clone();
                    flags.chat = true;
                    if let Some(job_id) =
                        self.assign(&to, Scope::Dm, &who, Some(to.clone()), text, flags)
                    {
                        self.tag_assign_for_job(&job_id);
                    }
                }
            }
            ClientMsg::Prog {
                job_id,
                scope,
                asker,
                to,
                phase,
                text,
                gateway_diag,
            } => {
                let _ = scope;
                let _ = asker;
                let _ = to;
                self.on_job_prog(name, job_id, phase, text, gateway_diag);
            }
            other => {
                if !self.handle_workspace_request(name, Some(&who), other) {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "此连接不支持该消息".into(),
                        },
                    );
                }
            }
        }
        name.to_string()
    }

    fn sync_mcp_config(&mut self, name: &str, config: Option<String>) {
        let person = self.person_of(name);
        let mut changed = false;
        if let Some(config) = config {
            let valid = config.len() <= 1024 * 1024
                && serde_json::from_str::<serde_json::Value>(&config)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .is_some_and(|object| {
                        object
                            .get("mcpServers")
                            .or_else(|| object.get("servers"))
                            .is_some_and(serde_json::Value::is_object)
                    });
            if !valid {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "MCP 配置无效，未保存".into(),
                    },
                );
                return;
            }
            self.mcp_configs.insert(person.clone(), config);
            changed = true;
        } else if self.mcp_configs.remove(&person).is_some() {
            changed = true;
        }
        if changed {
            if let Err(error) = super::save_mcp_configs(&self.data, &self.mcp_configs) {
                crate::log_err(&self.data, &format!("MCP 配置保存失败: {error}"));
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "MCP 配置保存失败".into(),
                    },
                );
                return;
            }
        }
        let config = self.mcp_configs.get(&person).cloned();
        self.send_to(name, &ServerMsg::McpConfig { config });
    }

    pub(super) fn retry_job(
        &mut self,
        name: &str,
        who: &str,
        id: &str,
        images: Vec<Image>,
    ) -> Result<(), String> {
        validate_images(&images)?;
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let source = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("重连任务记录缺失，不能安全重放")?;
        let origin = crate::ledger::root(&rows, id).ok_or("重连任务链缺失")?;
        if origin.from != who || source.kind == "managed_task" || source.kind == "review" {
            return Err("不能重放他人任务或独立任务".into());
        }
        if let Some(live) = self.jobs.values().find(|job| {
            crate::ledger::root(&rows, &job.id).is_some_and(|root| root.id == origin.id)
        }) {
            let live_id = live.id.clone();
            if job_host(live) == name {
                self.launch(&live_id);
                return Ok(());
            }
            return Err("原任务仍在执行或等工具；没有启动第二条链".into());
        }
        if rows.iter().any(|row| {
            crate::ledger::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
                && (matches!(row.phase.as_str(), "accepted" | "cleared") || row.result == STOPPED)
        }) || source.result != "断线取消"
        {
            return Err("原任务并非断线取消；先核对结果，不能自动重放".into());
        }
        let source = rows
            .iter()
            .find(|row| {
                crate::ledger::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
                    && !rows.iter().any(|child| child.parent == row.id)
            })
            .ok_or("重连任务活链无法判定")?;
        if source.result != "断线取消" {
            return Err("原链已有新的结果，不能重放僵尸任务".into());
        }
        let scope = if source.scope == "room" {
            Scope::Room
        } else {
            Scope::Dm
        };
        let mut text = rumi_core::protocol::replayed_text(&origin.task)
            .unwrap_or(&origin.task)
            .to_string();
        let mut flags = AskFlags::task(None);
        flags.parent = source.id.clone();
        flags.goal = Some(origin.task.clone());
        flags.images = images;
        flags.edit = self.edit_granted(who, &source.runner);
        flags.rumi = rumi_core::protocol::is_rumi(&source.runner);
        flags.submission_id = origin.submission_id.clone();
        if let Some(record) = crate::ledger::task::load(&self.data, &origin.id) {
            if record.checkpoint != Default::default() {
                text = crate::ledger::control::resume_prompt(
                    &origin.id,
                    &record.goal,
                    &record.result,
                    Some(&record),
                );
            }
        }
        let record = crate::ledger::task::load(&self.data, &origin.id);
        let runner = pinned_runner_parts(
            &source.runner,
            record
                .as_ref()
                .map(|record| record.execution_device.as_str())
                .unwrap_or(""),
            rumi_core::protocol::is_rumi(&source.runner),
        );
        self.assign(
            &runner,
            scope,
            who,
            (scope == Scope::Dm).then(|| runner.clone()),
            text,
            flags,
        )
        .ok_or_else(|| String::from("重连执行者不在线，任务未启动"))?;
        Ok(())
    }

    pub(super) fn rumi_say(&mut self, who: &str, to: &str, text: &str) -> String {
        if self.editor.as_deref() != Some(who) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "只有工作空间能代表 rumi".into(),
                },
            );
            return who.to_string();
        }
        let text = text.trim();
        if to.is_empty() || text.is_empty() {
            return who.to_string();
        }
        self.note(text);
        who.to_string()
    }

    fn ruminate(
        &mut self,
        name: &str,
        id: String,
        prompt_template: String,
        pair: [rumi_core::protocol::RuminationTerm; 2],
    ) {
        if id.is_empty() || id.len() > 128 {
            self.send_to(
                name,
                &ServerMsg::Err {
                    message: "无效的碰撞请求 id".into(),
                },
            );
            return;
        }
        let accepted = crate::ruminations::prompt(&prompt_template, pair).and_then(|payload| {
            if self.ruminations.contains_key(name) {
                return Err("此连接已有一次碰撞在运行".into());
            }
            let host = super::types::HUB_CHAT_HOST;
            if self.node_task_count(host) >= self.node_background_limit(host)? {
                return Err("Hub 后台槽位已满，请稍后再碰撞".into());
            }
            Ok(payload)
        });
        let payload = match accepted {
            Ok(payload) => payload,
            Err(error) => {
                self.send_to(
                    name,
                    &ServerMsg::RuminationResult {
                        id,
                        result: Err(error),
                    },
                );
                return;
            }
        };
        let seat = name.to_string();
        let run = rumi_core::protocol::nid();
        let event_run = run.clone();
        let events = self.local_job_tx.clone();
        let data = self.data.clone();
        let job = tokio::spawn(async move {
            let result = crate::ruminations::collide(&data, &payload).await;
            if events
                .send(super::types::LocalJobEvent::Rumination {
                    seat,
                    run: event_run,
                    reply: ServerMsg::RuminationResult { id, result },
                })
                .is_err()
            {
                crate::log_err(&data, "思考云回复未送达：Hub 已退出");
            }
        });
        self.ruminations.insert(name.to_string(), (run, job));
    }

    pub(super) fn on_dispatch(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
            ClientMsg::TaskEvent {
                job_id,
                action,
                target,
                result,
            } => self.on_task_event(name, &job_id, &action, &target, &result),
            ClientMsg::Assign {
                text,
                runner,
                from,
                priority,
                resources,
                depends_on,
                to,
            } => self.dispatch(
                name, text, runner, from, priority, resources, depends_on, to,
            ),
            // 在任务里执行的 rumi 经 rumi_task.create 新建任务：静默连接没有登录身份，
            // 提出人记为工作区主人（第一个 --edit 连接），没有主人时拒绝。
            ClientMsg::TaskCreate {
                text,
                runner,
                to,
                priority,
                resources,
                depends_on,
                acceptance,
                dispatch,
            } => {
                let reply = self.create_task_from_silent(
                    text, runner, to, priority, resources, depends_on, acceptance, dispatch, name,
                );
                if let Err(message) = reply {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                name.to_string()
            }
            ClientMsg::Task { .. } => {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "任务工具建卡必须提交 acceptance；请更新执行端后重试".into(),
                    },
                );
                name.to_string()
            }
            other => {
                if !self.handle_workspace_request(name, None, other) {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "只能派发".into(),
                        },
                    );
                }
                name.to_string()
            }
        }
    }

    pub(super) fn dispatch(
        &mut self,
        session: &str,
        text: String,
        runner: Option<String>,
        from: Option<String>,
        priority: Option<i32>,
        resources: Vec<String>,
        depends_on: Vec<String>,
        to: Option<String>,
    ) -> String {
        let text = text.trim().to_string();
        if text.is_empty() {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "缺少任务文本".into(),
                },
            );
            return session.to_string();
        }
        let from = from.unwrap_or_default();
        let from = from.trim().to_string();
        if !valid_source(&from) {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "来源 1-24，不能有 /".into(),
                },
            );
            return session.to_string();
        }
        let resources = match super::scheduler::normalize_resources(resources) {
            Ok(resources) => resources,
            Err(message) => {
                self.send_to(session, &ServerMsg::Err { message });
                return session.to_string();
            }
        };
        if !depends_on.is_empty() {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "rumi send 派发暂不支持 --depends-on，请在 Tasks 页创建任务后设置依赖"
                        .into(),
                },
            );
            return session.to_string();
        }
        let priority = priority.unwrap_or(crate::ledger::task::AUTO_PRIORITY);
        let peer = to.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(peer) = peer {
            if !self.live(&peer) {
                self.send_to(
                    session,
                    &ServerMsg::Err {
                        message: format!("{peer} 不在线"),
                    },
                );
                return session.to_string();
            }
            let note = dispatch_notice(&from, &text);
            let ts = now_ms();
            let tag = rumi_core::protocol::TAG_DISPATCH;
            self.push_dm(
                &from,
                &peer,
                Hist::Sys {
                    text: note.clone(),
                    ts,
                    tag: tag.into(),
                    // 卡号要 assign 之后才有；这里不拿会话键顶替。
                    task_id: String::new(),
                },
            );
            let msg = ServerMsg::Sys {
                text: note,
                ts,
                tag: tag.into(),
                task_id: String::new(),
            };
            self.send_to(session, &msg);
            self.send_person(&peer, &msg);
            let mut flags = AskFlags::task(Some(session.to_string()));
            flags.task = true;
            flags.managed = true;
            flags.rumi = rumi_core::protocol::is_rumi(&peer);
            flags.edit = self.edit_granted(&from, &peer);
            flags.priority = priority;
            flags.resources = resources.clone();
            flags.depends_on = depends_on.clone();
            self.assign(&peer, Scope::Dm, &from, Some(peer.clone()), text, flags);
            return session.to_string();
        }
        let (runner, fallback_reason) = if runner
            .as_deref()
            .map(|runner| runner.trim().is_empty())
            .unwrap_or(true)
        {
            match self.resolve_unqualified_room_runner(session, &text, &resources, true) {
                Ok((runner, reason)) => (runner, reason),
                Err(message) => {
                    self.send_to(session, &ServerMsg::Err { message });
                    return session.to_string();
                }
            }
        } else {
            let hinted = runner;
            let runner = match self.resolve_runner_for_resources(hinted.as_deref(), &resources) {
                Ok(name) => name,
                Err(message) => {
                    self.send_to(session, &ServerMsg::Err { message });
                    return session.to_string();
                }
            };
            (runner, None)
        };
        let preflight_issue = self.preflight_issue_for_dispatch(&runner, &text);
        let note = dispatch_notice(&from, &text);
        let mut flags = AskFlags::task(Some(session.to_string()));
        flags.task = true;
        flags.managed = true;
        flags.rumi = rumi_core::protocol::is_rumi(&runner);
        flags.edit = self.edit_granted(&from, &runner);
        flags.priority = priority;
        flags.resources = resources;
        flags.depends_on = depends_on;
        let assigned = self.assign(&runner, Scope::Room, &from, None, text, flags);
        // 派发提示要带卡号：卡号就是 assign 落出来的 job id。
        self.note_tagged(
            &note,
            rumi_core::protocol::TAG_DISPATCH,
            assigned.as_deref().unwrap_or(""),
        );
        if let (Some(job_id), Some(reason)) = (assigned.clone(), fallback_reason.as_deref()) {
            self.note_fallback_reason(&job_id, reason);
        }
        if let (Some(job_id), Some(issue)) = (assigned, preflight_issue) {
            self.block_queued_job_with_confirmation(&job_id, &issue);
        }
        session.to_string()
    }

    pub(super) fn resolve_runner(&self, explicit: Option<&str>) -> Result<String, String> {
        self.resolve_runner_for_resources(explicit, &[])
    }

    fn resolve_unqualified_room_runner(
        &self,
        host: &str,
        text: &str,
        resources: &[String],
        task: bool,
    ) -> Result<(String, Option<String>), String> {
        let (hinted, from_sender_device) =
            self.hinted_runner_for_unqualified_room(host, text, task)?;
        if from_sender_device {
            let Some(preferred) = hinted.as_deref() else {
                return self
                    .resolve_runner_for_resources(None, resources)
                    .map(|runner| (runner, None));
            };
            if let Some(reason) = self.sender_device_fallback_reason(preferred) {
                // Global resource locks are enforced after enqueueing, not during fallback routing.
                let fallback = self.resolve_runner_for_resources(None, &[])?;
                return Ok((fallback, Some(reason)));
            }
        }
        self.resolve_runner_for_resources(hinted.as_deref(), resources)
            .map(|runner| (runner, None))
    }

    fn sender_device_fallback_reason(&self, runner: &str) -> Option<String> {
        let host = rumi_core::protocol::device_agent_parts(runner)
            .and_then(|(_, device, agent)| {
                let editor = rumi_core::protocol::is_rumi(&agent);
                let hosts: Vec<_> = self
                    .seats
                    .iter()
                    .filter(|(host, seat)| {
                        seat.device == device
                            && self.clients.contains_key(*host)
                            && if editor { seat.editor } else { seat.agent }
                    })
                    .map(|(host, _)| host.clone())
                    .collect();
                self.idle_runner_host(hosts, editor)
            })
            .or_else(|| {
                self.runner_host(runner)
                    .filter(|host| self.clients.contains_key(host))
            });
        let Some(host) = host else {
            return Some("本机设备不在线，已按现有规则回落派发".into());
        };
        let limit = match self.node_background_limit(&host) {
            Ok(limit) => limit,
            Err(error) => {
                return Some(format!(
                    "本机执行位配置异常（{error}），已按现有规则回落派发"
                ));
            }
        };
        if self.node_background_count(&host) >= limit {
            return Some("本机无空槽，已按现有规则回落派发".into());
        }
        None
    }

    fn hinted_runner_for_unqualified_room(
        &self,
        host: &str,
        text: &str,
        task: bool,
    ) -> Result<(Option<String>, bool), String> {
        if let Some(explicit) = self.explicit_runner_hint_from_text(text)? {
            return Ok((Some(explicit), false));
        }
        if let Some(device) = self.link_device_hint(host, text) {
            return Ok((
                Some(rumi_core::protocol::device_agent_target("*", &device, RUMI)),
                false,
            ));
        }
        if task {
            if let Some(device) = self.identity_device_hint(host, text)? {
                return Ok((
                    Some(rumi_core::protocol::device_agent_target("*", &device, RUMI)),
                    false,
                ));
            }
        }
        let Some(seat) = self.seats.get(host) else {
            return Ok((None, false));
        };
        if seat.device.trim().is_empty() {
            return Ok((None, false));
        }
        Ok((
            Some(rumi_core::protocol::device_agent_target(
                "*",
                &seat.device,
                RUMI,
            )),
            true,
        ))
    }

    fn explicit_runner_hint_from_text(&self, text: &str) -> Result<Option<String>, String> {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return Ok(None);
        };
        let separator = |c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c);
        let token = address
            .split(separator)
            .next()
            .map(str::trim)
            .unwrap_or_default();
        if token.is_empty() {
            return Ok(None);
        }
        if token.contains('/') {
            return Err("@ 目标暂只支持 bot 名，不支持设备/路径目标".into());
        }
        if !rumi_core::protocol::valid_runner(token) {
            return Err("@ 目标须为有效 bot 名（1-24，不能含空白或 /）".into());
        }
        let candidate = if rumi_core::protocol::is_rumi(token) {
            RUMI.to_string()
        } else {
            token.to_string()
        };
        self.resolve_runner_for_resources(Some(&candidate), &[])
            .map(Some)
    }

    fn link_device_hint(&self, host: &str, text: &str) -> Option<String> {
        let binding = super::link_mcp::detect(&self.data, text)?;
        let mut devices = super::link_mcp::devices_for_binding(&self.data, &binding);
        if devices.is_empty() {
            return None;
        }
        devices.sort();
        devices.dedup();
        let local = self
            .seats
            .get(host)
            .map(|seat| seat.device.clone())
            .unwrap_or_default();
        if !local.is_empty() && devices.iter().any(|device| device == &local) {
            return Some(local);
        }
        if devices.len() == 1 {
            return devices.into_iter().next();
        }
        None
    }

    fn identity_server_hint(&self, text: &str) -> Option<String> {
        let linked = crate::client::device::load_linked_devices(&self.data);
        if linked.mcp_servers.is_empty() {
            return None;
        }
        let needle = text.to_ascii_lowercase();
        let mut matches: Vec<String> = linked
            .mcp_servers
            .values()
            .flat_map(|servers| servers.iter())
            .filter(|server| !server.is_empty() && needle.contains(server.as_str()))
            .cloned()
            .collect();
        matches.sort();
        matches.dedup();
        matches.sort_by_key(|server| std::cmp::Reverse(server.len()));
        matches.into_iter().next()
    }

    fn identity_device_hint(&self, host: &str, text: &str) -> Result<Option<String>, String> {
        let Some(server) = self.identity_server_hint(text) else {
            return Ok(None);
        };
        let mut devices = crate::client::device::devices_with_mcp_server(&self.data, &server);
        if devices.is_empty() {
            return Ok(None);
        }
        devices.sort();
        devices.dedup();
        let local = self
            .seats
            .get(host)
            .map(|seat| seat.device.clone())
            .unwrap_or_default();
        if !local.is_empty() && devices.iter().any(|device| device == &local) {
            return Ok(Some(local));
        }
        if devices.len() == 1 {
            return Ok(devices.into_iter().next());
        }
        Err(format!(
            "身份能力 {server} 在多个设备上存在：{}；请显式指定目标设备",
            devices.join(", ")
        ))
    }

    fn identity_runner_rejection(&self, runner: &str, text: &str) -> Option<String> {
        let server = self.identity_server_hint(text)?;
        let (_, device, _) = rumi_core::protocol::device_agent_parts(runner)?;
        if crate::client::device::device_has_mcp_server(&self.data, &device, &server) {
            return None;
        }
        Some(format!(
            "设备 {device} 未配置身份能力 {server}；请派到持有该身份的设备"
        ))
    }

    fn resolve_runner_for_resources(
        &self,
        explicit: Option<&str>,
        resources: &[String],
    ) -> Result<String, String> {
        if let Some(name) = explicit.map(str::trim).filter(|name| !name.is_empty()) {
            if name.contains('/') {
                return self.resolve_qualified_runner(name);
            }
            if let Some(why) = self.assignee_rejection(name) {
                return Err(why);
            }
            return Ok(if rumi_core::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            }
            .to_string());
        }
        let background: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight && !interactive(&self.data, job))
            .collect();
        self.agents()
            .into_iter()
            .filter_map(|name| {
                let host = self.runner_host(&name)?;
                if self.node_background_count(&host) >= self.node_background_limit(&host).ok()?
                    || background
                        .iter()
                        .any(|job| resources.iter().any(|key| job.resources.contains(key)))
                {
                    return None;
                }
                let load = self
                    .jobs
                    .values()
                    .filter(|job| job.life == Life::Inflight && job_host(job) == host)
                    .count();
                Some((load, name))
            })
            .min()
            .map(|(_, name)| name)
            .ok_or_else(|| "没有可用执行席位：无可用宿主、槽位已满或资源冲突".into())
    }

    pub(super) fn resolve_qualified_runner(&self, target: &str) -> Result<String, String> {
        let (owner, requested, agent) = rumi_core::protocol::device_agent_parts(target)
            .ok_or_else(|| format!("无效的设备目标 {target}：需 owner/device/agent"))?;
        let mut known: Vec<_> = self
            .device_list()
            .into_iter()
            .map(|row| row.device)
            .collect();
        known.extend(crate::client::device::load_linked_devices(&self.data).devices);
        known.extend(self.jobs.values().filter_map(|job| {
            rumi_core::protocol::device_agent_parts(&job.runner).map(|(_, device, _)| device)
        }));
        known.retain(|name| !name.is_empty());
        known.sort();
        known.dedup();
        let unknown_device =
            |name: &str| format!("未知设备 {name}；已知设备：{}", known.join(", "));
        if owner != "*" {
            if !known.contains(&requested) {
                return Err(unknown_device(&requested));
            }
            self.validate_device_target(target)?;
            return Ok(target.to_string());
        }
        let requested = requested.trim().trim_end_matches('.');
        let mut matches: Vec<_> = known
            .iter()
            .filter(|name| name.eq_ignore_ascii_case(requested))
            .collect();
        if matches.is_empty() {
            matches = known
                .iter()
                .filter(|name| {
                    name.split('.')
                        .next()
                        .unwrap_or(name)
                        .eq_ignore_ascii_case(requested.split('.').next().unwrap_or(requested))
                })
                .collect();
        }
        let device = match matches.as_slice() {
            [device] => *device,
            [] => return Err(unknown_device(requested)),
            _ => {
                return Err(format!(
                    "设备名 {requested} 不唯一：{}",
                    matches.into_iter().cloned().collect::<Vec<_>>().join(", ")
                ))
            }
        };
        let agent = if rumi_core::protocol::is_rumi(&agent) {
            RUMI
        } else {
            &agent
        };
        let target = rumi_core::protocol::device_agent_target("*", device, agent);
        self.validate_device_target(&target)?;
        Ok(target)
    }

    // Archive this dispatch without publishing room/history chat.
}

/// 只是让人「接着干」的空话，不当补充落卡：落进去会被后面每个 job 反复读。
fn is_continue_hint(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['。', '！', '!', '.', ' ']);
    matches!(
        text,
        "继续" | "继续吧" | "接着做" | "接着干" | "往下" | "go on" | "continue" | "继续执行"
    )
}

/// 客户端上报的构建版本和本 Hub 不一致时的提示；版本未知时不提示。
fn build_mismatch_warning(client: &str) -> Option<String> {
    let hub = crate::build_commit().trim();
    let client = client.trim();
    if client.is_empty() || client == "unknown" || hub.is_empty() {
        return None;
    }
    if client.starts_with(hub) || hub.starts_with(client) {
        return None;
    }
    Some(format!(
        "版本不一致：这台客户端是 {client}，Hub 是 {hub}。请重新安装最新版并重启客户端和 Hub，否则新功能和工具参数可能对不上。"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 没运行体的卡：暂停的 resume，待开始／排队中的 start，其余（等回答、已结束）不重启。
    #[test]
    fn restart_action_maps_card_status() {
        use rumi_core::protocol::TaskAction;
        assert_eq!(Inner::restart_action("paused"), Some(TaskAction::Resume));
        assert_eq!(Inner::restart_action("planned"), Some(TaskAction::Start));
        assert_eq!(Inner::restart_action("queued"), Some(TaskAction::Start));
        for status in [
            "blocked",
            "done",
            "accepted",
            "cancelled",
            "error",
            "failed",
        ] {
            assert_eq!(
                Inner::restart_action(status),
                None,
                "{status} 不该被追问拉起"
            );
        }
    }
}

#[cfg(test)]
mod relay_record_tests;
