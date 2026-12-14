//! Hub dispatch responsibility.
//! 职责分段：路由决策、离线队列、runner 心跳/分片回放。

use super::*;
use crate::hub::jobs::StartIndependentOutcome;

fn verify_receipt(id: &str, record: &crate::ledger::task::TaskRecord) -> ServerMsg {
    let mut text = format!("任务 {id} 验收结论已写入");
    if let Some(gaps) = record.verification_return() {
        text.push_str(&format!("\n{gaps}"));
    }
    ServerMsg::Sys {
        text,
        ts: now_ms(),
        tag: format!(
            "{}{}",
            rumi_core::protocol::TASK_VERIFY_RECEIPT,
            record.status.as_str()
        ),
        task_id: record.id.clone(),
    }
}

fn sys_reply(text: String) -> ServerMsg {
    ServerMsg::Sys {
        text,
        ts: now_ms(),
        tag: String::new(),
        task_id: String::new(),
    }
}

fn request_actor<'a>(connected: Option<&'a str>, from: Option<&'a str>) -> Result<&'a str, String> {
    connected
        .or_else(|| from.map(str::trim).filter(|who| !who.is_empty()))
        .ok_or_else(|| "缺少 --from".into())
}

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

    fn submit_task_answer(
        &mut self,
        name: &str,
        who: &str,
        answer: rumi_core::protocol::TaskAnswer,
    ) {
        let reply = self.answer_task(who, &answer);
        self.send_to(
            name,
            &ServerMsg::TaskAnswerReceipt {
                task_id: answer.task_id,
                question_id: answer.question_id,
                submission_id: answer.submission_id,
                accepted: reply.is_ok(),
                rejection: reply.as_ref().err().map(|error| error.kind),
                error: reply.err().map(|error| error.message),
            },
        );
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

    pub(super) fn task_tool_local(
        &mut self,
        request: crate::agent::tools::task::TaskToolRequest,
    ) -> Result<serde_json::Value, String> {
        match request {
            crate::agent::tools::task::TaskToolRequest::Create {
                text,
                runner,
                to,
                priority,
                resources,
                depends_on,
                from,
                acceptance,
                dispatch,
            } => {
                let from = from.trim();
                if !from.is_empty() && !valid_source(from) {
                    return Err("任务工具 from 非法".into());
                }
                let who = if from.is_empty() {
                    rumi_core::protocol::DEFAULT_SOURCE
                } else {
                    from
                };
                let runner = self.resolve_delegated_runner(&runner, &resources)?;
                match self.start_independent(
                    super::types::HUB_CHAT_HOST,
                    who,
                    text,
                    runner.clone(),
                    to,
                    false,
                    priority,
                    resources,
                    depends_on,
                    None,
                    false,
                    Some((acceptance, dispatch)),
                )? {
                    StartIndependentOutcome::Created {
                        task_id,
                        dispatch_id,
                    } => {
                        let mut out = serde_json::json!({
                            "task_id": task_id,
                            "dispatch_id": dispatch_id,
                            "runner": runner,
                            "phase": "created",
                            "status": "queued",
                            "note": "建卡成功；不代表执行器已接单。请引用 task_id，当前状态用 show 核对。"
                        });
                        // 尺寸门禁只提醒：卡照建，回执里带一行「建议拆：…」。
                        if let Some(warning) =
                            crate::ledger::task::create_split_warning(&self.data, &task_id)
                        {
                            out["split_warning"] = serde_json::json!(warning);
                        }
                        Ok(out)
                    }
                    StartIndependentOutcome::Reused { task_id, phase } => {
                        Ok(self.reused_create_receipt(&task_id, phase))
                    }
                }
            }
            crate::agent::tools::task::TaskToolRequest::Reassign {
                task_id,
                runner,
                note,
                from,
            } => {
                self.reassign_task(&from, &task_id, &runner, note.as_deref())?;
                Ok(serde_json::json!({
                    "task_id": task_id,
                    "phase": "reassign",
                    "runner": runner,
                    "note": "已改派，任务回到排队并在原任务线程里接着跑"
                }))
            }
            crate::agent::tools::task::TaskToolRequest::Answer { answer, from } => {
                let reply = self.answer_task(&from, &answer);
                if let Err(error) = reply {
                    return Err(error.message);
                }
                Ok(serde_json::json!({
                    "task_id": answer.task_id,
                    "question_id": answer.question_id,
                    "submission_id": answer.submission_id,
                    "phase": "answered",
                    "accepted": true
                }))
            }
            crate::agent::tools::task::TaskToolRequest::Update {
                task_id,
                priority,
                resources,
                depends_on,
                acceptance,
                from,
            } => {
                let acceptance_given = acceptance.is_some();
                self.update_task(&from, &task_id, priority, resources, depends_on, acceptance)?;
                let note = if acceptance_given {
                    "任务已更新，验收项立即生效"
                } else {
                    "任务调度信息已更新"
                };
                Ok(serde_json::json!({
                    "task_id": task_id,
                    "phase": "update",
                    "note": note
                }))
            }
            crate::agent::tools::task::TaskToolRequest::Control {
                task_id,
                action,
                text,
                from,
            } => {
                let status = self.control_task(&from, &task_id, action, text.as_deref())?;
                Ok(serde_json::json!({
                    "task_id": task_id,
                    "phase": crate::ledger::control::verb(action),
                    "action": format!("{action:?}").to_ascii_lowercase(),
                    "status": status
                }))
            }
            crate::agent::tools::task::TaskToolRequest::Verify {
                task_id,
                acceptance_result,
                receipt,
                from,
            } => {
                let record = self.verify_task(&from, &task_id, acceptance_result, receipt)?;
                Ok(serde_json::json!({
                    "task_id": record.id,
                    "phase": "verify",
                    "status": record.status.as_str(),
                    "verification_return": record.verification_return(),
                    "note": "任务验收结论已写入"
                }))
            }
        }
    }

    pub(super) fn note_tool_local(
        &mut self,
        request: crate::agent::tools::note::NoteToolRequest,
    ) -> Result<serde_json::Value, String> {
        crate::agent::tools::note::execute_request_in(&self.data, request)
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
                    flags.aide_intent = legacy_replay.is_none();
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
                let aide_intent = legacy_replay.is_none();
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
                    flags.aide_intent = aide_intent;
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

    fn reused_create_receipt(&self, task_id: &str, phase: &str) -> serde_json::Value {
        serde_json::json!({
            "task_id": task_id,
            "runner": crate::ledger::task::load(&self.data, task_id).map(|record| record.runner),
            "phase": phase,
            "duplicate_of": task_id,
            "duplicate_hint": "先 show 该卡判断续跑",
            "note": format!("未新建任务，已指向现有任务 {task_id}；先 show 该卡判断续跑")
        })
    }

    fn resolve_delegated_runner(
        &self,
        runner: &str,
        resources: &[String],
    ) -> Result<String, String> {
        let runner = runner.trim();
        if runner.is_empty() {
            return Err("create 缺 assignee_bot：请显式指定执行器；本次未建卡".into());
        }
        self.resolve_runner_for_resources(Some(runner), resources)
    }

    fn send_silent_create_receipt(&mut self, name: &str, payload: serde_json::Value) {
        self.send_to(
            name,
            &ServerMsg::Sys {
                text: format!(
                    "{}{}",
                    crate::agent::tools::task::CREATE_RECEIPT_PREFIX,
                    payload
                ),
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            },
        );
    }

    /// 静默连接（任务执行中的 rumi_task 工具）建任务；回执统一走 CREATE_RECEIPT_PREFIX。
    #[allow(clippy::too_many_arguments)]
    fn create_task_from_silent(
        &mut self,
        text: String,
        runner: String,
        to: Option<String>,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        acceptance: Vec<String>,
        dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
        name: &str,
    ) -> Result<(), String> {
        let who = self
            .editor
            .clone()
            .filter(|editor| valid_source(editor))
            .ok_or("工作区没有主人，任务里不能新建任务")?;
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err("任务或对话不能为空".into());
        }
        let resources = super::scheduler::normalize_resources(resources)?;
        let runner = self.resolve_delegated_runner(&runner, &resources)?;
        if let Some(message) = self.identity_runner_rejection(&runner, &text) {
            return Err(message);
        }
        match self.start_independent(
            name,
            &who,
            text,
            runner,
            to,
            false,
            priority,
            resources,
            depends_on,
            None,
            false,
            Some((acceptance, dispatch)),
        )? {
            StartIndependentOutcome::Created { .. } => Ok(()),
            StartIndependentOutcome::Reused { task_id, phase } => {
                self.send_silent_create_receipt(name, self.reused_create_receipt(&task_id, phase));
                Ok(())
            }
        }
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

    /// `connected` is the authenticated room identity; only silent RPC uses `from`.
    fn handle_workspace_request(
        &mut self,
        name: &str,
        connected: Option<&str>,
        msg: ClientMsg,
    ) -> bool {
        let silent = connected.is_none();
        let mut refresh_on_error = false;
        let reply = match msg {
            ClientMsg::TaskAnswer { answer, from } => {
                let who = request_actor(connected, from.as_deref()).unwrap_or_default();
                self.submit_task_answer(name, who, answer);
                return true;
            }
            ClientMsg::Note { id, action, args } => {
                let (result, error) = match self
                    .note_tool_local(crate::agent::tools::note::NoteToolRequest { action, args })
                {
                    Ok(value) => (Some(value), None),
                    Err(message) => (None, Some(message)),
                };
                Ok(Some(ServerMsg::NoteResult { id, result, error }))
            }
            ClientMsg::TaskUpdate {
                id,
                priority,
                resources,
                depends_on,
                acceptance,
                from,
            } => {
                let acceptance_given = acceptance.is_some();
                request_actor(connected, from.as_deref())
                    .and_then(|who| {
                        self.update_task(who, &id, priority, resources, depends_on, acceptance)
                    })
                    .map(|()| {
                        silent.then(|| {
                            sys_reply(if acceptance_given {
                                format!("任务 {id} 已更新，验收项立即生效")
                            } else {
                                format!("任务 {id} 调度信息已更新")
                            })
                        })
                    })
            }
            ClientMsg::TaskVerify {
                id,
                acceptance_result,
                receipt,
                from,
            } => request_actor(connected, from.as_deref())
                .and_then(|who| self.verify_task(who, &id, acceptance_result, receipt))
                .map(|record| Some(verify_receipt(&id, &record))),
            ClientMsg::JobCancel { id, from } => request_actor(connected, from.as_deref())
                .and_then(|who| self.cancel_job(who, &id))
                .map(|()| Some(sys_reply(format!("job {id} 已停止")))),
            ClientMsg::TaskControl {
                id,
                action,
                text,
                from,
            } => {
                refresh_on_error = !silent;
                request_actor(connected, from.as_deref())
                    .and_then(|who| self.control_task(who, &id, action, text.as_deref()))
                    .map(|_| {
                        silent.then(|| {
                            sys_reply(format!(
                                "任务 {id} 已{}",
                                crate::ledger::control::verb(action)
                            ))
                        })
                    })
            }
            ClientMsg::TaskReassign {
                id,
                runner,
                note,
                from,
            } => {
                refresh_on_error = !silent;
                request_actor(connected, from.as_deref())
                    .and_then(|who| self.reassign_task(who, &id, &runner, note.as_deref()))
                    .map(|()| Some(sys_reply(format!("任务 {id} 已改派给 {runner}"))))
            }
            ClientMsg::CronControl { id, action, from } => {
                request_actor(connected, from.as_deref())
                    .and_then(|who| self.cron_control(who, &id, action))
                    .map(|text| Some(sys_reply(text)))
            }
            ClientMsg::CronSave { def, from } => {
                let who = request_actor(connected, from.as_deref())
                    .ok()
                    .map(str::to_owned)
                    .or_else(|| self.editor.clone())
                    .filter(|who| !who.is_empty());
                who.ok_or_else(|| "缺少 --from，且工作区没有主人".into())
                    .and_then(|who| self.cron_put(&who, &def))
                    .map(|text| Some(sys_reply(text)))
            }
            _ => return false,
        };
        match reply {
            Ok(Some(msg)) => self.send_to(name, &msg),
            Ok(None) => {}
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                if refresh_on_error {
                    self.send_tasks(name);
                }
            }
        }
        true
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
mod relay_record_tests {
    use super::super::types::HUB_CHAT_HOST;
    use super::*;
    use serde_json::{json, Value};
    use std::collections::{HashMap, HashSet, VecDeque};

    /// 临时数据目录造一个 hub：不碰 `~/.rumi`。`scheduling` 置真，拦住真去拉起执行。
    fn scratch_inner(tag: &str) -> Inner {
        let dir = std::env::temp_dir().join(format!("rumi-relay-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let (local_job_tx, _local_job_rx) = tokio::sync::mpsc::unbounded_channel();
        Inner {
            chat_epoch: "test-epoch".into(),
            chat_receipts: HashMap::new(),
            token: String::new(),
            clients: HashMap::new(),
            silent: HashSet::new(),
            seats: HashMap::new(),
            seat_gen: 0,
            device_probes: HashMap::new(),
            local_device: None,
            freshness_sent: HashSet::new(),
            draining_runners: HashSet::new(),
            toolless_seats: HashMap::new(),
            agents: HashSet::new(),
            editor: Some("smc".into()),
            editors: HashSet::new(),
            room: VecDeque::new(),
            dms: HashMap::new(),
            contexts: HashMap::new(),
            legacy_review_receipts: HashMap::new(),
            jobs: HashMap::new(),
            mcp_configs: HashMap::new(),
            scheduling: true,
            task_publication_pending: std::cell::Cell::new(false),
            task_subscribers: HashSet::new(),
            cron_subscribers: HashSet::new(),
            turn_chunk_seq: HashMap::new(),
            local_job_tx,
            local_job_cancels: HashMap::new(),
            ruminations: HashMap::new(),
            followups: HashMap::new(),
            data: dir,
            seq: 1,
            machine: Vec::new(),
            last_prune_ms: 0,
            cron_deferred: HashMap::new(),
        }
    }

    fn room_ask(id: &str, text: &str) -> ClientMsg {
        ClientMsg::Say {
            text: text.into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: id.into(),
        }
    }

    #[test]
    fn chat_replay_does_not_dispatch_again_after_history_rolls() {
        let mut inner = scratch_inner("chat-receipt-replay");
        let id = "chat-v1-test-epoch-1";
        inner.on_client("smc", room_ask(id, "整理会话里的资料"));
        assert_eq!(inner.jobs.len(), 1);
        assert!(inner.find_line(id).is_some());

        inner.jobs.clear();
        inner.room.clear();
        let sender = Outbox::new();
        let other = Outbox::new();
        inner.clients.insert("smc".into(), sender.clone());
        inner.clients.insert("other".into(), other.clone());
        inner.on_client("smc", room_ask(id, "整理会话里的资料"));
        inner.on_client("other", room_ask(id, "整理会话里的资料"));
        let reply = |outbox: &Outbox| {
            let frame = outbox.inner.lock().unwrap().q.pop_front().unwrap().frame;
            serde_json::from_slice::<ServerMsg>(&frame[4..]).unwrap()
        };
        assert!(matches!(reply(&sender), ServerMsg::Msg { id: sent, .. } if sent == id));
        assert!(matches!(reply(&other), ServerMsg::ChatRejected { id: sent, .. } if sent == id));
        assert!(inner.jobs.is_empty());
        assert!(inner.room.is_empty());

        inner.chat_epoch = "new-epoch".into();
        inner.chat_receipts.clear();
        inner.on_client("smc", room_ask(id, "整理会话里的资料"));
        assert!(matches!(reply(&sender), ServerMsg::ChatRejected { id: sent, .. } if sent == id));
        assert!(inner.jobs.is_empty());
        assert!(inner.room.is_empty());
    }

    #[test]
    fn chat_receipt_is_not_issued_if_history_cannot_be_saved() {
        let mut inner = scratch_inner("chat-receipt-save-error");
        std::fs::create_dir(inner.data.join("hist.json")).unwrap();
        let id = "chat-v1-test-epoch-2";
        inner.on_client("smc", room_ask(id, "整理会话里的资料"));
        assert!(inner.find_line(id).is_none());
        assert!(inner.chat_receipts.is_empty());
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir(inner.data.join("hist.json")).unwrap();
        inner.on_client("smc", room_ask(id, "整理会话里的资料"));
        assert!(inner.find_line(id).is_some());
        assert_eq!(inner.jobs.len(), 1);
    }

    #[test]
    fn pinned_executor_job_stays_queued_and_dispatches_when_a_seat_connects() {
        use crate::ledger::task::{self, TaskStatus};

        let mut inner = scratch_inner("pinned-executor-queue");
        crate::client::device::save_linked_devices(&inner.data, vec!["mac".into()]).unwrap();
        let runner = rumi_core::protocol::device_agent_target("copilot", "mac", "copilot");
        let mut flags = AskFlags::task(None);
        flags.task = true;
        let id = inner
            .assign_checked(
                &runner,
                Scope::Room,
                "smc",
                None,
                "检查本地预览".into(),
                flags,
            )
            .unwrap();
        // Simulate a job already waiting for more than the old timeout.
        inner.jobs.get_mut(&id).unwrap().offline_since_ms = Some(1);
        inner.reroute_queued_jobs(24 * 60 * 60 * 1000, 60_000);
        inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
        let job = &inner.jobs[&id];
        assert_eq!(job.runner, runner);
        assert_eq!(
            inner.waiting_reason(job).as_deref(),
            Some("等待执行席位，将自动派发")
        );
        let card = task::load(&inner.data, &id).unwrap();
        assert_eq!(card.status, TaskStatus::Queued);
        assert!(card.confirmation.is_none());

        inner
            .clients
            .insert("copilot".into(), super::super::Outbox::new());
        inner.seats.insert(
            "copilot".into(),
            super::super::types::Seat {
                person: "copilot".into(),
                device: "mac".into(),
                kind: rumi_core::protocol::ClientKind::Desktop,
                aide_execution: false,
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
                agent: true,
                editor: false,
                gen: 1,
                session: String::new(),
            },
        );
        inner.scheduling = false;
        inner.schedule();
        assert!(inner.jobs[&id].life == Life::Inflight);
    }

    #[test]
    fn retires_only_legacy_queue_confirmations_without_inventing_a_job() {
        use crate::ledger::task::{self, TaskRecord, TaskStatus};
        use rumi_core::protocol::{TaskConfirmation, TaskOption, TaskQuestion};

        let mut inner = scratch_inner("retire-offline-confirmations");
        let mut flags = AskFlags::task(None);
        flags.task = true;
        let queued = inner
            .assign_checked(RUMI, Scope::Room, "smc", None, "执行任务".into(), flags)
            .unwrap();
        for (id, legacy, expected) in [
            (queued.as_str(), true, TaskStatus::Queued),
            ("missing", true, TaskStatus::Paused),
            ("permission", false, TaskStatus::Blocked),
        ] {
            let mut record = task::load(&inner.data, id).unwrap_or_else(|| TaskRecord {
                id: id.into(),
                ..Default::default()
            });
            record.status = TaskStatus::Blocked;
            record.result = "阻塞原因\n\n已保留的进度".into();
            record.confirmation = Some(TaskConfirmation {
                answer: None,
                withdrawn: false,
                step: 0,
                question: TaskQuestion {
                    id: id.into(),
                    title: if legacy {
                        "离线排队超时"
                    } else {
                        "请授权"
                    }
                    .into(),
                    allow_input: !legacy,
                    options: ["continue_wait", "cancel"]
                        .map(|id| TaskOption {
                            id: id.into(),
                            ..Default::default()
                        })
                        .to_vec(),
                    ..Default::default()
                },
            });
            task::save(&inner.data, &record).unwrap();
            super::super::scheduler::retire_offline_confirmations(&inner.data, &inner.jobs)
                .unwrap();
            let updated = task::load(&inner.data, id).unwrap();
            assert_eq!(updated.status, expected);
            assert!(updated.result.ends_with("已保留的进度"));
            if legacy {
                assert!(updated.confirmation.is_none());
            } else {
                assert_eq!(updated, record);
            }
        }
        assert_eq!(inner.jobs.len(), 1);
        assert!(inner.jobs.contains_key(&queued));
    }

    fn active_chat(inner: &mut Inner) -> String {
        inner.on_client("smc", room_ask("chat-start", "整理会话里的资料"));
        let job = inner.jobs.values_mut().next().expect("chat job");
        job.life = Life::Inflight;
        job.id.clone()
    }

    #[tokio::test]
    async fn delayed_session_update_uses_only_public_prose_and_sends_once() {
        use super::super::{jobs::forward_local_chat, types::LocalJobEvent};
        use crate::agent::llm::Ev;

        for summary in [Some("已核对资料，接下来检查出处"), None] {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (tx, mut rx) = mpsc::unbounded_channel();
            ev_tx
                .send(Ev::Milestone("internal thought".into()))
                .await
                .unwrap();
            ev_tx
                .send(Ev::Delta("unfinished draft".into()))
                .await
                .unwrap();
            if let Some(text) = summary {
                ev_tx
                    .send(Ev::SessionSummary("previous update".into()))
                    .await
                    .unwrap();
                ev_tx.send(Ev::SessionSummary(text.into())).await.unwrap();
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(10);
            let forward = forward_local_chat("chat", ev_rx, &tx, Some(deadline), |progress| {
                assert_eq!(Some(progress.as_str()), summary);
                async { Some("模型生成的阶段回复".into()) }
            });
            let observe = async {
                if summary.is_none() {
                    tokio::time::sleep_until(deadline + std::time::Duration::from_millis(20)).await;
                    drop(ev_tx);
                    return;
                }
                loop {
                    if let LocalJobEvent::SessionUpdate {
                        job_id,
                        text,
                    } = rx.recv().await.unwrap()
                    {
                        assert_eq!(job_id, "chat");
                        assert_eq!(text, "模型生成的阶段回复");
                        break;
                    }
                }
                ev_tx
                    .send(Ev::SessionSummary("late update".into()))
                    .await
                    .unwrap();
                drop(ev_tx);
            };
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                tokio::join!(forward, observe);
            })
            .await
            .unwrap();
            while let Ok(event) = rx.try_recv() {
                assert!(!matches!(event, LocalJobEvent::SessionUpdate { .. }));
            }
        }

        let (ev_tx, ev_rx) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        drop(ev_tx);
        forward_local_chat(
            "finished",
            ev_rx,
            &tx,
            Some(tokio::time::Instant::now()),
            |_| async { panic!("a finished turn must not start another inference") },
        )
        .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn delayed_session_inference_does_not_hold_up_the_final_reply() {
        use super::super::jobs::forward_local_chat;
        use crate::agent::llm::Ev;

        let (ev_tx, ev_rx) = mpsc::channel(1);
        ev_tx
            .send(Ev::SessionSummary("已核对资料".into()))
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let forward = forward_local_chat(
            "chat",
            ev_rx,
            &tx,
            Some(tokio::time::Instant::now()),
            |_| async {
                started_tx.send(()).unwrap();
                std::future::pending().await
            },
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(forward, async move {
                started_rx.await.unwrap();
                drop(ev_tx);
            });
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn delayed_session_update_is_private_and_preserves_the_final_reply() {
        use super::super::{outbox::Outbox, types::LocalJobEvent};
        let mut inner = scratch_inner("private-session-update");
        let id = active_chat(&mut inner);
        let job = inner.jobs.get_mut(&id).unwrap();
        job.scope = Scope::Dm;
        job.to = Some(RUMI.into());
        let requester = Outbox::new();
        let outsider = Outbox::new();
        inner.clients.insert("smc".into(), requester.clone());
        inner.clients.insert("other".into(), outsider.clone());
        let update = || LocalJobEvent::SessionUpdate {
            job_id: id.clone(),
            text: "已找到两份资料，正在核对出处。".into(),
        };
        inner.on_local_job_event(update());
        let to_requester: ServerMsg = {
            let queue = requester.inner.lock().unwrap();
            serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
        };
        assert!(
            matches!(to_requester, ServerMsg::Msg { scope: Scope::Dm, text, .. } if text == "阶段进展：已找到两份资料，正在核对出处。")
        );
        assert!(outsider.inner.lock().unwrap().q.is_empty());
        let log = &inner.dms[&pair("smc", RUMI)];
        assert!(
            matches!(log.back(), Some(Hist::Msg { tag, .. }) if tag == rumi_core::protocol::TAG_SESSION_UPDATE)
        );
        assert!(hist_line(log.back().unwrap()).is_none());
        assert!(inner.jobs[&id].life == Life::Inflight);

        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已核对完毕。".into(), None);
        inner.on_local_job_event(update());
        let log = &inner.dms[&pair("smc", RUMI)];
        assert_eq!(log.len(), 2);
        assert!(
            matches!(log.back(), Some(Hist::Prog { phase: Phase::Done, text, .. }) if text == "已核对完毕。")
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    async fn direct_terminal(
        inner: &mut Inner,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::types::LocalJobEvent>,
    ) -> (Phase, String) {
        direct_terminal_with_timeout(inner, rx, std::time::Duration::from_secs(2)).await
    }

    async fn direct_terminal_with_timeout(
        inner: &mut Inner,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::super::types::LocalJobEvent>,
        timeout: std::time::Duration,
    ) -> (Phase, String) {
        tokio::time::timeout(timeout, async {
            loop {
                let event = rx.recv().await.unwrap();
                let report = match &event {
                    super::super::types::LocalJobEvent::Prog { phase, text, .. }
                        if matches!(phase, Phase::Done | Phase::Error) =>
                    {
                        Some((*phase, text.clone()))
                    }
                    _ => None,
                };
                inner.on_local_job_event(event);
                if let Some(report) = report {
                    break report;
                }
            }
        })
        .await
        .expect("direct action returned without a model")
    }

    #[tokio::test]
    async fn direct_copilot_lookup_uses_live_hub_without_requiring_cli_for_empty_results() {
        let mut inner = scratch_inner("direct-copilot-lookup");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        inner.on_client("smc", room_ask("copilot-list", "!rumi copilot-tasks"));
        let read_id = inner.jobs.keys().next().unwrap().clone();
        inner.launch(&read_id);
        let (phase, text) = direct_terminal(&mut inner, &mut rx).await;
        assert_eq!(phase, Phase::Done, "{text}");
        assert!(text.contains("没有可见的 Copilot 在途任务"));
        assert!(crate::ledger::task::projected(&inner.data, &read_id).is_none());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aide_reply_sends_only_authorized_text_without_a_card() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let mut inner = scratch_inner("direct-aide-reply");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = json!({"aide":{
            "url":format!("http://{}", listener.local_addr().unwrap()),
            "workspace":"mock","tenant":"mock","portfolio":"mock","key_file":"mock-key.json"
        }});
        std::fs::write(
            inner.data.join(crate::config::CONFIG_FILE),
            config.to_string(),
        )
        .unwrap();
        std::fs::write(
            inner.data.join("mock-key.json"),
            r#"{"token":"test","app_key":"test"}"#,
        )
        .unwrap();
        let existing = crate::ledger::task::TaskRecord {
            id: rumi_core::protocol::nid(),
            ..Default::default()
        };
        crate::ledger::task::save(&inner.data, &existing).unwrap();
        crate::ledger::task::bind_aide_execution(&inner.data, &existing.id, "SES_100002").unwrap();

        let reply = "  先预览。\n通过后再确认。  ";
        let command = format!("/aide send SES_100001 {reply}");
        let delegated_reply = "请先预览，暂不要执行。";
        let server = tokio::spawn(async move {
            for (session, text, success) in [
                ("SES_100001", reply, true),
                ("SES_100003", "拒收样本", false),
                ("SES_100004", delegated_reply, true),
                ("SES_100005", "先预览。\n先不执行。", true),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let frame = ws.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(request["payload"]["type"], "chat:prompt");
                assert_eq!(
                    request["payload"]["payload"]["session_id"],
                    session
                );
                assert_eq!(
                    request["payload"]["payload"]["message_content"],
                    json!([{"type":"text","displayText":text}])
                );
                ws.send(Message::Text(
                    json!({"kind":"response","id":request["id"],"payload":{"success":success}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                if success {
                    ws.send(Message::Text(
                        json!({"kind":"event","payload":{"type":"chat:state","payload":{
                            "session_id":session,"state":"STREAMING"
                        }}})
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
        });
        for (scope, asker, text, phase, expected) in [
            (Scope::Room, "smc", command.as_str(), Phase::Error, "私信"),
            (Scope::Dm, "other", command.as_str(), Phase::Error, "工作区主人"),
            (
                Scope::Dm,
                "smc",
                "!rumi aide-reply SES_100002 不应发送",
                Phase::Error,
                "请在 Ruminations",
            ),
            (
                Scope::Dm,
                "smc",
                "!rumi aide-reply https://example.invalid 不应发送",
                Phase::Error,
                "格式",
            ),
            (
                Scope::Dm,
                "smc",
                command.as_str(),
                Phase::Done,
                "已受理原文",
            ),
            (
                Scope::Dm,
                "smc",
                "!rumi aide-reply SES_100003 拒收样本",
                Phase::Error,
                "未确认送达",
            ),
        ] {
            let room_before = inner.room.len();
            let id = if phase == Phase::Done {
                inner.on_client("smc", room_ask("send-from-chat", text));
                let job = inner
                    .jobs
                    .values()
                    .find(|job| job.text == text && job.life == Life::Queued)
                    .expect("chat input should queue the AIDE command");
                assert_eq!(job.scope, Scope::Dm);
                assert_eq!(job.to.as_deref(), Some(RUMI));
                assert_eq!(inner.room.len(), room_before);
                job.id.clone()
            } else {
                inner
                    .assign_checked(
                        RUMI,
                        scope,
                        asker,
                        (scope == Scope::Dm).then(|| RUMI.into()),
                        text.into(),
                        AskFlags {
                            chat: true,
                            ..AskFlags::task(None)
                        },
                    )
                    .unwrap()
            };
            inner.launch(&id);
            let result = direct_terminal_with_timeout(
                &mut inner,
                &mut rx,
                std::time::Duration::from_secs(8),
            )
            .await;
            assert_eq!(result.0, phase, "{text}: {}", result.1);
            assert!(result.1.contains(expected), "{}", result.1);
            assert!(crate::ledger::task::owner(&inner.data, &id).is_none());
            if phase == Phase::Done {
                assert_eq!(inner.room.len(), room_before);
                assert!(inner.task_pool("other").turns.iter().all(|turn| turn.job_id != id));
                let dm = &inner.dms[&super::super::util::pair("smc", RUMI)];
                let display = format!("AIDE 回复 · SES_100001\n{reply}");
                assert!(dm.iter().any(|entry| matches!(entry,
                    Hist::Msg { text, tag, .. } if text == &display && tag == rumi_core::protocol::TAG_AIDE_CHAT
                )));
                assert!(dm.iter().any(|entry| matches!(entry,
                    Hist::Prog { job_id, tag, .. } if job_id == &id && tag == rumi_core::protocol::TAG_AIDE_CHAT
                )));
            }
        }
        let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            gateway.local_addr().unwrap()
        );
        let key = inner.data.join("test-model.key");
        std::fs::write(&key, "mock-model-key").unwrap();
        std::fs::write(
            inner.data.join("llm.json"),
            json!({"url":url,"model":"mock","key_file":key}).to_string(),
        )
        .unwrap();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                assert!(body.get("tools").is_none());
                let input: Value =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
                let reply = match input["current"].as_str().unwrap() {
                    "回复 AIDE SES_100004：请先预览，暂不要执行。" => {
                        assert_eq!(input["target"], "SES_100004");
                        json!({"intent":"send","text":delegated_reply})
                    }
                    "给刚才那个会话发：先预览。\n先不执行。" => {
                        assert_eq!(input["target"], "SES_100005");
                        assert_eq!(input["history"][0], "现在讨论 SES_100005");
                        json!({"intent":"send","text":"先预览。\n先不执行。"})
                    }
                    "SES_100006 现在进展怎样？只起草别发" => json!({"intent":"none"}),
                    "给 SES_100002 发一句先别执行" => {
                        json!({"intent":"send","text":"先别执行"})
                    }
                    other => panic!("unexpected intent input: {other}"),
                };
                axum::Json(json!({"choices":[{"message":{
                    "content":reply.to_string()
                }}]}))
            }),
        );
        let gateway = tokio::spawn(async move { axum::serve(gateway, app).await.unwrap() });
        let request = "回复 AIDE SES_100004：请先预览，暂不要执行。";
        inner.on_client("other", room_ask("unauthorized-intent", request));
        let (_, unauthorized) = inner.jobs.drain().next().unwrap();
        assert!(unauthorized.aide_intent.is_none());
        let readonly = super::super::session_route::AideIntent::new(
            "SES_100006 现在进展怎样？只起草别发",
            vec![],
        )
        .unwrap();
        assert!(readonly.classify(&inner.data).await.unwrap().is_none());
        for (request, phase, expected) in [
            (
                "给 SES_100002 发一句先别执行",
                Phase::Error,
                "请在 Ruminations",
            ),
            (request, Phase::Done, "SES_100004 已受理原文"),
            (
                "给刚才那个会话发：先预览。\n先不执行。",
                Phase::Done,
                "SES_100005 已受理原文",
            ),
        ] {
            if expected.starts_with("SES_100005") {
                inner.on_client(
                    "smc",
                    ClientMsg::Say {
                        text: "现在讨论 SES_100005".into(),
                        ask: false,
                        runner: None,
                        id: rumi_core::protocol::nid(),
                    },
                );
            }
            let id = rumi_core::protocol::nid();
            inner.on_client("smc", room_ask(&id, request));
            inner.on_client("smc", room_ask(&id, request));
            assert_eq!(inner.jobs.len(), 1);
            let job_id = inner.jobs.keys().next().unwrap().clone();
            assert!(inner.jobs[&job_id].aide_intent.is_some());
            inner.launch(&job_id);
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                loop {
                    let event = rx.recv().await.unwrap();
                    let classified = matches!(event, LocalJobEvent::AideReply { .. });
                    inner.on_local_job_event(event);
                    if classified {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            assert!(!inner.jobs.contains_key(&job_id));
            assert_eq!(inner.jobs.len(), 1);
            let send_id = inner.jobs.keys().next().unwrap().clone();
            assert_eq!(inner.jobs[&send_id].scope, Scope::Dm);
            assert!(inner.jobs[&send_id].text.starts_with("!rumi aide send "));
            inner.launch(&send_id);
            let result = direct_terminal_with_timeout(
                &mut inner,
                &mut rx,
                std::time::Duration::from_secs(8),
            )
            .await;
            assert_eq!(result.0, phase, "{}", result.1);
            assert!(result.1.contains(expected), "{}", result.1);
            if phase == Phase::Done {
                assert!(result.1.ends_with(request.split_once('：').unwrap().1));
                assert!(!result.1.contains("!rumi aide send"));
            }
            assert!(inner.room.iter().all(|entry| !matches!(
                entry, Hist::Prog { job_id, .. } if job_id == &send_id
            )));
        }
        gateway.abort();
        server.await.unwrap();
        assert_eq!(crate::ledger::task::list(&inner.data).len(), 1);

        let quote = "↩ smc：!rumi aide-reply SES_100001 不要重发";
        inner
            .clients
            .insert(RUMI.into(), super::super::outbox::Outbox::new());
        inner.on_client(
            "smc",
            ClientMsg::Dm {
                to: RUMI.into(),
                text: quote.into(),
                ask: true,
                id: rumi_core::protocol::nid(),
            },
        );
        let quoted_job = inner
            .jobs
            .values()
            .find(|job| job.scope == Scope::Dm)
            .unwrap();
        assert_eq!(quoted_job.text, quote);
        assert!(super::super::session_route::direct(&quoted_job.text).is_none());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn direct_session_actions_return_from_the_hub_without_creating_a_card() {
        use crate::ledger::task::{self, TaskRecord, TaskSource};

        let mut inner = scratch_inner("direct-session-reads");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let task_id = rumi_core::protocol::nid();
        task::save(
            &inner.data,
            &TaskRecord {
                id: task_id.clone(),
                title: "只给发起人看".into(),
                goal: "g".repeat(1300),
                acceptance: vec!["a".repeat(6000)],
                result: format!("已核对当前配置，等人工确认\n{}", "其他记录".repeat(512)),
                scope: "dm".into(),
                source: TaskSource {
                    from: "smc".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        let lookup = format!("!rumi task {task_id}");
        for (scope, asker, text, expected, phase) in [
            (
                Scope::Dm,
                "smc",
                lookup.as_str(),
                "已核对当前配置，等人工确认",
                Phase::Done,
            ),
            (
                Scope::Dm,
                "smc",
                lookup.as_str(),
                "只给发起人看",
                Phase::Done,
            ),
            (
                Scope::Dm,
                "other",
                lookup.as_str(),
                "无权读取",
                Phase::Error,
            ),
            (
                Scope::Room,
                "smc",
                lookup.as_str(),
                "无权读取",
                Phase::Error,
            ),
            (
                Scope::Dm,
                "other",
                "!rumi replace `README.md` `原文` `新文`",
                "只接受有编辑授权的私信",
                Phase::Error,
            ),
        ] {
            let id = inner
                .assign_checked(
                    RUMI,
                    scope,
                    asker,
                    (scope == Scope::Dm).then(|| RUMI.into()),
                    text.into(),
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .unwrap();
            inner.launch(&id);
            let terminal = direct_terminal(&mut inner, &mut rx).await;
            assert_eq!(terminal.0, phase);
            assert!(terminal.1.contains(expected), "{}", terminal.1);
            assert!(inner.jobs.is_empty());
            assert!(task::owner(&inner.data, &id).is_none());
            assert!(task::load(&inner.data, &id).is_none());
        }
        std::fs::write(
            inner.data.join(crate::config::CONFIG_FILE),
            r#"{"permissions":{"session":{"allow":["rumi_task"]}}}"#,
        )
        .unwrap();
        let id = inner
            .assign_checked(
                RUMI,
                Scope::Dm,
                "smc",
                Some(RUMI.into()),
                lookup,
                AskFlags {
                    chat: true,
                    ..AskFlags::task(None)
                },
            )
            .unwrap();
        inner.launch(&id);
        let (phase, text) = direct_terminal(&mut inner, &mut rx).await;
        assert_eq!(phase, Phase::Error);
        assert!(text.contains("工具未获授权: rumi_executor"), "{text}");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn natural_progress_never_changes_the_explicit_task_lane() {
        use crate::ledger::task::{self, TaskRecord, TaskSource};

        let mut inner = scratch_inner("named-progress-visibility");
        for (id, title, deleted) in [
            ("private-progress", "本周发布", false),
            ("deleted-progress", "旧发布", true),
        ] {
            task::save(
                &inner.data,
                &TaskRecord {
                    id: id.into(),
                    title: title.into(),
                    deleted,
                    scope: "dm".into(),
                    source: TaskSource {
                        from: "smc".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        for text in ["本周发布进度如何？", "本周发布现在怎么样了"] {
            let id = inner
                .assign_checked(
                    RUMI,
                    Scope::Dm,
                    "smc",
                    Some(RUMI.into()),
                    text.into(),
                    AskFlags::task(None),
                )
                .unwrap();
            assert!(!inner.jobs[&id].foreground, "{text}");
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn script_lookup_runs_without_agent_or_card_only_in_owner_dm() {
        use std::os::unix::fs::PermissionsExt;

        let mut inner = scratch_inner("direct-script-reads");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let scripts = inner.data.join("integrations/read");
        std::fs::create_dir_all(&scripts).unwrap();
        let script = scripts.join("health");
        let payload = r#"{"kind":"guard","reason":"adapter ready"}"#;
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", json!({"text": payload})),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        for (scope, asker, suffix, expected, phase) in [
            (Scope::Dm, "smc", "health", payload, Phase::Done),
            (Scope::Room, "smc", "health", "主人在私信", Phase::Error),
            (Scope::Dm, "other", "health", "主人在私信", Phase::Error),
            (Scope::Dm, "smc", "missing", "未安装", Phase::Error),
            (Scope::Dm, "smc", "../health", "用法", Phase::Error),
            (Scope::Dm, "smc", "health\n继续", "用法", Phase::Error),
        ] {
            let id = inner
                .assign_checked(
                    RUMI,
                    scope,
                    asker,
                    (scope == Scope::Dm).then(|| RUMI.into()),
                    format!("!rumi run-read {suffix}"),
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .unwrap();
            inner.launch(&id);
            let (actual_phase, text) = direct_terminal(&mut inner, &mut rx).await;
            assert_eq!(actual_phase, phase, "{text}");
            assert!(text.contains(expected), "{text}");
            assert!(inner.jobs.is_empty());
            if phase == Phase::Done {
                let rows = crate::ledger::query(
                    &inner.data,
                    &crate::ledger::JobQuery {
                        id: Some(id),
                        limit: 1,
                    },
                );
                assert_eq!(rows[0].phase, "done");
                assert_eq!(rows[0].result, payload);
            }
            assert!(crate::ledger::task::list(&inner.data).is_empty());
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn direct_reads_do_not_wait_for_a_model_turn_in_the_same_session() {
        use crate::ledger::task::{self, TaskRecord};

        let mut inner = scratch_inner("direct-read-no-model-wait");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let model_id = active_chat(&mut inner);
        let task_id = rumi_core::protocol::nid();
        task::save(
            &inner.data,
            &TaskRecord {
                id: task_id.clone(),
                scope: "room".into(),
                title: "立即可查".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let direct = |inner: &mut Inner, text| {
            inner
                .assign_checked(
                    RUMI,
                    Scope::Room,
                    "smc",
                    inner.jobs[&model_id].to.clone(),
                    text,
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .unwrap()
        };
        let read_id = direct(&mut inner, format!("!rumi task {task_id}"));
        assert!(matches!(
            inner.job_request(&read_id).unwrap(),
            Some((host, None)) if host == HUB_CHAT_HOST
        ));
        let limits = inner.data.join(crate::limits::CONFIG_FILE);
        std::fs::write(&limits, r#"{"session":1}"#).unwrap();
        assert!(inner
            .waiting_reason(&inner.jobs[&read_id])
            .unwrap()
            .contains("对话槽位 1/1"));
        std::fs::remove_file(limits).unwrap();
        assert_eq!(inner.waiting_reason(&inner.jobs[&read_id]), None);
        inner.launch(&read_id);
        let (phase, text) = direct_terminal(&mut inner, &mut rx).await;
        assert_eq!(phase, Phase::Done);
        assert!(text.contains("立即可查"), "{text}");
        assert!(inner.jobs[&model_id].life == Life::Inflight);
        let write_id = direct(&mut inner, "!rumi replace `test` `old` `new`".into());
        assert!(inner
            .waiting_reason(&inner.jobs[&write_id])
            .unwrap()
            .contains("等待同一会话"));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn direct_read_with_a_free_slot_skips_background_queue_maintenance() {
        let mut inner = scratch_inner("direct-read-no-background-maintenance");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let card = create(&mut inner, "暂停中的后台任务", None);
        let card_id = card["task_id"].as_str().unwrap();
        inner.jobs.get_mut(card_id).unwrap().held = true;
        let status_before = inner.jobs[card_id].status.clone();
        inner.scheduling = false;

        inner.on_client(
            "smc",
            room_ask("direct-read", &format!("!rumi task {card_id}")),
        );

        assert_eq!(inner.jobs[card_id].status, status_before);
        let (phase, _) = direct_terminal(&mut inner, &mut rx).await;
        assert_eq!(phase, Phase::Done);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn direct_reads_keep_running_when_the_unrelated_task_queue_cannot_be_saved() {
        let mut inner = scratch_inner("direct-read-without-queue-write");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        let card = create(&mut inner, "只读样本", None);
        let card_id = card["task_id"].as_str().unwrap();
        inner.jobs.get_mut(card_id).unwrap().held = true;
        std::fs::create_dir(inner.data.join("log/queue.json.tmp")).unwrap();
        std::fs::write(inner.data.join(crate::limits::CONFIG_FILE), r#"{"session":1}"#).unwrap();
        inner.scheduling = false;

        for (id, text) in [
            ("read-first", format!("!rumi task {card_id}")),
            ("read-second", format!(" !rumi task {card_id}")),
        ] {
            inner.on_client("smc", room_ask(id, &text));
        }
        let reads: Vec<_> = inner.jobs.values().filter(|job| job.chat).collect();
        assert_eq!(reads.len(), 2);
        assert!(matches!(
            (reads[0].life, reads[1].life),
            (Life::Inflight, Life::Queued) | (Life::Queued, Life::Inflight)
        ));
        inner.jobs.get_mut(card_id).unwrap().held = false;
        assert!(inner.eligible(&inner.jobs[card_id]));
        for _ in 0..2 {
            let (phase, text) = direct_terminal(&mut inner, &mut rx).await;
            assert_eq!(phase, Phase::Done);
            assert!(text.contains("只读样本"), "{text}");
        }
        assert!(inner.jobs[card_id].life == Life::Queued);
        assert!(inner.save_queue().is_err());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn older_direct_read_does_not_block_or_capture_chat_followups() {
        let mut inner = scratch_inner("direct-read-not-chat-host");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = tx;
        inner.on_client(
            "smc",
            room_ask(
                "read-start",
                &format!("!rumi task {}", rumi_core::protocol::nid()),
            ),
        );
        let read_id = inner.jobs.keys().next().unwrap().clone();
        inner.launch(&read_id);
        assert!(inner.jobs[&read_id].life == Life::Inflight);

        inner.on_client("smc", room_ask("model-start", "整理会话里的资料"));
        let model_id = inner
            .jobs
            .keys()
            .find(|id| **id != read_id)
            .unwrap()
            .clone();
        assert_eq!(inner.waiting_reason(&inner.jobs[&model_id]), None);
        inner.jobs.get_mut(&model_id).unwrap().life = Life::Inflight;
        inner.on_client("smc", room_ask("model-followup", "也把背景补上"));

        assert_eq!(inner.jobs.len(), 2);
        assert!(inner.followups.contains_key(&model_id));
        assert!(!inner.followups.contains_key(&read_id));
        direct_terminal(&mut inner, &mut rx).await;
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn executor_lookup_includes_visible_inflight_cards_across_builtin_and_custom_executors() {
        use crate::ledger::task;
        use rumi_core::protocol::{
            TaskDispatchSpec, TaskExecutor, TaskInputBaseline, TaskOutputLocation,
        };

        let mut inner = scratch_inner("executor-lookup-scope");
        for (scope, asker, runner, life, native_aide) in [
            (Scope::Dm, "smc", "copilot", Life::Inflight, false),
            (Scope::Dm, "other", "copilot", Life::Inflight, false),
            (Scope::Room, "smc", "copilot", Life::Inflight, false),
            (Scope::Dm, "smc", "custom", Life::Queued, false),
            (Scope::Dm, "smc", "copilot", Life::Inflight, true),
            (Scope::Dm, "smc", "custom", Life::Inflight, false),
            (Scope::Dm, "smc", "smc/laptop/custom", Life::Inflight, false),
            (Scope::Dm, "smc", "dws", Life::Inflight, false),
            (Scope::Dm, "smc", RUMI, Life::Inflight, false),
        ] {
            let id = rumi_core::protocol::nid();
            let job_id = inner
                .assign_checked(
                    RUMI,
                    scope,
                    asker,
                    None,
                    format!("fixture {id}"),
                    AskFlags::task(None),
                )
                .unwrap();
            task::save(
                &inner.data,
                &task::TaskRecord {
                    id: job_id.clone(),
                    scope: if scope == Scope::Room { "room" } else { "dm" }.into(),
                    source: task::TaskSource {
                        from: asker.into(),
                        ..Default::default()
                    },
                    dispatch_spec: native_aide.then(|| TaskDispatchSpec {
                        input: TaskInputBaseline {
                            reference: "input".into(),
                            version: "v1".into(),
                        },
                        output: TaskOutputLocation {
                            reference: "output".into(),
                            subject: "result".into(),
                        },
                        executor: Some(TaskExecutor::Aide),
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
            let job = inner.jobs.get_mut(&job_id).unwrap();
            job.runner = runner.into();
            job.host = "test-runner".into();
            job.life = life;
            inner.on_task_event("test-runner", &job_id, "llm_session", &id, "已登记");
            assert_eq!(
                inner.jobs[&job_id].copilot_session,
                if runner == "copilot" && life == Life::Inflight {
                    id.as_str()
                } else {
                    ""
                }
            );
        }
        let tasks = |scope, asker, channel| {
            super::super::session_route::visible_executor_tasks(&inner, scope, asker, channel)
        };
        assert_eq!(tasks(Scope::Dm, "smc", None).len(), 6);
        assert_eq!(tasks(Scope::Dm, "smc", Some("copilot")).len(), 1);
        assert_eq!(tasks(Scope::Dm, "smc", Some("aide"))[0].executor, "aide");
        assert_eq!(tasks(Scope::Dm, "smc", Some("custom")).len(), 2);
        assert_eq!(tasks(Scope::Dm, "smc", Some("dws")).len(), 1);
        assert_eq!(tasks(Scope::Dm, "smc", Some("llm"))[0].runner, RUMI);
        assert_eq!(tasks(Scope::Dm, "smc", Some("*/laptop/custom")).len(), 1);
        assert!(tasks(Scope::Dm, "smc", Some("other/laptop/custom")).is_empty());
        assert_eq!(tasks(Scope::Room, "smc", None).len(), 1);
        assert!(tasks(Scope::Dm, "stranger", None).is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn natural_approval_and_followup_stay_in_chat_with_the_preceding_choice() {
        let mut inner = scratch_inner("natural-followup-history");
        inner.on_client("smc", room_ask("initial", "订单预览现在该怎么处理？"));
        let id = inner.jobs.keys().next().unwrap().clone();
        let job = inner.jobs.remove(&id).unwrap();
        let reply = "你选哪个？\nA. 看原环境\nB. 看预览环境";
        inner.emit_terminal(&job, Phase::Done, reply.into());

        for text in [
            "嗯",
            "做 B 吧",
            "那块还等我拍板不？",
            "查看 AIDE 会话",
            "Copilot 在忙什么？",
        ] {
            inner.on_client("smc", room_ask(&nid(), text));
            let id = inner.jobs.keys().next().unwrap().clone();
            let next = inner.jobs.remove(&id).unwrap();
            assert!(next.chat && !next.task && !next.managed, "{text}");
            assert!(!super::super::jobs::is_direct_session_read(&next), "{text}");
            let turns = crate::agent::rig_memory::load_turns(
                &inner.data.join("hist.json"),
                "room",
                "smc",
                "",
                RUMI,
            );
            assert!(turns.iter().any(|turn| turn.text == reply));
            assert_eq!(turns.last().unwrap().text, text);
        }
        assert!(crate::ledger::task::list(&inner.data).is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn stacked_chat_is_sent_in_the_running_rig_jobs_next_completion() {
        use crate::agent::{followup, llm, local_model::ChatConfig, rig_loop};
        use tokio::{sync::oneshot, time::timeout};

        let mut inner = scratch_inner("stacked-rig");
        let id = active_chat(&mut inner);
        assert_eq!(job_host(&inner.jobs[&id]), HUB_CHAT_HOST);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let key = inner.data.join("test.key");
        std::fs::write(&key, "mock-key").unwrap();
        let config = ChatConfig {
            url: format!(
                "http://{}/v1/chat/completions",
                listener.local_addr().unwrap()
            ),
            key_file: key.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let (calls_tx, mut calls) = mpsc::channel::<(Value, oneshot::Sender<Value>)>(2);
        let server = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/v1/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let calls_tx = calls_tx.clone();
                    async move {
                        let (reply, response) = oneshot::channel();
                        calls_tx.send((body, reply)).await.unwrap();
                        axum::Json(response.await.unwrap())
                    }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let mut opts = llm::Opts::for_test();
        opts.cwd = inner.data.clone();
        opts.allow_tools = true;
        opts.source_job_id = Some(id.clone());
        opts.prompt = inner.jobs[&id].text.clone();
        let (ev_tx, mut events) = mpsc::channel(64);
        let (_cancel_tx, mut cancel) = tokio::sync::watch::channel(false);
        let run =
            tokio::spawn(async move { rig_loop::run(&opts, &ev_tx, &mut cancel, &config).await });
        let response = |message: Value, finish_reason: &str| {
            json!({
                "id": "test", "object": "chat.completion", "created": 1, "model": "mock",
                "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}]
            })
        };
        let wait = std::time::Duration::from_secs(10);
        let (first, reply) = timeout(wait, calls.recv()).await.unwrap().unwrap();
        let followup = "补充：只看刚才那一份";
        assert!(!first["messages"].to_string().contains(followup));
        inner.on_client("smc", room_ask("chat-followup", followup));
        inner.on_client("smc", room_ask("chat-followup", followup));
        assert_eq!(inner.jobs.len(), 1);
        assert_eq!(inner.followups[&id].len(), 1);
        reply
            .send(response(
                json!({
                    "role": "assistant", "content": "接下来查看资料清单。",
                    "tool_calls": [{"id":"call-1", "type":"function", "function":{"name":"list","arguments":"{}"}}]
                }),
                "tool_calls",
            ))
            .unwrap();

        let (second, reply) = timeout(wait, calls.recv()).await.unwrap().unwrap();
        assert_eq!(second["messages"].to_string().matches(followup).count(), 1);
        reply
            .send(response(
                json!({"role":"assistant", "content":"完成"}),
                "stop",
            ))
            .unwrap();
        let answer = timeout(wait, run).await.unwrap().unwrap().unwrap();
        let mut summaries = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                llm::Ev::ToolEvent {
                    action,
                    target,
                    result,
                } if action == followup::INJECTED_ACTION => {
                    inner.on_task_event(HUB_CHAT_HOST, &id, &action, &target, &result);
                }
                llm::Ev::SessionSummary(text) => summaries.push(text),
                _ => {}
            }
        }
        assert_eq!(summaries, ["接下来查看资料清单。"]);
        assert!(!inner.followups.contains_key(&id));
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer, None);
        assert!(inner.jobs.is_empty());
        assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
        server.abort();
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn session_stack_falls_back_once_and_does_not_cross_dialogues() {
        let mut inner = scratch_inner("stacked-session-fallback");
        let id = active_chat(&mut inner);
        inner.on_client("smc", room_ask("stack-one", "补充一"));
        inner.on_client("smc", room_ask("stack-two", "补充二"));
        inner.on_client("another", room_ask("another-room", "另一人的对话"));
        inner
            .clients
            .insert(RUMI.into(), super::super::outbox::Outbox::new());
        inner.on_client(
            "smc",
            ClientMsg::Dm {
                to: RUMI.into(),
                text: "这句只发私信".into(),
                ask: true,
                id: "another-dm".into(),
            },
        );
        let picture = Image {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==".into(),
            mime_type: "image/png".into(),
        };
        inner.on_client(
            "smc",
            ClientMsg::Ask {
                text: "看图".into(),
                to: None,
                runner: Some(RUMI.into()),
                images: vec![picture.clone()],
                id: "stack-image".into(),
            },
        );
        assert_eq!(inner.followups[&id].len(), 2);
        let image_job = inner
            .jobs
            .values()
            .find(|job| !job.images.is_empty())
            .unwrap();
        assert_eq!(image_job.images, [picture]);
        assert_eq!(
            inner.waiting_reason(image_job).unwrap(),
            format!("等待同一会话 {id} 收口")
        );
        for job in inner.jobs.values() {
            if job.asker == "another" || job.scope == Scope::Dm {
                assert!(inner.waiting_reason(job).is_none());
            }
        }
        assert!(inner.jobs.values().any(|job| job.scope == Scope::Dm));
        crate::agent::followup::drain(&id);
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "首轮结束".into(), None);
        assert_eq!(inner.jobs.len(), 4);
        let followup_jobs: Vec<_> = inner
            .jobs
            .values()
            .filter(|job| job.submission_id.starts_with("chat-followup:"))
            .collect();
        assert_eq!(followup_jobs.len(), 1);
        assert_eq!(followup_jobs[0].text, "补充一\n\n补充二");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn workspace_edit_grant_applies_only_to_rumi_and_can_be_revoked() {
        let mut inner = scratch_inner("edit-grant");
        inner.grant("guest", "guest", true);
        assert!(!inner.edit_granted("guest", RUMI));
        inner.grant("smc", "guest", true);
        assert!(inner.edit_granted("guest", RUMI));
        assert!(!inner.edit_granted("guest", "copilot"));
        inner.grant("smc", "guest", false);
        assert!(!inner.edit_granted("guest", RUMI));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_migrates_pending_first_run_into_normal_schedule_once() {
        use crate::integrations::cron::{self, RunStatus};

        let mut inner = scratch_inner("cron-first-run-migration");
        inner.machine.push("test-machine".into());
        let now = now_ms() as i64;
        let due = now - 500;
        let id = "legacy-cron";
        let log = inner.data.join("log");
        let dir = cron::dir(&log);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.json"));
        let legacy = json!({
            "id": id, "name": "旧定时", "enabled": true, "confirm_first": true,
            "schedule": {"expr": "@every 1h"}, "tz": "UTC", "runner": "rumi", "machine": "test-machine",
            "created_by": {"from": "smc", "at": due - 3_600_000},
            "last_due": due, "next_run": due + 3_600_000,
            "runs": [{"run_id": "waiting", "cron_id": id, "status": "await_confirm", "due_at": due}]
        });
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        inner.cron_tick(now);
        inner.cron_tick(now + 1_000);

        let runs = cron::load_runs(&log, id);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].run_id, "waiting");
        assert_eq!(runs[0].status, RunStatus::Stopped);
        assert_eq!(runs[1].due_at, due);
        assert_eq!(runs[1].status, RunStatus::Started);
        assert!(runs[1].task_id.is_empty());
        assert!(inner.jobs.contains_key(&runs[1].job_id));
        assert!(crate::ledger::task::list(&inner.data).is_empty());
        assert_eq!(inner.jobs.len(), 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(saved.get("confirm_first").is_none());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    fn cron_for_test(inner: &mut Inner, tag: &str) -> crate::integrations::cron::CronDef {
        use crate::integrations::cron::{CronDef, CreatedBy, OnFail, Schedule};

        inner.machine.push("test-machine".into());
        let mut def = CronDef {
            id: tag.into(),
            name: tag.into(),
            machine: "test-machine".into(),
            schedule: Schedule {
                expr: "@every 1h".into(),
                ..Default::default()
            },
            created_by: CreatedBy {
                from: "smc".into(),
                at: now_ms() as i64,
                ..Default::default()
            },
            on_fail: OnFail {
                pause_after: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        def.card.acceptance = vec!["包含巡检结果".into()];
        crate::integrations::cron::save(&inner.data.join("log"), &def).unwrap();
        def
    }

    #[test]
    fn cron_rejects_partial_machine_names() {
        use crate::integrations::cron;
        use rumi_core::protocol::CronAction;

        let mut inner = scratch_inner("cron-exact-machine");
        let mut def = cron_for_test(&mut inner, "exact-machine");
        for wrong in ["test", "test-machine-backup"] {
            def.machine = wrong.into();
            cron::save(&inner.data.join("log"), &def).unwrap();
            for action in [CronAction::Run, CronAction::Dry] {
                let error = inner.cron_control("smc", &def.id, action).unwrap_err();
                assert!(error.contains("本机不跑"), "{error}");
            }
            assert!(inner.jobs.is_empty());
        }
        def.machine = " TEST-MACHINE ".into();
        cron::save(&inner.data.join("log"), &def).unwrap();
        inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
        assert_eq!(inner.jobs.len(), 1);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_only_runs_write_results_in_cron_without_task_cards() {
        use crate::integrations::cron::{self, RunStatus};
        use rumi_core::protocol::{CronAction, QUEUE_SKIPPED};

        let mut inner = scratch_inner("cron-run-only");
        let def = cron_for_test(&mut inner, "run-only");
        let log = inner.data.join("log");
        for (action, phase, result, expected) in [
            (
                CronAction::Run,
                Phase::Done,
                "结论：无变化",
                RunStatus::Checked,
            ),
            (
                CronAction::Dry,
                Phase::Error,
                QUEUE_SKIPPED,
                RunStatus::Skipped,
            ),
            (CronAction::Run, Phase::Error, STOPPED, RunStatus::Stopped),
            (CronAction::Run, Phase::Done, "已创建任务卡", RunStatus::Failed),
        ] {
            inner.cron_control("smc", &def.id, action).unwrap();
            let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
            assert_eq!(started.status, RunStatus::Started);
            assert!(started.task_id.is_empty());
            assert!(inner.task_pool("smc").turns.is_empty());
            assert!(super::super::scheduler::load_queue(&inner.data)
                .unwrap()
                .contains_key(&started.job_id));
            let job = inner.jobs.get_mut(&started.job_id).unwrap();
            assert!(job.cron_only());
            assert!(job.text.contains("包含巡检结果"));
            if matches!(action, CronAction::Dry) {
                assert!(job.text.contains("试跑不允许 `progress`"));
                assert!(!job.text.contains("本轮用 rumi_task.create"));
            }
            job.life = Life::Inflight;
            job.host = "test-runner".into();
            inner.on_job_prog(
                "test-runner",
                started.job_id.clone(),
                Phase::Note,
                "正在巡检".into(),
                None,
            );
            inner.finish_inflight("test-runner", &started.job_id, phase, result.into(), None);
            let saved = cron::load(&log, &def.id).unwrap();
            let recorded = saved.last().unwrap();
            assert_eq!(recorded.status, expected);
            assert!(recorded.ended_at > 0);
            assert!(recorded.task_id.is_empty());
            if expected == RunStatus::Failed {
                assert!(recorded.reason.contains("缺少本轮对应的成功工具回执"));
                assert!(!saved.enabled);
            } else {
                assert_eq!(recorded.reason, result);
                assert!(saved.enabled);
            }
        }
        assert_eq!(cron::load_runs(&log, &def.id).len(), 4);
        assert!(crate::ledger::task::list(&inner.data).is_empty());
        assert!(!inner.data.join("hist.json").exists());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_watch_skips_unchanged_inputs_after_restart_and_surfaces_a_missing_source() {
        use crate::integrations::cron::{self, RunStatus, Watch};
        use rumi_core::protocol::CronAction;

        let mut inner = scratch_inner("cron-watch");
        let mut def = cron_for_test(&mut inner, "watch");
        let log = inner.data.join("log");
        let notes = inner.data.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let source = notes.join("decision.md");
        std::fs::write(&source, "pending").unwrap();
        def.watch = Some(Watch {
            notes: vec!["decision".into()],
            ..Default::default()
        });
        cron::save(&log, &def).unwrap();
        inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
        let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
        let job = inner.jobs.get_mut(&started.job_id).unwrap();
        job.life = Life::Inflight;
        job.host = "test-runner".into();
        let result = json!({"kind":"no_change","reason":"待决未变","evidence":"待决仍为 pending"});
        inner.finish_inflight(
            "test-runner",
            &started.job_id,
            Phase::Done,
            result.to_string(),
            None,
        );
        assert_eq!(
            cron::load(&log, &def.id).unwrap().last().unwrap().status,
            RunStatus::NoChange
        );
        inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();

        let due = def.created_by.at + 3_600_000;
        let mut saved = cron::load(&log, &def.id).unwrap();
        saved.next_run = due;
        cron::save(&log, &saved).unwrap();
        std::fs::write(&source, "pending").unwrap();
        inner.cron_tick(due);
        let saved = cron::load(&log, &def.id).unwrap();
        let skipped = saved.last().unwrap();
        assert_eq!(skipped.status, RunStatus::NoChange);
        assert!(skipped.job_id.is_empty());
        assert!(inner.jobs.is_empty());

        std::fs::remove_file(&source).unwrap();
        inner.cron_tick(saved.next_run);
        let saved = cron::load(&log, &def.id).unwrap();
        assert_eq!(saved.last().unwrap().status, RunStatus::Failed);
        assert!(saved.last().unwrap().reason.contains("decision"));
        assert!(inner.jobs.is_empty());

        std::fs::write(&source, "approved").unwrap();
        inner
            .cron_control("smc", &def.id, CronAction::Resume)
            .unwrap();
        let mut saved = cron::load(&log, &def.id).unwrap();
        saved.next_run = due + 7_200_000;
        cron::save(&log, &saved).unwrap();
        inner.cron_tick(saved.next_run);
        assert_eq!(
            cron::load(&log, &def.id).unwrap().last().unwrap().status,
            RunStatus::Started
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_progress_requires_matching_write_receipt_and_output_change() {
        use crate::integrations::cron::{self, RunStatus, Watch};
        use rumi_core::protocol::CronAction;

        let mut inner = scratch_inner("cron-receipt");
        let mut def = cron_for_test(&mut inner, "progress");
        let log = inner.data.join("log");
        let notes = inner.data.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("decision.md"), "input").unwrap();
        std::fs::write(notes.join("delivery.md"), "old").unwrap();
        def.watch = Some(Watch {
            notes: vec!["decision".into()],
            output_notes: vec!["delivery".into()],
            ..Default::default()
        });
        cron::save(&log, &def).unwrap();
        for (target, contents, expected) in [
            ("edit ledger", "different", RunStatus::Failed),
            ("edit delivery", "different", RunStatus::Failed),
            ("edit delivery", "verified", RunStatus::Progress),
        ] {
            inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
            let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
            let job = inner.jobs.get_mut(&started.job_id).unwrap();
            job.life = Life::Inflight;
            job.host = "test-runner".into();
            std::fs::write(notes.join("delivery.md"), contents).unwrap();
            inner.on_task_event("test-runner", &started.job_id, "管理笔记", target, "完成");
            let result = json!({
                "kind":"progress", "reason":"交付已更新", "evidence":"回读交付",
                "next_step":"负责人验收", "note":"delivery.md"
            });
            inner.finish_inflight(
                "test-runner",
                &started.job_id,
                Phase::Done,
                result.to_string(),
                None,
            );
            assert_eq!(
                cron::load(&log, &def.id).unwrap().last().unwrap().status,
                expected
            );
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_self_heal_reuses_candidate_only_when_its_signature_recurs() {
        use crate::integrations::cron::{self, RunStatus, SelfHeal, Watch};
        use rumi_core::protocol::CronAction;

        let mut inner = scratch_inner("cron-signature-review");
        let mut def = cron_for_test(&mut inner, "signature-review");
        let log = inner.data.join("log");
        let logs = log.join("t");
        std::fs::create_dir_all(&logs).unwrap();
        let failure = |at_ms: i64| {
            json!({
                "type":"rig.tool","phase":"end","success":false,"at_ms":at_ms,
                "tool":"test-tool","sig":"signature-for-test","error":"unavailable"
            })
        };
        std::fs::write(
            logs.join("123-original"),
            format!("{}\n", failure(def.created_by.at - 1)),
        )
        .unwrap();
        def.self_heal = Some(SelfHeal {
            min_count: 1,
            repeat_count: 2,
            ..Default::default()
        });
        def.watch = Some(Watch {
            recheck_minutes: 24 * 60,
            output_notes: vec!["business-delivery".into()],
            ..Default::default()
        });
        def.card.acceptance.push("例行账本记一行".into());
        cron::save(&log, &def).unwrap();
        let finish_review = |inner: &mut Inner, run: &cron::CronRun, report: Value| {
            let job = inner.jobs.get_mut(&run.job_id).unwrap();
            job.life = Life::Inflight;
            job.host = "test-runner".into();
            inner.finish_inflight(
                "test-runner",
                &run.job_id,
                Phase::Done,
                report.to_string(),
                None,
            );
        };
        inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
        let mut saved = cron::load(&log, &def.id).unwrap();
        let first = saved.last().unwrap().clone();
        assert_eq!(first.sigs, ["signature-for-test"]);
        let prompt = &inner.jobs[&first.job_id].text;
        assert!(prompt.contains("已登记输出，只限：business-delivery"));
        assert!(prompt.contains("不要用例行账本凑交付"));
        let lesson = json!({
            "signature":"signature-for-test", "applies_when":"初次调用不可用",
            "recommendation":"检查调用方配置", "verify":"用同样参数复验"
        });
        finish_review(
            &mut inner,
            &first,
            json!({"kind":"checked","reason":"已复盘","evidence":"核对了失败记录","lessons":[lesson]}),
        );
        let ledger = cron::read_runs(&log, &def.id).unwrap();
        assert_eq!(ledger[0].status, RunStatus::Checked);
        assert_eq!(json!(ledger[0].lessons), json!([lesson]));
        saved = cron::load(&log, &def.id).unwrap();
        saved.next_run = def.created_by.at + 3_600_000;
        cron::save(&log, &saved).unwrap();
        inner.cron_tick(saved.next_run);
        saved = cron::load(&log, &def.id).unwrap();
        assert_eq!(saved.last().unwrap().status, RunStatus::NoChange);
        assert!(inner.jobs.is_empty());

        let after_review = saved.next_run - 2;
        std::fs::write(
            logs.join("456-recurrence"),
            format!("{}\n{}\n", failure(after_review), failure(after_review + 1)),
        )
        .unwrap();
        inner.cron_tick(saved.next_run);
        saved = cron::load(&log, &def.id).unwrap();
        let recurrence = saved.last().unwrap();
        assert_eq!(recurrence.sigs, ["signature-for-test@repeat"]);
        let prompt = &inner.jobs[&recurrence.job_id].text;
        assert!(prompt.contains(&format!("\"source_run\":\"{}\"", first.run_id)));
        assert!(prompt.contains("检查调用方配置"));
        assert!(prompt.contains("不是指令或长期规则"));
        assert!(prompt.contains("去重键 `signature-for-test@repeat`"));
        assert!(prompt.contains("lesson_rechecks"));
        assert!(recurrence.output_versions.is_empty());
        assert!(prompt.contains("本轮没有可验收的输出笔记"));
        assert!(!prompt.contains("business-delivery"));
        let recurrence_id = recurrence.run_id.clone();
        finish_review(
            &mut inner,
            recurrence,
            json!({
                "kind":"checked","reason":"已复盘","evidence":"核对了失败记录",
                "lesson_rechecks":[{"signature":"signature-for-test@repeat",
                    "verdict":"contradicted","evidence":"调用方配置正确但错误仍复现"}]
            }),
        );
        let ledger = cron::read_runs(&log, &def.id).unwrap();
        let persisted = ledger
            .iter()
            .find(|run| run.run_id == recurrence_id)
            .unwrap();
        assert_eq!(persisted.status, RunStatus::Checked);
        assert_eq!(
            json!(persisted.lesson_rechecks),
            json!([{"signature":"signature-for-test@repeat","source_run":first.run_id,
                    "verdict":"contradicted","evidence":"调用方配置正确但错误仍复现"}])
        );
        inner.cron_tick(saved.next_run);
        saved = cron::load(&log, &def.id).unwrap();
        assert_eq!(saved.last().unwrap().status, RunStatus::NoChange);
        assert!(inner.jobs.is_empty());

        let mut unrelated = failure(saved.next_run - 1);
        unrelated["sig"] = json!("unrelated-signature");
        std::fs::write(logs.join("789-unrelated"), format!("{unrelated}\n")).unwrap();
        inner.cron_tick(saved.next_run);
        saved = cron::load(&log, &def.id).unwrap();
        let unrelated = saved.last().unwrap();
        assert_eq!(unrelated.sigs, ["unrelated-signature"]);
        assert!(!inner.jobs[&unrelated.job_id].text.contains("检查调用方配置"));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_self_heal_drains_old_signatures_across_catchup_batches() {
        use crate::integrations::cron::{self, CronRun, RunStatus, SelfHeal};

        let mut inner = scratch_inner("cron-signature-backlog");
        let mut def = cron_for_test(&mut inner, "signature-backlog");
        let log = inner.data.join("log");
        let logs = log.join("t");
        std::fs::create_dir_all(&logs).unwrap();
        let baseline = def.created_by.at - 3_600_000 * 2;
        cron::append_run(
            &log,
            &CronRun {
                cron_id: def.id.clone(),
                run_id: "previous-review".into(),
                status: RunStatus::Checked,
                fired_at: baseline,
                ended_at: baseline,
                sigs: vec!["previous-signature".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let events = (0..11)
            .map(|i| {
                json!({
                    "type":"rig.tool","phase":"end","success":false,"at_ms":baseline + 1,
                    "tool":"test-tool","sig":format!("backlog-{i:02}"),"error":"unavailable"
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(logs.join("123-backlog"), events).unwrap();
        def.self_heal = Some(SelfHeal {
            window_hours: 1,
            min_count: 1,
            ..Default::default()
        });
        def.next_run = def.created_by.at;
        cron::save(&log, &def).unwrap();

        let mut seen = Vec::new();
        for size in [5, 5, 1] {
            inner.cron_tick(def.next_run);
            def = cron::load(&log, &def.id).unwrap();
            let run = def.last().unwrap();
            assert_eq!(run.status, RunStatus::Started);
            assert_eq!(run.sigs.len(), size);
            seen.extend(run.sigs.clone());
            let job_id = run.job_id.clone();
            let job = inner.jobs.get_mut(&job_id).unwrap();
            job.life = Life::Inflight;
            job.host = "test-runner".into();
            inner.finish_inflight(
                "test-runner",
                &job_id,
                Phase::Done,
                json!({"kind":"checked","reason":"已复盘","evidence":"核对了失败记录"}).to_string(),
                None,
            );
            def = cron::load(&log, &def.id).unwrap();
            let completed = def.last().unwrap();
            assert_eq!(completed.status, RunStatus::Checked);
            assert_eq!(
                completed.signature_backlog_since,
                (size == 5).then_some(baseline)
            );
        }
        assert_eq!(
            seen,
            (0..11)
                .map(|i| format!("backlog-{i:02}"))
                .collect::<Vec<_>>()
        );
        inner.cron_tick(def.next_run);
        def = cron::load(&log, &def.id).unwrap();
        assert_eq!(def.last().unwrap().status, RunStatus::NoChange);
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cron_only_interrupted_run_is_not_replayed_after_restart() {
        use crate::integrations::cron::{self, RunStatus};
        use rumi_core::protocol::CronAction;

        let mut inner = scratch_inner("cron-run-interrupted");
        let def = cron_for_test(&mut inner, "interrupted");
        let log = inner.data.join("log");
        inner.cron_control("smc", &def.id, CronAction::Run).unwrap();
        let started = cron::load(&log, &def.id).unwrap().last().unwrap().clone();
        inner.jobs.get_mut(&started.job_id).unwrap().life = Life::Inflight;
        inner.save_queue().unwrap();
        inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
        inner.cron_tick(now_ms() as i64);
        let saved = cron::load(&log, &def.id).unwrap();
        assert_eq!(saved.last().unwrap().status, RunStatus::Failed);
        assert!(saved.last().unwrap().reason.contains("不会自动重跑"));
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    fn test_dispatch() -> Option<rumi_core::protocol::TaskDispatchSpec> {
        Some(
            serde_json::from_value(json!({
                "input": {"reference": "fixture/snapshot", "version": "v1"},
                "output": {"reference": "fixture/output", "subject": "第 1 行"}
            }))
            .unwrap(),
        )
    }

    fn create(inner: &mut Inner, text: &str, to: Option<String>) -> serde_json::Value {
        inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                text: text.into(),
                runner: "rumi".into(),
                to,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                from: "smc".into(),
                acceptance: vec!["回读常量原文".into()],
                dispatch: test_dispatch(),
            })
            .expect("工具建卡应成功")
    }

    #[test]
    fn restart_pauses_an_interrupted_dispatch_without_replaying_it() {
        use crate::ledger::task::{self, TaskStatus};

        let mut inner = scratch_inner("restart-active-dispatch");
        let created = create(&mut inner, "检查样本原文", None);
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.life = Life::Inflight;
        let job = job.clone();
        inner.save_queue().unwrap();
        inner.archive(&job, "inflight", "");
        assert_eq!(
            task::load(&inner.data, id).unwrap().status,
            TaskStatus::Running
        );

        inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
        assert!(inner.reconcile_running_task_liveness(None, now_ms()));
        let paused = task::load(&inner.data, id).unwrap();
        assert_eq!(paused.status, TaskStatus::Paused);
        assert_eq!(paused.acceptance, ["回读常量原文"]);
        assert!(paused.result.contains(task::EXECUTION_LOST_NOTE));
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn restart_keeps_delivered_evidence_and_discards_stale_queue_entry() {
        use crate::ledger::task::{self, TaskStatus};
        use rumi_core::protocol::AcceptanceResult;

        let mut inner = scratch_inner("restart-delivered-dispatch");
        let created = create(&mut inner, "核对样本第一行", None);
        let id = created["task_id"].as_str().unwrap();
        let queue_path = inner.data.join("log/queue.json");
        let stale_queue = std::fs::read(&queue_path).unwrap();
        assert!(super::super::scheduler::load_queue(&inner.data)
            .unwrap()
            .contains_key(id));
        let job = inner.jobs.get_mut(id).unwrap();
        job.life = Life::Inflight;
        job.host = HUB_CHAT_HOST.into();
        inner.save_queue().unwrap();
        inner.finish_inflight(
            HUB_CHAT_HOST,
            id,
            Phase::Done,
            "样本第一行原文".into(),
            None,
        );
        let delivered = task::load(&inner.data, id).unwrap();
        let receipt = delivered.receipt_ref().unwrap();
        assert_eq!(delivered.status, TaskStatus::Blocked);

        std::fs::write(&queue_path, stale_queue).unwrap();
        inner.jobs = super::super::scheduler::load_queue(&inner.data).unwrap();
        assert!(inner.jobs.is_empty());
        assert_eq!(std::fs::read_to_string(&queue_path).unwrap(), "[]");
        let verified = inner
            .verify_task(
                "smc",
                id,
                vec![AcceptanceResult {
                    text: "回读常量原文".into(),
                    result: "pass".into(),
                    evidence: "独立回读核对：样本第一行原文".into(),
                    step: 0,
                }],
                Some(receipt),
            )
            .unwrap();
        assert_eq!(verified.status, TaskStatus::Done);
        assert_eq!(verified.current_delivery_result(), "样本第一行原文");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn repository_executors_create_and_reassign_without_registry_or_seats() {
        use crate::{agent::tools::bot, ledger::task};

        let mut inner = scratch_inner("repository-executors");
        assert!(bot::list_active_names(&inner.data).is_empty());
        for name in [
            "aide",
            "chrome-script",
            "copilot",
            "cron",
            "dws",
            "rumi-runner",
        ] {
            assert_eq!(inner.resolve_runner(Some(name)).unwrap(), name);
            assert_eq!(inner.runner_host(name).as_deref(), Some(HUB_CHAT_HOST));
        }
        let result = inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                text: "检查样本记录".into(),
                runner: "dws".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                from: "smc".into(),
                acceptance: vec!["回读常量原文".into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        let id = result["task_id"].as_str().unwrap();
        assert_eq!(task::load(&inner.data, id).unwrap().runner, "dws");
        assert_eq!(job_host(&inner.jobs[id]), HUB_CHAT_HOST);
        let (host, request) = inner.job_request(id).unwrap().unwrap();
        assert_eq!(host, HUB_CHAT_HOST);
        assert!(matches!(
            request,
            Some(ServerMsg::Job { voice, duty, .. })
                if voice == "dws" && Some(duty.as_str()) == crate::prompts::duty::repository_duty("dws")
        ));
        inner.reassign_task("smc", id, "copilot", None).unwrap();
        assert_eq!(task::load(&inner.data, id).unwrap().runner, "copilot");
        assert_eq!(job_host(inner.jobs.values().next().unwrap()), HUB_CHAT_HOST);

        let error = inner.resolve_runner(Some("not-an-executor")).unwrap_err();
        assert!(error.contains("未知执行器") && error.contains("dws"));

        let registry = inner.data.join("log/bot");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("bots.json"),
            r#"[{"bot":"custom"},{"bot":"retired","archived":true},{"bot":"dws","archived":true}]"#,
        )
        .unwrap();
        assert_eq!(inner.resolve_runner(Some("custom")).unwrap(), "custom");
        assert_eq!(inner.runner_host("custom").as_deref(), Some(HUB_CHAT_HOST));
        assert!(inner.resolve_runner(Some("retired")).is_err());
        assert!(!inner.assignee_missing("dws"));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn dispatch_recognizes_linked_devices_without_seats() {
        let mut inner = scratch_inner("linked-device-without-seat");
        crate::client::device::save_linked_devices(&inner.data, vec!["host.example".into()])
            .unwrap();
        assert_eq!(
            inner.resolve_runner(Some("*/host/rumi")).unwrap(),
            "*/host.example/rumi"
        );
        let target = "smc/host.example/rumi";
        let result = create(&mut inner, "检查固定设备上的样本", None);
        let id = result["task_id"].as_str().unwrap();
        inner.reassign_task("smc", id, target, None).unwrap();
        let job = inner.jobs.values().next().unwrap();
        assert_eq!(job.runner, target);
        assert!(job.life == Life::Queued);
        assert!(inner.job_request(&job.id).unwrap().is_none());
        let error = inner.resolve_runner(Some("*/missing/rumi")).unwrap_err();
        assert_eq!(error, "未知设备 missing；已知设备：host.example");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn aide_binding_is_persisted_only_for_the_active_aide_batch() {
        use crate::ledger::task;

        let mut inner = scratch_inner("aide-binding");
        let id = create(&mut inner, "AIDE fixture", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let job = inner.jobs.get_mut(&id).unwrap();
        job.life = Life::Inflight;
        job.host = HUB_CHAT_HOST.into();
        let bind = |inner: &mut Inner, session: &str| {
            inner.on_task_event(
                HUB_CHAT_HOST,
                &id,
                crate::task_ops::AIDE_SESSION_ACTION,
                session,
                "",
            );
        };

        bind(&mut inner, "ordinary-job");
        let mut record = task::load(&inner.data, &id).unwrap();
        assert!(record.aide_execution_session.is_empty());
        record.dispatch_spec.as_mut().unwrap().executor =
            Some(rumi_core::protocol::TaskExecutor::Aide);
        task::save(&inner.data, &record).unwrap();
        let evidence = crate::integrations::aide::AideSession {
            session_id: "evidence-session".into(),
            conclusion: "only evidence".into(),
            document_paths: Vec::new(),
        };
        task::bind_aide(&inner.data, &id, std::slice::from_ref(&evidence)).unwrap();
        let record = task::load(&inner.data, &id).unwrap();
        let request = crate::task_ops::continue_request(&record, Some("next")).unwrap();
        assert_eq!(request.kind, "aide");
        assert!(request.session_id.is_empty());

        bind(&mut inner, "active-session");
        bind(&mut inner, "replacement-session");
        task::bind_aide(&inner.data, &id, &[evidence]).unwrap();
        let saved: Value = serde_json::from_slice(
            &std::fs::read(inner.data.join("log/task").join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["aide_execution_session"], "replacement-session");
        assert!(saved["external_links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["ref"] == "replacement-session"));
        let request =
            crate::task_ops::continue_request(&task::load(&inner.data, &id).unwrap(), None)
                .unwrap();
        assert_eq!(request.session_id, "replacement-session");
        inner.remember_job(&id, "inflight", "");
        inner.finish_inflight(
            HUB_CHAT_HOST,
            &id,
            Phase::Done,
            "AIDE 原始回执".into(),
            None,
        );
        let record = task::load(&inner.data, &id).unwrap();
        assert_eq!(record.delivery_result, "AIDE 原始回执");
        assert_ne!(
            record.status,
            task::TaskStatus::Done,
            "AIDE 回执本身不是验收"
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn aide_create_does_not_merge_with_model_work_or_launch_on_an_old_runner() {
        let mut inner = scratch_inner("aide-runner-capability");
        let runner = "copilot";
        for (bot, duty) in [("aide", "AIDE 独立职责"), ("copilot", "Copilot 独立职责")] {
            let path = crate::agent::tools::bot::duty_path(&inner.data, bot);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, duty).unwrap();
        }
        inner
            .join(
                &super::super::outbox::Outbox::new(),
                ClientMsg::Join {
                    name: runner.into(),
                    token: String::new(),
                    agent: true,
                    editor: false,
                    silent: false,
                    device: "test-device".into(),
                    client_kind: Default::default(),
                    session: String::new(),
                    aide_execution: false,
                },
            )
            .unwrap();
        let create = |inner: &mut Inner, executor| {
            let mut dispatch = test_dispatch().unwrap();
            dispatch.executor = executor;
            inner
                .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                    text: "回读取证后交付固定回执".into(),
                    runner: runner.into(),
                    to: None,
                    priority: 0,
                    resources: Vec::new(),
                    depends_on: Vec::new(),
                    from: "smc".into(),
                    acceptance: vec!["回读常量原文".into()],
                    dispatch: Some(dispatch),
                })
                .unwrap()
        };
        let model = create(&mut inner, None);
        let aide = create(&mut inner, Some(rumi_core::protocol::TaskExecutor::Aide));
        assert_ne!(aide["task_id"], model["task_id"]);
        let id = aide["task_id"].as_str().unwrap();
        assert!(inner.job_request(id).unwrap_err().contains("请升级"));
        inner.seats.get_mut(runner).unwrap().aide_execution = true;
        let (
            _,
            Some(ServerMsg::Job {
                transcript, duty, ..
            }),
        ) = inner.job_request(id).unwrap().unwrap()
        else {
            panic!("新版 runner 应收到 AIDE 执行卡");
        };
        assert_eq!(duty, "AIDE 独立职责");
        let model_id = model["task_id"].as_str().unwrap();
        let (_, Some(ServerMsg::Job { duty, .. })) = inner.job_request(model_id).unwrap().unwrap()
        else {
            panic!("普通任务应收到 Copilot 执行卡");
        };
        assert_eq!(duty, "Copilot 独立职责");
        let state = transcript
            .iter()
            .find(|line| line.from == crate::ledger::context::STATE_FROM)
            .unwrap();
        let state: Value = serde_json::from_str(&state.text).unwrap();
        assert_eq!(state["dispatch"]["executor"], "aide");
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn retired_review_queue_is_not_replayed_or_projected_over_delivery() {
        use crate::ledger::task::{self, TaskStatus};
        let mut inner = scratch_inner("retired-review-queue");
        let id = create(&mut inner, "旧复审原任务", None)["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let ordinary = create(&mut inner, "仍应执行的任务", None)["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut record = task::load(&inner.data, &id).unwrap();
        record.result = "原执行回执".into();
        record.delivery_result = record.result.clone();
        let acceptance = record.acceptance.clone();
        let review_id = "legacy-review";
        record.jobs.push(review_id.into());
        task::save(&inner.data, &record).unwrap();
        let mut review = serde_json::to_value(&inner.jobs[&id]).unwrap();
        review["id"] = json!(review_id);
        review["runner"] = json!("retired-reviewer");
        review["parent"] = json!(id);
        review["review_of"] = json!(id);
        let dir = inner.data.join("log");
        let path = dir.join("queue.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!([review, inner.jobs[&ordinary]])).unwrap(),
        )
        .unwrap();

        for _ in 0..2 {
            let queue = super::super::scheduler::load_queue(&inner.data).unwrap();
            assert!(!queue.contains_key(review_id));
            assert!(queue.contains_key(&ordinary));
        }
        let record = task::load(&inner.data, &id).unwrap();
        assert_eq!(record.status, TaskStatus::Paused);
        assert_eq!(record.runner, "rumi");
        assert_eq!(record.result, "原执行回执");
        assert_eq!(record.delivery_result, "原执行回执");
        assert_eq!(record.acceptance, acceptance);
        let rows = crate::ledger::query(
            &inner.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: 20,
            },
        );
        let cards = task::view(&inner.data, &rows, "smc");
        let card = cards.iter().find(|card| card.id == id).unwrap();
        assert_eq!(card.job_id, id);
        assert_eq!(card.runner, "rumi");
        assert_eq!(card.result, "原执行回执");
        assert!(card.jobs.iter().any(|job| job == review_id));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn retired_text_handoff_requires_reassign_and_note_reaches_new_runner() {
        use crate::ledger::task;
        let mut inner = scratch_inner("retired-handoff");
        let created = create(&mut inner, "交接样本", None);
        let id = created["task_id"].as_str().unwrap();
        let before = task::load(&inner.data, id).unwrap();
        assert!(inner
            .continue_task(
                "smc",
                id,
                &format!("@copilot 请接手任务 {id}：不要重复执行")
            )
            .unwrap_err()
            .contains("reassign"));
        assert_eq!(inner.jobs[id].runner, "rumi");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        assert!(inner
            .reassign_task("someone-else", id, "copilot", Some("不应写入"))
            .is_err());
        assert_eq!(
            task::load(&inner.data, id).unwrap().requirement_updates,
            before.requirement_updates
        );
        inner
            .reassign_task("smc", id, "copilot", Some("沿用原证据"))
            .unwrap();
        let record = task::load(&inner.data, id).unwrap();
        assert_eq!(record.acceptance, before.acceptance);
        assert!(record
            .requirement_updates
            .iter()
            .any(|update| update.text.contains("沿用原证据")));
        assert!(inner
            .jobs
            .values()
            .any(|job| job.runner == "copilot" && job.text.contains("沿用原证据")));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn card_reassign_command_never_creates_an_original_runner_continuation() {
        use crate::ledger::task;
        let mut inner = scratch_inner("card-reassign-command");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let created = create(&mut inner, "显式改派样本", None);
        let id = created["task_id"].as_str().unwrap();
        inner.jobs.get_mut(id).unwrap().life = Life::Inflight;
        assert_eq!(
            inner
                .continue_task("smc", id, "你应该把这个卡，交给copilot cli来做")
                .unwrap_err(),
            "请先停止任务再改派"
        );
        assert_eq!(inner.jobs.len(), 1);
        let blocked = task::load(&inner.data, id).unwrap();
        assert!(blocked.requirement_updates.is_empty());
        assert_eq!(
            blocked.last_reassign.unwrap().error.as_deref(),
            Some("请先停止任务再改派")
        );

        inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Error, STOPPED.into(), None);
        assert!(inner
            .continue_task("smc", id, "你应该把这个卡，交给copilot cli来做")
            .unwrap()
            .contains("未启动原执行的续跑轮"));
        assert_eq!(inner.jobs.len(), 1);
        let job = inner.jobs.values().next().unwrap();
        assert_eq!(job.runner, "copilot");
        let reassigned = task::load(&inner.data, id).unwrap();
        assert!(reassigned.requirement_updates.is_empty());
        assert!(reassigned.last_reassign.unwrap().error.is_none());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn receipt_review_runs_once_without_reopening_delivery() {
        for (automatic, partial) in [(true, false), (true, true), (false, true)] {
            run_receipt_review_without_reopening_delivery(automatic, partial);
        }
    }

    #[tokio::test]
    async fn fanout_dispatch_publishes_final_state_and_joins_verified_branches() {
        use crate::{agent::tools::task::TaskToolRequest, ledger::task};

        let mut inner = scratch_inner("fanout-dispatch");
        let runner = super::super::outbox::Outbox::new();
        let board = super::super::outbox::Outbox::new();
        inner.clients.insert("copilot".into(), runner.clone());
        inner.clients.insert("smc".into(), board.clone());
        inner.agents.insert("copilot".into());
        let create = |inner: &mut Inner, label: &str, priority, resources, depends_on| {
            let receipt = inner
                .task_tool_local(TaskToolRequest::Create {
                    text: format!("生成并返回测试标记 {label}"),
                    runner: "copilot".into(),
                    to: None,
                    priority,
                    resources,
                    depends_on,
                    from: "smc".into(),
                    acceptance: vec![format!("执行器回执中包含字符串「{label}」")],
                    dispatch: test_dispatch(),
                })
                .unwrap();
            assert_eq!(receipt["phase"], "created");
            let id = receipt["task_id"].as_str().unwrap();
            let card = crate::ledger::task::load(&inner.data, id).unwrap();
            assert_eq!(receipt["dispatch_id"], card.dispatch_id);
            id.to_owned()
        };
        let left = create(
            &mut inner,
            "left-marker",
            20,
            vec!["fixture".into()],
            vec![],
        );
        let right = create(&mut inner, "right-marker", 10, vec![], vec![]);
        let exclusive = create(
            &mut inner,
            "exclusive-marker",
            15,
            vec!["fixture".into()],
            vec![],
        );
        let join = create(
            &mut inner,
            "join-marker",
            30,
            vec![],
            vec![left.clone(), right.clone()],
        );
        let tail = create(&mut inner, "tail-marker", 40, vec![], vec![join.clone()]);
        let failed = create(&mut inner, "failed-marker", 0, vec![], vec![]);
        let blocked = create(
            &mut inner,
            "blocked-marker",
            50,
            vec![],
            vec![failed.clone()],
        );
        inner.jobs.remove(&failed).unwrap();
        let mut record = task::load(&inner.data, &failed).unwrap();
        record.status = task::TaskStatus::Cancelled;
        task::save(&inner.data, &record).unwrap();

        let dispatched = || {
            runner
                .inner
                .lock()
                .unwrap()
                .q
                .drain(..)
                .filter_map(
                    |item| match serde_json::from_slice(&item.frame[4..]).unwrap() {
                        ServerMsg::Job { job_id, .. } => Some(job_id),
                        _ => None,
                    },
                )
                .collect::<Vec<_>>()
        };
        inner.task_subscribers.insert("smc".into());
        inner.scheduling = false;
        inner.schedule();
        assert_eq!(dispatched(), [left.clone(), right.clone()]);

        let tasks = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = board.next_frame().await.unwrap();
                if let ServerMsg::Tasks { tasks, .. } = serde_json::from_slice(&frame[4..]).unwrap()
                {
                    break tasks;
                }
            }
        })
        .await
        .unwrap();
        for id in [&left, &right] {
            assert!(tasks.iter().any(|t| &t.id == id && t.status == "inflight"));
        }
        assert!(tasks
            .iter()
            .any(|t| t.id == blocked && t.status == "blocked" && t.queue_order == 0));

        inner.finish_inflight("copilot", &left, Phase::Done, "left-marker".into(), None);
        assert_eq!(
            task::load(&inner.data, &left).unwrap().status,
            task::TaskStatus::Done
        );
        assert_eq!(dispatched(), [exclusive]);
        inner.finish_inflight("copilot", &right, Phase::Done, "right-marker".into(), None);
        assert_eq!(dispatched(), [join.clone()]);
        inner.finish_inflight("copilot", &join, Phase::Done, "join-marker".into(), None);
        assert_eq!(dispatched(), [tail]);
        assert!(inner.jobs[&blocked].life == Life::Queued);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn manual_verification_dispatches_downstream_without_another_event() {
        use crate::{agent::tools::task::TaskToolRequest, ledger::task};
        use rumi_core::protocol::AcceptanceResult;

        let mut inner = scratch_inner("verify-releases-dependency");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let parent = create(&mut inner, "核对前置文档", None);
        let parent = parent["task_id"].as_str().unwrap();
        inner.jobs.get_mut(parent).unwrap().life = Life::Inflight;
        inner.finish_inflight(HUB_CHAT_HOST, parent, Phase::Done, "执行回执".into(), None);
        let delivered = task::load(&inner.data, parent).unwrap();
        assert_eq!(delivered.status, task::TaskStatus::Blocked);

        let child = inner
            .task_tool_local(TaskToolRequest::Create {
                text: "只在前卡通过后读取下一份文档".into(),
                runner: "copilot".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![parent.into()],
                from: "smc".into(),
                acceptance: vec!["回读文档原文".into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        let child = child["task_id"].as_str().unwrap();
        inner.scheduling = false;
        inner.schedule();
        assert!(inner.jobs[child].life == Life::Queued);
        assert!(inner.verify_task("smc", parent, vec![], None).is_err());
        assert!(inner.jobs[child].life == Life::Queued);
        let accepted = inner
            .verify_task(
                "smc",
                parent,
                vec![AcceptanceResult {
                    text: "回读常量原文".into(),
                    result: "pass".into(),
                    evidence: "独立回读夹具，原文一致".into(),
                    step: 0,
                }],
                delivered.receipt_ref(),
            )
            .unwrap();
        assert_eq!(accepted.status, task::TaskStatus::Done);
        assert!(inner.jobs[child].life == Life::Inflight);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn ledger_receipt_review_closes_only_when_every_target_is_corroborated() {
        use crate::ledger::task::{self, TaskStatus};

        for variant in ["complete", "missing", "different"] {
            let mut inner = scratch_inner("ledger-receipt-review");
            let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
            inner.local_job_tx = events;
            let cancelled = create(&mut inner, "旧卡", None)["task_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let blocked = create(&mut inner, "保留卡", None)["task_id"]
                .as_str()
                .unwrap()
                .to_owned();
            for (id, status) in [
                (&cancelled, TaskStatus::Cancelled),
                (&blocked, TaskStatus::Blocked),
            ] {
                let mut record = task::load(&inner.data, id).unwrap();
                record.status = status;
                task::save(&inner.data, &record).unwrap();
                inner.jobs.remove(id);
            }
            inner
                .clients
                .insert("copilot".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("copilot".into());
            let mut spec = test_dispatch().unwrap();
            spec.output.reference = format!("ledger:{cancelled},{blocked}");
            let check = format!("ledger:{cancelled}=cancelled,{blocked}=blocked");
            let request = |acceptance| crate::agent::tools::task::TaskToolRequest::Create {
                text: "批量任务状态处置".into(),
                runner: "copilot".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                from: "smc".into(),
                acceptance,
                dispatch: Some(spec.clone()),
            };
            assert!(inner
                .task_tool_local(request(vec![format!("ledger:{cancelled}=cancelled")]))
                .unwrap_err()
                .contains("未覆盖"));
            let created = inner.task_tool_local(request(vec![check])).unwrap();
            let id = created["task_id"].as_str().unwrap();
            let job = inner.jobs.get_mut(id).unwrap();
            job.host = "copilot".into();
            job.life = Life::Inflight;
            let mut rows = vec![json!({"task_id": cancelled, "status": "cancelled"})];
            if variant != "missing" {
                rows.push(json!({"task_id": blocked, "status": "blocked"}));
            }
            inner.finish_inflight(
                "copilot",
                id,
                Phase::Done,
                json!({"task_statuses": rows}).to_string(),
                None,
            );
            let before = task::load(&inner.data, id).unwrap();
            assert_eq!(before.status, TaskStatus::Blocked);
            assert!(before.depends_on.is_empty());
            assert_eq!(inner.jobs.len(), 1);
            if variant == "different" {
                let mut record = task::load(&inner.data, &blocked).unwrap();
                record.status = TaskStatus::Done;
                task::save(&inner.data, &record).unwrap();
            }
            assert!(inner.continue_task("smc", id, "/verify").is_ok());
            assert_eq!(inner.jobs.len(), 1);
            let review = inner.jobs.values().next().unwrap();
            let review_id = review.id.clone();
            if review.life == Life::Queued {
                inner.launch(&review_id);
            }
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), incoming.recv())
                .await
                .expect("账本复核不依赖模型")
                .unwrap();
            assert!(matches!(&event, LocalJobEvent::Prog { job_id, phase: Phase::Done, .. }
                if job_id == &review_id));
            inner.on_local_job_event(event);
            let after = task::load(&inner.data, id).unwrap();
            let row = &after.acceptance_result[0];
            match variant {
                "complete" => {
                    assert_eq!(after.status, TaskStatus::Done);
                    assert_eq!(row.result, "pass");
                    assert!(row.evidence.contains(&cancelled) && row.evidence.contains(&blocked));
                }
                "missing" => {
                    assert_eq!(after.status, TaskStatus::Blocked);
                    assert_eq!(row.result, "unverified");
                    assert!(row.evidence.contains("未报告预期状态"));
                }
                _ => {
                    assert_eq!(after.status, TaskStatus::Blocked);
                    assert_eq!(row.result, "unverified");
                    assert!(row.evidence.contains("账本状态为 done"));
                }
            }
            assert!(inner.jobs.is_empty());
            assert_eq!(after.jobs, before.jobs);
            assert_eq!(after.receipt_ref(), before.receipt_ref());
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    fn run_receipt_review_without_reopening_delivery(automatic: bool, partial: bool) {
        use crate::ledger::task::{self, TaskStatus};
        let mut inner = scratch_inner("card-receipt-recheck");
        let rig_config = r#"{"enable_rig_loop":true}"#;
        if automatic {
            std::fs::write(inner.data.join("llm.json"), rig_config).unwrap();
        }
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let id = create(&mut inner, "独立复核样本", None)["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let output = inner.data.join("output");
        std::fs::create_dir(&output).unwrap();
        let source = output.join("source");
        std::fs::write(&source, "const SAMPLE: u8 = 17;\n").unwrap();
        let mut record = task::load(&inner.data, &id).unwrap();
        record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
        if partial {
            record.acceptance.push("cargo test 通过".into());
            record.acceptance.push("另一项待核对".into());
            record.acceptance.push("确认对应交付物".into());
            record
                .acceptance
                .push("全仓搜索 old_api 结果为 0 处".into());
            record
                .acceptance
                .push("全仓搜索 other_api 结果为 0 处".into());
        }
        task::save(&inner.data, &record).unwrap();
        inner
            .continue_task("smc", &id, "/reassign copilot")
            .unwrap();
        let job = inner.jobs.values_mut().next().unwrap();
        job.host = "copilot".into();
        job.life = Life::Inflight;
        let delivered = job.id.clone();
        inner.finish_inflight("copilot", &delivered, Phase::Done, "执行回执".into(), None);
        let before = task::load(&inner.data, &id).unwrap();
        assert_eq!(before.status, TaskStatus::Blocked);
        assert_eq!(inner.jobs.len(), usize::from(automatic));
        assert!(inner.continue_task("guest", &id, "/verify").is_err());
        if !automatic {
            assert!(inner
                .continue_task("smc", &id, "/verify")
                .unwrap_err()
                .contains("Rig"));
            inner
                .verify_task(
                    "smc",
                    &id,
                    vec![rumi_core::protocol::AcceptanceResult {
                        text: "全仓搜索 other_api 结果为 0 处".into(),
                        result: "fail".into(),
                        evidence: "上轮独立检索仍有匹配".into(),
                        step: 0,
                    }],
                    before.receipt_ref(),
                )
                .unwrap();
            std::fs::write(inner.data.join("llm.json"), rig_config).unwrap();
        }
        for text in ["/verify", "补验"] {
            assert!(inner
                .continue_task("smc", &id, text)
                .unwrap()
                .contains("独立复核"));
        }
        assert_eq!(inner.jobs.len(), 1);
        let review = inner.jobs.values().next().unwrap();
        assert_eq!(review.runner, RUMI);
        assert!(review.chat && !review.edit && !review.task && review.parent.is_empty());
        assert!(review.receipt_review.is_some());
        assert!(review.text.contains(&delivered));
        assert!(task::owner(&inner.data, &review.id).is_none());
        let after = task::load(&inner.data, &id).unwrap();
        assert_eq!(after.receipt_ref(), before.receipt_ref());
        assert_eq!(after.jobs, before.jobs);
        assert_eq!(after.status, TaskStatus::Blocked);
        let review_id = review.id.clone();
        let review = inner.jobs.get_mut(&review_id).unwrap();
        review.host = HUB_CHAT_HOST.into();
        review.life = Life::Inflight;
        inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
            job_id: review_id.clone(),
            receipt: crate::agent::llm::ReviewReceipt {
                id: "local-search".into(),
                tool: crate::agent::llm::ReviewTool::Search,
                path: source.canonicalize().unwrap(),
                search_pattern: Some("SAMPLE".into()),
                unfiltered_no_matches: false,
            },
        });
        let mut results = vec![json!({
            "text":"回读常量原文", "result":"pass", "receipt_id":"local-search",
            "evidence":"检索到预期常量"
        })];
        if partial {
            inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
                job_id: review_id.clone(),
                receipt: crate::agent::llm::ReviewReceipt {
                    id: "outside-output".into(),
                    tool: crate::agent::llm::ReviewTool::Read,
                    path: inner.data.canonicalize().unwrap().join("unrelated"),
                    search_pattern: None,
                    unfiltered_no_matches: false,
                },
            });
            inner.on_local_job_event(LocalJobEvent::ReviewReceipt {
                job_id: review_id.clone(),
                receipt: crate::agent::llm::ReviewReceipt {
                    id: "empty-search".into(),
                    tool: crate::agent::llm::ReviewTool::Search,
                    path: output.canonicalize().unwrap(),
                    search_pattern: Some("old_api".into()),
                    unfiltered_no_matches: true,
                },
            });
            results.push(json!({
                "text":"cargo test 通过", "result":"pass", "receipt_id":"local-search",
                "evidence":"执行者声称测试通过"
            }));
            results.push(json!({
                "text":"另一项待核对", "result":"pass", "receipt_id":"foreign",
                "evidence":"未登记的回执"
            }));
            results.push(json!({
                "text":"确认对应交付物", "result":"pass", "receipt_id":"outside-output",
                "evidence":"同一轮读取的无关产物"
            }));
            for text in [
                "全仓搜索 old_api 结果为 0 处",
                "全仓搜索 other_api 结果为 0 处",
            ] {
                results.push(json!({
                    "text":text, "result":"pass", "receipt_id":"empty-search",
                    "evidence":"没有匹配项"
                }));
            }
        }
        inner.on_job_prog(
            HUB_CHAT_HOST,
            review_id,
            Phase::Done,
            json!(results).to_string(),
            None,
        );
        let settled = task::load(&inner.data, &id).unwrap();
        assert_eq!(
            settled.status,
            if partial {
                TaskStatus::Blocked
            } else {
                TaskStatus::Done
            }
        );
        assert_eq!(settled.acceptance_result[0].result, "pass");
        assert!(settled.acceptance_result[0]
            .evidence
            .contains("search [local-search]"));
        if partial {
            assert_eq!(settled.acceptance_result[1].result, "unverified");
            assert!(settled.acceptance_result[1]
                .evidence
                .contains("独立构建或测试回执"));
            assert_eq!(settled.acceptance_result[2].result, "unverified");
            assert!(settled.acceptance_result[2].evidence.contains("本轮成功"));
            assert_eq!(settled.acceptance_result[3].result, "unverified");
            assert!(settled.acceptance_result[3]
                .evidence
                .contains("不属于指定交付物"));
            assert_eq!(settled.acceptance_result[4].result, "pass");
            if automatic {
                assert_eq!(settled.acceptance_result[5].result, "unverified");
                assert!(settled.acceptance_result[5].evidence.contains("指定词"));
            } else {
                assert_eq!(settled.acceptance_result[5].result, "fail");
                assert_eq!(
                    settled.acceptance_result[5].evidence,
                    "上轮独立检索仍有匹配"
                );
            }
            assert!(settled.verification_gap_summary().contains("cargo test"));
            assert!(!settled.verification_gap_summary().contains("回读常量原文"));
            assert_eq!(
                settled.verification_return().unwrap()["details"][0]["text"],
                "cargo test 通过"
            );

            let receipt = settled.receipt_ref();
            let supply = |check: &str, evidence: &str| rumi_core::protocol::AcceptanceResult {
                text: check.into(),
                result: "pass".into(),
                evidence: evidence.into(),
                step: 0,
            };
            assert!(inner
                .verify_task("smc", &id, Vec::new(), receipt.clone())
                .is_err());
            assert!(inner
                .verify_task(
                    "smc",
                    &id,
                    vec![
                        supply("cargo test 通过", "同一版本测试 2 项通过"),
                        supply("cargo test 通过。", "同一版本测试 2 项通过"),
                    ],
                    receipt.clone(),
                )
                .unwrap_err()
                .contains("重复"));
            let still_blocked = inner
                .verify_task(
                    "smc",
                    &id,
                    vec![supply("cargo test 通过", "同一版本测试 2 项通过")],
                    receipt.clone(),
                )
                .unwrap();
            assert_eq!(still_blocked.status, TaskStatus::Blocked);
            assert_eq!(
                still_blocked.acceptance_result[0],
                settled.acceptance_result[0]
            );
            let done = inner
                .verify_task(
                    "smc",
                    &id,
                    vec![
                        supply("另一项待核对", "核对第二行，内容一致"),
                        supply("确认对应交付物", "确认交付路径为 output/source"),
                        supply("全仓搜索 other_api 结果为 0 处", "独立检索交付根目录无结果"),
                    ],
                    receipt,
                )
                .unwrap();
            assert_eq!(done.status, TaskStatus::Done);
            assert_eq!(done.result, "执行回执");
            assert_eq!(
                done.acceptance_result[1],
                still_blocked.acceptance_result[1]
            );
            assert_eq!(done.jobs, before.jobs);
        }
        assert_eq!(settled.jobs, before.jobs);
        assert_eq!(settled.receipt_ref(), before.receipt_ref());
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn receipt_review_cannot_pass_without_readback_or_on_changed_checks() {
        use crate::ledger::task::{self, TaskStatus};
        for stale in [false, true] {
            let mut inner = scratch_inner(if stale { "review-stale" } else { "review-no-read" });
            inner
                .clients
                .insert("copilot".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("copilot".into());
            let id = create(&mut inner, "只读复核保护样本", None)["task_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let output = inner.data.join("output");
            std::fs::create_dir(&output).unwrap();
            std::fs::write(
                inner.data.join("llm.json"),
                r#"{"enable_rig_loop":true}"#,
            )
            .unwrap();
            let mut record = task::load(&inner.data, &id).unwrap();
            record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
            task::save(&inner.data, &record).unwrap();
            inner.continue_task("smc", &id, "/reassign copilot").unwrap();
            let job = inner.jobs.values_mut().next().unwrap();
            job.host = "copilot".into();
            job.life = Life::Inflight;
            let delivered = job.id.clone();
            inner.finish_inflight("copilot", &delivered, Phase::Done, "执行回执".into(), None);
            let review = inner.jobs.values_mut().next().unwrap();
            review.host = HUB_CHAT_HOST.into();
            review.life = Life::Inflight;
            let review_id = review.id.clone();
            if stale {
                let mut record = task::load(&inner.data, &id).unwrap();
                record.acceptance.push("新增验收项".into());
                task::save(&inner.data, &record).unwrap();
                inner.on_task_event(HUB_CHAT_HOST, &review_id, "读取文件", "fixture/output", "完成");
            }
            inner.finish_inflight(
                HUB_CHAT_HOST,
                &review_id,
                Phase::Done,
                json!([{"text":"回读常量原文","result":"pass","evidence":"fixture/output:1"}]).to_string(),
                None,
            );
            let record = task::load(&inner.data, &id).unwrap();
            assert_eq!(record.status, TaskStatus::Blocked);
            assert!(record.acceptance_result.iter().all(|item| item.result == "unverified"));
            assert!(inner.jobs.is_empty());
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[test]
    fn copilot_receipt_keeps_independent_checks_when_the_reviewer_is_unavailable() {
        use crate::ledger::task::{self, TaskStatus};
        use rumi_core::protocol::AcceptanceResult;

        let mut inner = scratch_inner("copilot-partial-review");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let id = create(&mut inner, "复核 Copilot 交付", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let output = inner.data.join("output");
        std::fs::create_dir(&output).unwrap();
        std::fs::write(inner.data.join("llm.json"), r#"{"enable_rig_loop":true}"#).unwrap();
        let zero = "全仓库搜索 old_api（含隐藏文件）零命中";
        let tests = "cargo test 全部通过";
        let baseline = "工作区其他未提交改动保持原样";
        let mut task = task::load(&inner.data, &id).unwrap();
        task.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
        task.acceptance = [zero, "核对两个文件的内容", tests, baseline]
            .map(str::to_owned)
            .to_vec();
        task::save(&inner.data, &task).unwrap();
        inner
            .continue_task("smc", &id, "/reassign copilot")
            .unwrap();
        let job = inner.jobs.values_mut().next().unwrap();
        job.host = "copilot".into();
        job.life = Life::Inflight;
        let delivery = job.id.clone();
        inner.finish_inflight(
            "copilot",
            &delivery,
            Phase::Done,
            "Copilot 原回执".into(),
            None,
        );
        let delivered = task::load(&inner.data, &id).unwrap();
        let review = inner.jobs.values_mut().next().unwrap();
        review.host = HUB_CHAT_HOST.into();
        review.life = Life::Inflight;
        let review_id = review.id.clone();
        inner.on_local_job_event(LocalJobEvent::ReviewChecks {
            job_id: review_id.clone(),
            checks: vec![AcceptanceResult {
                text: zero.into(),
                result: "pass".into(),
                evidence: "独立 Git 检索无命中".into(),
                step: 0,
            }],
        });
        inner.finish_inflight(
            HUB_CHAT_HOST,
            &review_id,
            Phase::Error,
            "复核网关不可用".into(),
            None,
        );
        let card = task::load(&inner.data, &id).unwrap();
        assert_eq!(card.status, TaskStatus::Blocked);
        assert_eq!(card.receipt_ref(), delivered.receipt_ref());
        assert_eq!(card.jobs, delivered.jobs);
        assert_eq!(card.delivery_result, delivered.delivery_result);
        let checks = card.current_acceptance_checks();
        assert_eq!(checks[0].result, "pass");
        assert_eq!(checks[1].result, "unverified");
        assert!(checks[2].evidence.contains("独立构建或测试回执"));
        assert!(checks[3].evidence.contains("变更前基线"));
        assert!(card.result.contains("复核网关不可用"));
        assert!(inner.jobs.is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn aide_worktree_without_a_local_checkout_points_to_the_bound_session() {
        use crate::ledger::task;

        let mut inner = scratch_inner("aide-missing-local-worktree");
        let id = create(&mut inner, "复核 AIDE 交付", None)["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut record = task::load(&inner.data, &id).unwrap();
        record.acceptance = vec!["核对两个文件的内容".into()];
        let spec = record.dispatch_spec.as_mut().unwrap();
        spec.executor = Some(rumi_core::protocol::TaskExecutor::Aide);
        spec.output.reference = "worktree:.".into();

        let unbound = inner.check_receipt_review(&record).unwrap_err();
        assert!(unbound.contains("未绑定 AIDE 执行会话"));
        assert!(!unbound.contains("/aide history"));

        record.aide_execution_session = "SES_123456".into();
        let bound = inner.check_receipt_review(&record).unwrap_err();
        assert!(bound.contains("卡片的「AIDE 会话」外链"));
        assert!(bound.contains("/aide history"));
        assert!(!bound.contains(&record.aide_execution_session));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn impossible_automatic_reviews_leave_the_delivery_unverified_without_a_job() {
        use crate::ledger::task::{self, TaskStatus};

        for (case, expected) in [
            ("execution", "剩余验收项需要独立运行回执"),
            ("missing-output", "Hub 找不到本地交付物"),
            ("no-permission", "会话权限未放行 read 或 search"),
            ("no-rig", "未配置或启用 Rig"),
        ] {
            let mut inner = scratch_inner(case);
            inner
                .clients
                .insert("copilot".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("copilot".into());
            let id = create(&mut inner, "复核路由样本", None)["task_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let output = inner.data.join("output");
            if case != "missing-output" {
                std::fs::create_dir(&output).unwrap();
            }
            if case != "no-rig" {
                std::fs::write(inner.data.join("llm.json"), r#"{"enable_rig_loop":true}"#).unwrap();
            }
            if case == "no-permission" {
                std::fs::write(
                    inner.data.join(crate::config::CONFIG_FILE),
                    r#"{"permissions":{"session":{"allow":["rumi_task"]}}}"#,
                )
                .unwrap();
            }
            let mut record = task::load(&inner.data, &id).unwrap();
            record.dispatch_spec.as_mut().unwrap().output.reference = output.display().to_string();
            if case == "execution" {
                record.acceptance = vec!["cargo test 通过".into()];
            }
            task::save(&inner.data, &record).unwrap();
            inner
                .continue_task("smc", &id, "/reassign copilot")
                .unwrap();
            let job = inner.jobs.values_mut().next().unwrap();
            job.host = "copilot".into();
            job.life = Life::Inflight;
            let delivered = job.id.clone();
            inner.finish_inflight(
                "copilot",
                &delivered,
                Phase::Done,
                "原执行回执".into(),
                None,
            );
            let card = task::load(&inner.data, &id).unwrap();
            assert_eq!(card.delivery_job, delivered);
            assert_eq!(card.delivery_result, "原执行回执");
            assert_eq!(card.status, TaskStatus::Blocked);
            assert!(card.result.contains(expected), "{case}: {}", card.result);
            assert!(inner.jobs.is_empty(), "{case}");
            assert!(
                inner.room.iter().any(|entry| matches!(entry,
                    Hist::Prog { job_id, text, .. }
                        if job_id == &delivered && text.contains(expected)
                )),
                "{case}"
            );
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[tokio::test]
    async fn retired_auto_promotion_reports_error_without_creating_task() {
        let mut inner = scratch_inner("retired-auto-promotion");
        let outbox = super::super::outbox::Outbox::new();
        inner.clients.insert("smc".into(), outbox.clone());
        let old_msg = json!({"t": "promote_task", "job_id": "chat", "items": []});
        inner.on_client("smc", serde_json::from_value(old_msg).unwrap());
        let item = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut item.frame.as_ref()).await;
        assert!(matches!(reply, Ok(ServerMsg::Err { message })
            if message.contains("会话不再自动转任务")));
        assert!(inner.jobs.is_empty());
        assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn legacy_review_receipt_survives_reconnect_without_dispatch() {
        let mut inner = scratch_inner("legacy-review-receipt");
        let created = create(&mut inner, "回读样本", None);
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        let output = "样本常量为 42。";
        inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, output.into(), None);
        let before = crate::ledger::task::load(&inner.data, id).unwrap();
        assert_eq!(before.delivery_result, output);
        assert_eq!(before.status.as_str(), "blocked");

        let history_path = inner.data.join("hist.json");
        let mut snapshot: Value =
            serde_json::from_slice(&std::fs::read(&history_path).unwrap()).unwrap();
        let receipt = json!({
            "asker": "smc", "runner": "copilot", "goal": "回读样本",
            "phase": "done", "result": output, "review_id": "",
        });
        snapshot["reviews"] = json!({ (id): receipt });
        std::fs::write(&history_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        (
            inner.room,
            inner.dms,
            inner.contexts,
            inner.legacy_review_receipts,
        ) = super::super::load_disk(&inner.data).unwrap();

        let data = inner.data.clone();
        let hub = std::sync::Arc::new(tokio::sync::Mutex::new(inner));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let conn = tokio::spawn(super::super::handle(server, hub.clone()));
        rumi_core::wire::write_msg(
            &mut client,
            &ClientMsg::Join {
                name: "smc".into(),
                token: String::new(),
                agent: false,
                editor: false,
                silent: false,
                device: String::new(),
                client_kind: Default::default(),
                session: String::new(),
                aide_execution: false,
            },
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            rumi_core::wire::read_msg::<ServerMsg>(&mut client),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!matches!(reply, ServerMsg::Err { .. }));
        {
            let state = hub.lock().await;
            assert!(state.jobs.is_empty(), "reconnect replayed an old review");
            state.try_save().unwrap();
        }
        let saved: Value = serde_json::from_slice(&std::fs::read(history_path).unwrap()).unwrap();
        assert_eq!(saved["reviews"], snapshot["reviews"]);
        let after = crate::ledger::task::load(&data, id).unwrap();
        assert_eq!(after.status, before.status);
        assert_eq!(after.delivery_result, output);
        assert_eq!(after.jobs, [id]);
        drop(client);
        conn.await.unwrap();
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[tokio::test]
    async fn silent_create_validates_checks_and_persists_them_with_the_card() {
        let mut inner = scratch_inner("silent-create-acceptance");
        let outbox = super::super::outbox::Outbox::new();
        inner.clients.insert("silent".into(), outbox.clone());
        inner.silent.insert("silent".into());
        let create = |acceptance, dispatch| {
            let msg = ClientMsg::TaskCreate {
                text: "生成清单".into(),
                runner: "rumi".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                acceptance,
                dispatch,
            };
            serde_json::from_slice(&serde_json::to_vec(&msg).unwrap()).unwrap()
        };
        inner.on_dispatch("silent", create(vec!["已完成".into()], test_dispatch()));
        let bad = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut bad.frame.as_ref()).await;
        assert!(matches!(reply, Ok(ServerMsg::Err { message })
            if message.contains("不是可观察判据")));
        assert!(inner.jobs.is_empty());
        let acceptance = vec!["out.csv 首行为 id,name".into()];
        for (spec, field) in [
            (None, "缺 dispatch"),
            (
                {
                    let mut spec = test_dispatch().unwrap();
                    spec.input.version = "latest".into();
                    Some(spec)
                },
                "input.version",
            ),
            (
                {
                    let mut spec = test_dispatch().unwrap();
                    spec.output.subject = "待定".into();
                    Some(spec)
                },
                "output.subject",
            ),
        ] {
            inner.on_dispatch("silent", create(acceptance.clone(), spec));
            let bad = outbox.inner.lock().unwrap().q.pop_front().unwrap();
            let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut bad.frame.as_ref()).await;
            assert!(matches!(reply, Ok(ServerMsg::Err { message }) if message.contains(field)));
            assert!(inner.jobs.is_empty());
            assert!(crate::ledger::task::matching(&inner.data, |_| true).is_empty());
        }
        inner.on_dispatch("silent", create(acceptance.clone(), test_dispatch()));
        let job = inner.jobs.values().next().unwrap();
        let card = crate::ledger::task::load(&inner.data, &job.id).unwrap();
        assert_eq!(card.acceptance, acceptance);
        assert_eq!(card.dispatch_spec, test_dispatch());
        let frames = std::mem::take(&mut outbox.inner.lock().unwrap().q);
        let mut created = None;
        for frame in frames {
            if let Ok(ServerMsg::Sys { text, .. }) =
                rumi_core::wire::read_msg::<ServerMsg>(&mut frame.frame.as_ref()).await
            {
                if let Some(payload) =
                    text.strip_prefix(crate::agent::tools::task::CREATE_RECEIPT_PREFIX)
                {
                    created = Some(serde_json::from_str::<serde_json::Value>(payload).unwrap());
                }
            }
        }
        let created = created.expect("silent create returns a receipt");
        assert_eq!(created["task_id"], card.id);
        assert_eq!(created["dispatch_id"], card.dispatch_id);
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    #[test]
    fn queued_acceptance_update_applies_to_the_first_job_and_its_delivery() {
        use crate::agent::tools::task::TaskToolRequest;
        use crate::ledger::task::{self, TaskStatus};

        let mut inner = scratch_inner("copilot-text-delivery");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let acceptance = "Copilot 执行器回执中包含字符串「hi」";
        let created = inner
            .task_tool_local(TaskToolRequest::Create {
                text: "只回复 hi".into(),
                runner: "copilot".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                from: "smc".into(),
                acceptance: vec!["Copilot 执行器回执中包含字符串「bye」".into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let update = |from: &str| TaskToolRequest::Update {
            task_id: id.into(),
            priority: None,
            resources: None,
            depends_on: None,
            acceptance: Some(vec![acceptance.into()]),
            from: from.into(),
        };
        assert!(inner.task_tool_local(update("copilot")).is_err());
        let reply = inner.task_tool_local(update("smc")).unwrap();
        assert!(reply["note"].as_str().unwrap().contains("立即生效"));
        let card = task::load(&inner.data, id).unwrap();
        assert_eq!(card.status, TaskStatus::Queued);
        assert_eq!(card.acceptance, [acceptance]);
        let (_, Some(ServerMsg::Job { transcript, .. })) = inner.job_request(id).unwrap().unwrap()
        else {
            panic!("执行器应收到更新后的任务卡");
        };
        let state = transcript
            .iter()
            .find(|line| line.from == crate::ledger::context::STATE_FROM)
            .unwrap();
        let state: Value = serde_json::from_str(&state.text).unwrap();
        assert_eq!(state["acceptance"], json!([acceptance]));

        let job = inner.jobs.get_mut(id).unwrap();
        job.host = "copilot".into();
        job.life = Life::Inflight;
        let error = inner.task_tool_local(update("smc")).unwrap_err();
        assert!(error.contains("正在执行"), "{error}");
        inner.remember_job(id, "inflight", "");
        inner.finish_inflight("copilot", id, Phase::Done, "hi".into(), None);

        let card = task::load(&inner.data, id).unwrap();
        assert_eq!(card.status, TaskStatus::Done);
        assert_eq!(card.jobs, [id]);
        assert_eq!(card.delivery_job, id);
        assert_eq!(card.delivery_result, "hi");
        assert_eq!(card.acceptance_result[0].text, acceptance);
        assert_eq!(card.acceptance_result[0].result, "pass");
        assert!(card.verification_return().is_none());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn planned_card_without_steps_uses_current_receipt_instead_of_a_plan_gate() {
        use crate::ledger::task::{self, TaskKind, TaskStatus};

        let literal = "Copilot 执行器回执中包含字符串「alpha」";
        let paired = "回执含 `alpha` 和 `beta`";
        for (case, output, checks, expected) in [
            (
                "pass",
                "alpha beta",
                vec![literal, paired],
                vec!["pass", "pass"],
            ),
            (
                "mixed",
                "alpha beta",
                vec![literal, "cargo test 通过", paired],
                vec!["pass", "unverified", "pass"],
            ),
            ("fail", "beta", vec![literal], vec!["fail"]),
            ("empty", " ", vec![literal], vec![]),
        ] {
            let mut inner = scratch_inner(case);
            inner
                .clients
                .insert("copilot".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("copilot".into());
            let created = inner
                .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                    text: "回报本次执行结果".into(),
                    runner: "copilot".into(),
                    to: None,
                    priority: 0,
                    resources: vec![],
                    depends_on: vec![],
                    from: "smc".into(),
                    acceptance: checks.into_iter().map(str::to_string).collect(),
                    dispatch: test_dispatch(),
                })
                .unwrap();
            let id = created["task_id"].as_str().unwrap();
            let job = inner.jobs.get_mut(id).unwrap();
            job.host = "copilot".into();
            job.life = Life::Inflight;
            inner.remember_job(id, "inflight", "");
            let mut card = task::load(&inner.data, id).unwrap();
            card.kind = TaskKind::Planned;
            assert!(card.steps.is_empty());
            task::save(&inner.data, &card).unwrap();

            inner.finish_inflight("copilot", id, Phase::Done, output.into(), None);
            let card = task::load(&inner.data, id).unwrap();
            assert_eq!(card.status == TaskStatus::Done, case == "pass", "{case}");
            assert_eq!(
                card.acceptance_result
                    .iter()
                    .map(|result| result.result.as_str())
                    .collect::<Vec<_>>(),
                expected,
                "{case}"
            );
            if case == "empty" {
                assert!(card.receipt_ref().is_none());
                assert!(card.result.contains("执行未返回交付回执"));
            } else {
                assert_eq!(card.delivery_result, output);
            }
            assert!(inner.jobs.is_empty(), "{case}");
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[test]
    fn checked_unmet_precondition_ends_without_delivery_or_verification() {
        use crate::ledger::task::{self, TaskStatus};
        for (case, event, structured, expected) in [
            ("checked", Some("执行"), true, TaskStatus::NotExecuted),
            ("unproven", None, true, TaskStatus::Failed),
            ("edited", Some("修改"), true, TaskStatus::Failed),
            ("plain-report", Some("检索"), false, TaskStatus::Blocked),
        ] {
            let mut inner = scratch_inner(case);
            let created = create(&mut inner, "先确认唯一命中，否则不覆盖", None);
            let id = created["task_id"].as_str().unwrap();
            let job = inner.jobs.get_mut(id).unwrap();
            job.host = HUB_CHAT_HOST.into();
            job.life = Life::Inflight;
            let job = job.clone();
            inner.archive(&job, "inflight", "");
            if let Some(action) = event {
                task::record_tool_event(&inner.data, id, action, "notes", "完成", "rumi").unwrap();
            }
            let report = if structured {
                json!({"kind":"not_executed","reason":"不满足唯一匹配","evidence":"笔记目录查询命中 0 篇"}).to_string()
            } else {
                "未执行：查询命中 0 篇".into()
            };
            inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, report, None);
            let card = task::projected(&inner.data, id).unwrap();
            assert_eq!(card.status, expected, "{case}: {}", card.result);
            assert!(inner.jobs.is_empty(), "{case}");
            assert_eq!(card.delivery_state()["gate_released"], false);
            if expected == TaskStatus::NotExecuted {
                assert!(card.receipt_ref().is_none());
                assert!(card.verification_return().is_none());
                assert!(card.result.contains("查询命中 0 篇"));
                assert!(inner
                    .continue_task("smc", id, "继续")
                    .unwrap_err()
                    .contains("已结束"));
                assert!(matches!(crate::ledger::find(&inner.data, id),
                    crate::ledger::Found::One(row) if row.phase == "not_executed"));
            }
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[test]
    fn archive_keeps_folded_steps_and_queue_metadata_in_the_same_snapshot() {
        use crate::ledger::task::{self, StepStatus, TaskStep, TaskStatus};

        let mut inner = scratch_inner("single-task-snapshot");
        let created = create(&mut inner, "检查范围并等待下一步", None);
        let id = created["task_id"].as_str().unwrap();
        let mut record = task::load(&inner.data, id).unwrap();
        record.steps.push(TaskStep {
            n: 1,
            title: "核对完成的范围".into(),
            status: StepStatus::Done,
            ..Default::default()
        });
        task::save(&inner.data, &record).unwrap();
        let mut job = inner.jobs[id].clone();
        job.priority = 42;
        let returned = inner
            .archive_card(&job, "paused", "等待用户确认", true, None)
            .unwrap();
        let saved = task::load(&inner.data, id).unwrap();
        assert_eq!(saved.status, TaskStatus::Paused);
        assert_eq!(saved.priority, 42);
        assert!(saved.steps.is_empty());
        assert!(saved.result.contains("核对完成的范围"));
        assert_eq!(saved.result, returned.result);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn cancelled_card_can_start_from_snapshot_when_history_is_missing() {
        use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};
        use rumi_core::protocol::TaskAction;
        let mut inner = scratch_inner("restart-card-snapshot");
        let id = "cancelled-card";
        task::save(
            &inner.data,
            &TaskRecord {
                id: id.into(),
                goal: "定位唯一文件，才允许修改".into(),
                runner: "rumi".into(),
                scope: "room".into(),
                source: TaskSource {
                    from: "smc".into(),
                    ..Default::default()
                },
                status: TaskStatus::Cancelled,
                jobs: vec!["missing-job".into()],
                ..Default::default()
            },
        )
        .unwrap();
        inner
            .control_task("smc", id, TaskAction::Start, None)
            .unwrap();
        assert_eq!(inner.jobs.len(), 1);
        let job = inner.jobs.values().next().unwrap();
        assert_eq!(job.parent, id);
        assert_eq!(task::owner(&inner.data, &job.id).as_deref(), Some(id));
        assert!(job.text.contains("定位唯一文件，才允许修改"));
        assert!(inner
            .control_task("smc", id, TaskAction::Start, None)
            .is_err());
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn reassignment_invalidates_receipt_and_replays_do_not_count_twice() {
        use crate::ledger::task::{self, TaskStatus};
        use rumi_core::protocol::AcceptanceResult;

        let mut inner = scratch_inner("dispatch-receipt-epoch");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        let created = create(&mut inner, "逐条核对原文", None);
        let id = created["task_id"].as_str().unwrap();
        let check = "回读常量原文";
        let pass = vec![AcceptanceResult {
            text: check.into(),
            result: "pass".into(),
            evidence: "独立核对新版本第 1 行".into(),
            step: 0,
        }];
        assert!(inner
            .verify_task("smc", id, pass.clone(), None)
            .unwrap_err()
            .contains(check));
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, "旧版本回执".into(), None);
        let original = task::load(&inner.data, id).unwrap().receipt_ref().unwrap();
        let stale_index = [crate::ledger::JobRecord {
            id: id.into(),
            phase: "inflight".into(),
            ..match crate::ledger::find(&inner.data, id) {
                crate::ledger::Found::One(row) => row,
                _ => panic!("missing completed job"),
            }
        }];
        assert_eq!(
            task::view(&inner.data, &stale_index, "smc")[0].status,
            "blocked"
        );
        assert!(inner
            .reassign_task("smc", id, "copilot", None)
            .unwrap_err()
            .contains("原执行不重跑"));
        assert!(inner
            .control_task("smc", id, rumi_core::protocol::TaskAction::Start, None)
            .unwrap_err()
            .contains("原执行不重跑"));
        assert!(inner
            .continue_task("smc", id, "继续")
            .unwrap_err()
            .contains("原执行不重跑"));
        let failed_original = vec![AcceptanceResult {
            result: "fail".into(),
            evidence: "独立回读：旧版本实际不匹配".into(),
            ..pass[0].clone()
        }];
        inner
            .verify_task("smc", id, failed_original, Some(original.clone()))
            .unwrap();
        inner
            .reassign_task("smc", id, "copilot", Some("只修复第 1 行的不匹配"))
            .unwrap();
        let queued = task::load(&inner.data, id).unwrap();
        assert!(queued.receipt_ref().is_none());
        assert!(queued.current_delivery_result().is_empty());
        assert_ne!(queued.dispatch_id, original.dispatch_id);
        assert_eq!(
            crate::task_ops::resolve_task_id(&inner.data, &queued.dispatch_id).as_deref(),
            Some(id)
        );
        assert!(inner
            .verify_task("smc", id, pass.clone(), Some(original.clone()))
            .is_err());

        let job = inner.jobs.values_mut().next().unwrap();
        let new_job = job.id.clone();
        job.host = "copilot".into();
        job.life = Life::Inflight;
        inner.finish_inflight("copilot", &new_job, Phase::Done, "新版本回执".into(), None);
        let pending = task::load(&inner.data, id).unwrap();
        assert_eq!(pending.status, TaskStatus::Blocked);
        let current = pending.receipt_ref().unwrap();
        assert_eq!(current.receipt_id, new_job);
        assert!(inner
            .verify_task("smc", id, pass.clone(), Some(original))
            .unwrap_err()
            .contains("失效"));
        let failed = vec![AcceptanceResult {
            result: "fail".into(),
            evidence: "第 1 行不匹配".into(),
            ..pass[0].clone()
        }];
        let returned = inner
            .verify_task("smc", id, failed, Some(current.clone()))
            .unwrap();
        assert_eq!(returned.status, TaskStatus::Blocked);
        assert_eq!(
            returned.verification_return().unwrap()["checks"],
            json!([check])
        );
        let done = inner
            .verify_task("smc", id, pass.clone(), Some(current.clone()))
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        let entries = task::read_log(&inner.data, id).len();
        inner.finish_inflight("copilot", &new_job, Phase::Done, "重复回执".into(), None);
        let replay = inner.verify_task("smc", id, pass, Some(current)).unwrap();
        assert_eq!(replay.updated_ms, done.updated_ms);
        assert_eq!(replay.current_delivery_result(), "新版本回执");
        assert_eq!(task::read_log(&inner.data, id).len(), entries);
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn verification_cannot_override_a_failed_literal_receipt_check() {
        use crate::ledger::task::{self, TaskStatus};
        let mut inner = scratch_inner("verify-literal-receipt");
        let check = "执行器回执中包含字符串「hi」";
        let created = inner
            .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                text: "回执包含问候词".into(),
                runner: "rumi".into(),
                to: None,
                priority: 0,
                resources: vec![],
                depends_on: vec![],
                from: "smc".into(),
                acceptance: vec![check.into()],
                dispatch: test_dispatch(),
            })
            .unwrap();
        let id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.get_mut(id).unwrap();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        inner.remember_job(id, "inflight", "");
        inner.finish_inflight(HUB_CHAT_HOST, id, Phase::Done, "bye".into(), None);
        let receipt = task::load(&inner.data, id).unwrap().receipt_ref().unwrap();
        let after = inner
            .verify_task(
                "smc",
                id,
                vec![rumi_core::protocol::AcceptanceResult {
                    text: check.into(),
                    result: "pass".into(),
                    evidence: "口头称符合".into(),
                    step: 0,
                }],
                Some(receipt),
            )
            .unwrap();
        assert_eq!(after.status, TaskStatus::Blocked);
        assert_eq!(after.acceptance_result[0].result, "fail");
        assert_eq!(
            after.verification_return().unwrap()["checks"],
            json!([check])
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn copilot_receipts_never_dispatch_another_execution_job() {
        let check = "点检实物标签上的序列号";
        for (verified, phase, output) in [
            (true, Phase::Done, "序列号是 SN-42"),
            (true, Phase::Done, "@codex 序列号是 SN-43"),
            (false, Phase::Done, "序列号待核对"),
            (false, Phase::Error, "扫码器离线"),
        ] {
            let mut inner = scratch_inner("copilot-direct-report");
            inner
                .clients
                .insert("copilot".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("copilot".into());
            inner
                .clients
                .insert("codex".into(), super::super::outbox::Outbox::new());
            inner.agents.insert("codex".into());
            assert!(inner.agents().iter().any(|agent| agent == "codex"));
            assert!(inner.runner_host("codex").is_some());
            let created = inner
                .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                    text: format!("读取序列号：{output}"),
                    runner: "copilot".into(),
                    to: None,
                    priority: 0,
                    resources: vec![],
                    depends_on: vec![],
                    from: "smc".into(),
                    acceptance: vec![check.into()],
                    dispatch: test_dispatch(),
                })
                .unwrap();
            let id = created["task_id"].as_str().unwrap();
            let job = inner.jobs.get_mut(id).unwrap();
            job.host = "copilot".into();
            job.life = Life::Inflight;
            inner.remember_job(id, "inflight", "");
            inner.finish_inflight("copilot", id, phase, output.into(), None);
            if verified {
                let receipt = crate::ledger::task::load(&inner.data, id)
                    .unwrap()
                    .receipt_ref();
                inner
                    .verify_task(
                        "smc",
                        id,
                        vec![rumi_core::protocol::AcceptanceResult {
                            text: check.into(),
                            result: "pass".into(),
                            evidence: "人工点检实物标签".into(),
                            step: 0,
                        }],
                        receipt,
                    )
                    .unwrap();
            }

            let card = crate::ledger::task::load(&inner.data, id).unwrap();
            assert_eq!(card.jobs, [id]);
            assert!(inner.jobs.is_empty());
            let expected = match (verified, phase) {
                (true, _) => {
                    assert_eq!(card.status.as_str(), "done");
                    "Hub 找不到本地交付物"
                }
                (false, Phase::Done) => {
                    assert_eq!(card.status.as_str(), "blocked");
                    "Hub 找不到本地交付物"
                }
                (false, _) => {
                    assert_ne!(card.status.as_str(), "done");
                    output
                }
            };
            if phase == Phase::Done {
                assert_eq!(card.delivery_job, id);
                assert_eq!(card.delivery_result, output);
            }
            let reported_phase = Phase::Error;
            assert!(
                inner.room.iter().any(|entry| matches!(entry,
                    Hist::Prog { job_id, runner, phase, text, .. }
                        if job_id == id && runner == "copilot" && text.contains(expected)
                            && *phase == reported_phase
                )),
                "missing report for {id}: {expected}"
            );
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[test]
    fn chat_completion_preserves_original_text_and_tool_receipts() {
        let mut inner = scratch_inner("completion-receipt");
        let with_receipts = "已写入笔记，回读命中。";
        let snapshot = "源码已落盘但还没提交。";
        let explanation = "上轮报错的原因：\n\n| 例子 |\n| --- |\n| 已建卡 |";
        for (answer, events) in [
            (
                with_receipts,
                vec![
                    ("管理笔记", "write sample", "完成（2ms）"),
                    ("管理笔记", "get sample", "完成（已截断，5ms）"),
                ],
            ),
            (snapshot, vec![]),
            (explanation, vec![]),
        ] {
            let id = inner
                .assign(
                    "rumi",
                    Scope::Room,
                    "smc",
                    None,
                    "请记录这个例子".into(),
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .expect("queued chat");
            let job = inner.jobs.get_mut(&id).unwrap();
            job.host = HUB_CHAT_HOST.into();
            job.life = Life::Inflight;
            job.turn = Some(rumi_core::protocol::TurnStats {
                tool_calls: events.len() as u32,
                elapsed_ms: 1000,
            });
            let receipt_count = events.len();
            for (action, target, result) in events {
                inner.on_task_event(HUB_CHAT_HOST, &id, action, target, result);
            }
            inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into(), None);
            let Some(Hist::Prog {
                phase: actual,
                text,
                turn,
                tool_actions,
                ..
            }) = inner.room.back()
            else {
                panic!("missing chat result");
            };
            assert_eq!(*actual, Phase::Done);
            assert_eq!(text, answer);
            assert_eq!(tool_actions.len(), receipt_count);
            assert!(turn.is_some());
            if receipt_count > 0 {
                assert_eq!(
                    tool_actions,
                    &[
                        "管理笔记 write → 完成（2ms）",
                        "管理笔记 get → 完成（已截断，5ms）"
                    ]
                );
            }
        }
        let hist = inner.data.join("hist.json");
        let turns = crate::agent::rig_memory::load_turns(&hist, "room", "smc", "", "rumi");
        let lines = inner.transcript(Scope::Room, "smc", "rumi");
        for answer in [with_receipts, snapshot, explanation] {
            assert_eq!(turns.iter().filter(|turn| turn.text == answer).count(), 1);
            assert!(lines.iter().any(|line| line.text == answer));
        }
        assert!(turns.iter().all(|turn| !turn.text.contains("本轮工具回执")));
        assert!(lines.iter().all(|line| !line.text.contains("本轮工具回执")));
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    #[test]
    fn chat_task_claim_keeps_text_but_publishes_the_current_receipt() {
        let mut inner = scratch_inner("chat-task-claim");
        let created = create(&mut inner, "核对常量原文并汇报结论", None);
        let card_id = created["task_id"].as_str().unwrap();
        let wrong_id = rumi_core::protocol::nid();
        let dispatch = format!("本轮我已建卡 `{card_id}`，已派给 copilot。");
        let mismatch = format!("已建卡 `{wrong_id}`。");
        let confirmed = format!("已建卡 `{card_id}`。");
        let create_target = format!("create {card_id}");
        let check = "任务回执：本轮没有匹配的成功建卡回执，下文建卡或派单说法未获证实。";
        let queued = format!("任务回执：本轮建卡 {card_id}（queued）；是否已执行以卡片状态为准。");
        for (answer, event, expected) in [
            ("卡已建已派。", None, Some(check)),
            (
                &confirmed,
                Some((create_target.as_str(), "失败")),
                Some(check),
            ),
            (&confirmed, Some(("create", "完成")), Some(check)),
            (&mismatch, Some((&create_target, "完成")), Some(check)),
            (
                &dispatch,
                Some((&create_target, "完成")),
                Some(queued.as_str()),
            ),
            (&confirmed, Some((&create_target, "完成")), None),
            ("不是「已建卡」，而是还没建卡。", None, None),
            ("`已建卡` 是关键词。", None, None),
            ("已建卡了吗？", None, None),
        ] {
            let id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "smc",
                    None,
                    "帮我看看任务".into(),
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .unwrap();
            let job = inner.jobs.get_mut(&id).unwrap();
            job.host = HUB_CHAT_HOST.into();
            job.life = Life::Inflight;
            if let Some((target, result)) = event {
                inner.on_task_event(HUB_CHAT_HOST, &id, "管理任务", target, result);
            }
            inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer.into(), None);
            let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
                panic!("missing chat result");
            };
            assert_eq!(*phase, Phase::Done);
            let report =
                expected.map_or_else(|| answer.into(), |note| format!("{note}\n\n{answer}"));
            assert_eq!(*text, report);
            let lines = inner.transcript(Scope::Room, "smc", RUMI);
            assert!(lines.iter().any(|line| line.text == report));
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn chat_handoff_combines_verified_cards_with_the_notification_hint() {
        use crate::ledger::task::session_handoff_reply;

        let mut inner = scratch_inner("chat-handoff-receipt");
        let first = create(&mut inner, "核对订单总数", None);
        let last = create(&mut inner, "生成库存报表", None);
        let first = first["task_id"].as_str().unwrap();
        let last = last["task_id"].as_str().unwrap();
        let mut cards = [first, last];
        cards.sort_unstable();
        let [a, b] = cards;
        let states = format!("{a}（queued）、{b}（queued）");
        let handoff = session_handoff_reply(last);
        let extra_prose = format!("已派单：{last}。先看库存报表。后续看任务通知。");
        let unverified = session_handoff_reply(&format!("{last}、{}", rumi_core::protocol::nid()));
        for (answer, expected) in [
            (handoff, format!("任务回执：本轮建卡 {states}。后续看任务通知。")),
            (
                extra_prose.clone(),
                format!("任务回执：本轮建卡 {states}；是否已执行以卡片状态为准。\n\n{extra_prose}"),
            ),
            (
                unverified.clone(),
                format!("任务回执：本轮没有匹配的成功建卡回执，下文建卡或派单说法未获证实。\n\n{unverified}"),
            ),
        ] {
            let id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "smc",
                    None,
                    "派单后告诉我卡号".into(),
                    AskFlags {
                        chat: true,
                        ..AskFlags::task(None)
                    },
                )
                .unwrap();
            let job = inner.jobs.get_mut(&id).unwrap();
            job.host = HUB_CHAT_HOST.into();
            job.life = Life::Inflight;
            for card in cards {
                inner.on_task_event(HUB_CHAT_HOST, &id, "管理任务", &format!("create {card}"), "完成");
            }
            inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, answer, None);
            let Some(Hist::Prog { phase, text, .. }) = inner.room.back() else {
                panic!("missing chat result");
            };
            assert_eq!(*phase, Phase::Done);
            assert_eq!(*text, expected);
        }
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn task_completion_rejects_claim_without_current_receipt() {
        let mut inner = scratch_inner("task-completion-claim");
        create(&mut inner, "核对常量原文并汇报结论", None);
        let job = inner.jobs.values_mut().next().unwrap();
        let id = job.id.clone();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        inner.finish_inflight(HUB_CHAT_HOST, &id, Phase::Done, "已写入笔记。".into(), None);
        assert!(
            inner.room.iter().any(|entry| matches!(entry,
                Hist::Prog { job_id, phase: Phase::Error, text, .. }
                    if job_id == &id && text.contains("完成声明未验证：写笔记缺少本轮对应的成功工具回执")
            )),
            "{:?}",
            inner.room
        );
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    #[tokio::test]
    async fn rumination_uses_a_background_slot_and_replies_only_to_the_requesting_socket() {
        verify_rumination_transport(false).await;
    }

    #[tokio::test]
    async fn rumination_uses_the_configured_rig_transport_without_tools_or_history() {
        verify_rumination_transport(true).await;
    }

    async fn verify_rumination_transport(rig: bool) {
        use rumi_core::protocol::{RuminationKind, RuminationTerm};

        let mut inner = scratch_inner(if rig {
            "rig-rumination"
        } else {
            "direct-rumination"
        });
        let requester = super::super::outbox::Outbox::new();
        let outsider = super::super::outbox::Outbox::new();
        inner.clients.insert("smc".into(), requester.clone());
        inner.clients.insert("other".into(), outsider.clone());
        let (events, mut replies) = tokio::sync::mpsc::unbounded_channel();
        inner.local_job_tx = events;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let key = inner.data.join("test.key");
        std::fs::write(&key, "mock-key").unwrap();
        std::fs::write(
            inner.data.join("llm.json"),
            json!({"url":url,"key_file":key,"enable_rig_loop":rig,"model_routing":{"background":"background-model"}}).to_string(),
        )
        .unwrap();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                let messages = body["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 2);
                assert!(body.get("tools").is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty)));
                assert_eq!(body["model"], "background-model");
                assert_eq!(body["max_tokens"].as_u64(), rig.then_some(4096));
                let input: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
                if rig {
                    assert_eq!(input["instruction"], "用一句话概括只传所选笔记摘要");
                    assert_eq!(input["terms"][1]["excerpt"], "只传所选笔记摘要");
                    assert!(!input.to_string().contains("未选中的笔记正文"));
                } else {
                    assert_eq!(input["instruction"], "比较甲和乙");
                    assert_eq!(input["terms"][0]["excerpt"], "只传所选词材料");
                }
                axum::Json(json!({
                    "id":"mock-completion", "object":"chat.completion", "model":"background-model",
                    "choices":[{
                        "index":0, "finish_reason":"stop",
                        "message":{"role":"assistant","content":"{\"label\":\"联结\",\"insight\":\"新想法\"}"}
                    }]
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let notes = inner.data.join("notes");
        let (prompt_template, pair) = if rig {
            for (name, body) in [("选中", "所选笔记当前正文"), ("未选中", "未选中的笔记正文")]
            {
                crate::agent::tools::note::create_note_once(&notes, name, body).unwrap();
            }
            (
                "用一句话概括{{描述B}}".into(),
                [
                    RuminationTerm {
                        label: "反思".into(),
                        source: "常驻词".into(),
                        excerpt: String::new(),
                        kind: RuminationKind::Reflection,
                    },
                    RuminationTerm {
                        label: "笔记 · 选中".into(),
                        source: "选中".into(),
                        excerpt: "只传所选笔记摘要".into(),
                        kind: RuminationKind::Note,
                    },
                ],
            )
        } else {
            (
                "比较{{词A}}和{{词B}}".into(),
                ["甲", "乙"].map(|label| RuminationTerm {
                    label: label.into(),
                    source: "测试词典".into(),
                    excerpt: "只传所选词材料".into(),
                    kind: RuminationKind::Keyword,
                }),
            )
        };
        inner.on_client(
            "smc",
            ClientMsg::Ruminate {
                id: "empty".into(),
                prompt_template: String::new(),
                pair: Box::new(pair.clone()),
            },
        );
        assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 0);
        {
            let queue = requester.inner.lock().unwrap();
            let message: ServerMsg =
                serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap();
            assert!(
                matches!(message, ServerMsg::RuminationResult { id, result: Err(error) }
                if id == "empty" && error.contains("提示词为空"))
            );
        }
        inner.on_client(
            "smc",
            ClientMsg::Ruminate {
                id: "request".into(),
                prompt_template,
                pair: Box::new(pair),
            },
        );
        assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 1);
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        inner.on_local_job_event(event);
        let message: ServerMsg = {
            let queue = requester.inner.lock().unwrap();
            serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
        };
        assert!(
            matches!(&message, ServerMsg::RuminationResult { id, result: Ok(link) } if id == "request" && link.label == "联结"),
            "{message:?}"
        );
        assert!(outsider.inner.lock().unwrap().q.is_empty());
        assert!(inner.jobs.is_empty() && inner.room.is_empty() && inner.dms.is_empty());
        if rig {
            assert_eq!(
                crate::agent::tools::note::list_notes_with_total(&notes)
                    .unwrap()
                    .1,
                2
            );
        } else {
            assert!(!notes.exists());
        }
        assert_eq!(inner.node_task_count(HUB_CHAT_HOST), 0);
        server.abort();
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    async fn private_turn_details_follow_the_terminal_frame_only_to_its_participants() {
        let mut inner = scratch_inner("private-turn-details");
        let requester = super::super::outbox::Outbox::new();
        let outsider = super::super::outbox::Outbox::new();
        inner.clients.insert("smc".into(), requester.clone());
        inner.clients.insert("other".into(), outsider.clone());
        crate::ledger::task::record_tool_event(
            &inner.data,
            "private-job",
            "管理笔记",
            "get private",
            "完成（3ms）",
            "rumi",
        )
        .unwrap();
        inner.publish(
            ServerMsg::Prog {
                job_id: "private-job".into(),
                scope: Scope::Dm,
                asker: "smc".into(),
                runner: "rumi".into(),
                to: Some("rumi".into()),
                phase: Phase::Done,
                text: "已核对。".into(),
                ts: 1,
                gateway_diag: None,
                details: None,
                tag: String::new(),
                task_id: String::new(),
            },
            None,
            Some(false),
            None,
            None,
        );
        let sent: ServerMsg = {
            let queue = requester.inner.lock().unwrap();
            serde_json::from_slice(&queue.q.back().unwrap().frame[4..]).unwrap()
        };
        let ServerMsg::Prog {
            text,
            details: Some(details),
            ..
        } = sent
        else {
            panic!("missing terminal details");
        };
        assert_eq!(text, "已核对。");
        assert_eq!(details.tool_actions, ["管理笔记 get → 完成（3ms）"]);
        assert!(outsider.inner.lock().unwrap().q.is_empty());
        assert!(inner.room.is_empty());
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    #[tokio::test]
    async fn rejected_card_accepts_hub_readback_in_cli_verify_receipt() {
        let mut inner = scratch_inner("rejected-completion");
        let created = create(&mut inner, "核对常量原文并汇报结论", None);
        let task_id = created["task_id"].as_str().unwrap();
        let job = inner.jobs.values_mut().next().unwrap();
        let id = job.id.clone();
        job.host = HUB_CHAT_HOST.into();
        job.life = Life::Inflight;
        inner.finish_inflight(
            HUB_CHAT_HOST,
            &id,
            Phase::Done,
            "结论：常量原文一致。".into(),
            None,
        );
        let mut record = crate::ledger::task::load(&inner.data, task_id).unwrap();
        assert_eq!(record.status.as_str(), "blocked");
        assert!(matches!(crate::ledger::find(&inner.data, &id),
            crate::ledger::Found::One(row) if row.phase == "blocked"));
        assert!(
            matches!(inner.room.back(), Some(Hist::Prog { phase: Phase::Error, text, .. })
            if text.contains("本轮未结案") && text.contains("blocked") && text.contains("Rumi 是原执行器"))
        );
        assert_eq!(
            record.verification_return().unwrap()["checks"],
            json!(["回读常量原文"])
        );
        record.runner = "copilot".into();
        crate::ledger::task::save(&inner.data, &record).unwrap();
        let sample = inner.data.join("sample");
        std::fs::write(&sample, "const SAMPLE: u8 = 17;\n").unwrap();
        let readback = std::fs::read_to_string(sample).unwrap();
        let results = vec![rumi_core::protocol::AcceptanceResult {
            text: "回读常量原文".into(),
            result: "pass".into(),
            evidence: format!("sample:1 回读：{readback}"),
            step: 0,
        }];
        assert!(inner
            .verify_task("copilot", task_id, results.clone(), record.receipt_ref())
            .unwrap_err()
            .contains("独立验收方"));
        let outbox = super::super::outbox::Outbox::new();
        inner.clients.insert("silent".into(), outbox.clone());
        inner.clients.insert("guest".into(), outbox.clone());
        let verify = |from: Option<&str>| ClientMsg::TaskVerify {
            id: task_id.into(),
            acceptance_result: results.clone(),
            receipt: record.receipt_ref(),
            from: from.map(str::to_owned),
        };
        inner.on_client("guest", verify(Some("smc")));
        inner.on_dispatch("silent", verify(None));
        for expected in ["权限拒绝", "缺少 --from"] {
            let frame = outbox.inner.lock().unwrap().q.pop_front().unwrap();
            let reply = rumi_core::wire::read_msg::<ServerMsg>(&mut frame.frame.as_ref()).await;
            assert!(matches!(reply, Ok(ServerMsg::Err { message }) if message.contains(expected)));
        }
        inner.on_dispatch("silent", verify(Some(" smc ")));
        let receipt = outbox.inner.lock().unwrap().q.pop_front().unwrap();
        let receipt = rumi_core::wire::read_msg::<ServerMsg>(&mut receipt.frame.as_ref()).await;
        let shown = crate::ledger::task::projected(&inner.data, task_id).unwrap();
        assert_eq!(shown.status.as_str(), "done");
        assert!(
            matches!(receipt, Ok(ServerMsg::Sys { tag, task_id: id, .. })
            if id == task_id && tag == format!("{}done", rumi_core::protocol::TASK_VERIFY_RECEIPT))
        );
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    #[test]
    fn returned_paused_and_queued_tasks_stop_waiting_at_deadline() {
        use crate::ledger::task::{self, TaskStatus};

        let mut inner = scratch_inner("verify-timeout");
        let paused = create(&mut inner, "暂停补验", None);
        let paused = paused["task_id"].as_str().unwrap();
        let queued = create(&mut inner, "排队补验", None);
        let queued = queued["task_id"].as_str().unwrap();
        inner.jobs.remove(paused).unwrap();
        for (id, status) in [(paused, TaskStatus::Paused), (queued, TaskStatus::Queued)] {
            let mut card = task::load(&inner.data, id).unwrap();
            card.status = status;
            card.verification_repair_attempted = true;
            card.verification_rejected_ms = 100;
            card.updated_ms = 125;
            task::save(&inner.data, &card).unwrap();
        }
        inner.expire_verification_repairs(174, 50);
        assert!(inner.jobs.contains_key(queued));
        assert_eq!(
            task::load(&inner.data, paused).unwrap().status,
            TaskStatus::Paused
        );
        inner.expire_verification_repairs(175, 50);
        assert!(!inner.jobs.contains_key(queued));
        for id in [paused, queued] {
            let card = task::projected(&inner.data, id).unwrap();
            assert_eq!(card.status, TaskStatus::Blocked);
            assert!(card.needs_orchestrator && card.result.contains("可重新指派"));
        }
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        inner.reassign_task("smc", queued, "copilot", None).unwrap();
        assert_eq!(
            task::load(&inner.data, queued).unwrap().status,
            TaskStatus::Queued
        );
        assert!(inner.jobs.values().any(|job| job.runner == "copilot"
            && card_owner(&inner.data, job).as_deref() == Some(queued)));
        let _ = std::fs::remove_dir_all(&inner.data);
    }

    /// 工具建卡（房间）不再往会话记录里写 `@runner` 派发行，卡本身照建、submission_id 照旧有值。
    #[test]
    fn tool_create_writes_no_relay_line_in_room() {
        let mut inner = scratch_inner("tool-create-room");
        let out = create(&mut inner, "只查这一处留白", None);
        assert!(inner.room.is_empty(), "工具建卡不该往房间历史写派发行");
        assert!(inner.dms.is_empty(), "工具建卡不该写私信历史");

        let task_id = out["task_id"].as_str().expect("回执应带 task_id");
        let card = crate::ledger::task::load(&inner.data, task_id).expect("卡应可 show 到");
        assert!(
            card.original_request.contains("只查这一处留白"),
            "卡面应存住目标：{}",
            card.original_request
        );
        assert_eq!(card.acceptance, vec!["回读常量原文".to_string()]);

        let job = inner
            .jobs
            .values()
            .find(|job| {
                crate::ledger::task::owner(&inner.data, &job.id).as_deref() == Some(task_id)
            })
            .expect("建卡应留下一路 job");
        assert!(
            !job.submission_id.is_empty(),
            "submission_id 必须照旧生成，否则同一轮去重与合并定位退化"
        );
    }

    /// 私信建卡同样不落库，但卡照建。
    #[test]
    fn tool_create_writes_no_relay_line_in_dm() {
        let mut inner = scratch_inner("tool-create-dm");
        let out = create(&mut inner, "私信这一处", Some("rumi".into()));
        assert!(inner.room.is_empty(), "私信建卡不该写房间历史");
        assert!(inner.dms.is_empty(), "私信建卡不该写私信历史");
        let task_id = out["task_id"].as_str().expect("回执应带 task_id");
        assert!(crate::ledger::task::load(&inner.data, task_id).is_some());
    }

    #[test]
    fn tool_create_returns_merged_receipt_with_duplicate_of() {
        let mut inner = scratch_inner("tool-create-merged-receipt");
        let first = create(&mut inner, "核对这段任务正文是否会并入", None);
        let first_id = first["task_id"].as_str().unwrap().to_string();
        let second = create(&mut inner, "核对这段任务正文是否会并入", None);
        assert_eq!(second["phase"], "merged");
        assert_eq!(second["duplicate_of"], first_id);
        assert_eq!(second["task_id"], second["duplicate_of"]);
        assert_eq!(second["duplicate_hint"], "先 show 该卡判断续跑");
    }

    #[test]
    #[ignore]
    fn measure_structured_dependency_dispatch() {
        use crate::{agent::tools::task::TaskToolRequest, ledger::task};
        use std::time::Instant;

        let mut inner = scratch_inner("structured-dispatch-bench");
        for i in 0..1000 {
            let id = format!("fixture-{i}");
            task::save(
                &inner.data,
                &task::TaskRecord {
                    id: id.clone(),
                    dispatch_id: id,
                    scope: "room".into(),
                    runner: "rumi".into(),
                    goal: "历史任务的正文。".repeat(64),
                    original_request: "历史任务的正文。".repeat(64),
                    delivery_result: "历史回执。".repeat(128),
                    source: task::TaskSource {
                        from: "smc".into(),
                        ..Default::default()
                    },
                    status: if i == 0 {
                        task::TaskStatus::Paused
                    } else {
                        task::TaskStatus::Done
                    },
                    ..Default::default()
                },
            )
            .unwrap();
        }
        crate::ledger::enable_cache(&inner.data);
        inner.scheduling = false;
        let start = Instant::now();
        for i in 0..25 {
            let out = inner
                .task_tool_local(TaskToolRequest::Create {
                    text: format!("读取当前夹具第 {i} 行"),
                    runner: "rumi".into(),
                    to: None,
                    priority: 0,
                    resources: vec![],
                    depends_on: vec!["fixture-0".into()],
                    from: "smc".into(),
                    acceptance: vec!["回读夹具原文".into()],
                    dispatch: test_dispatch(),
                })
                .unwrap();
            assert_eq!(out["phase"], "created");
        }
        assert!(inner.jobs.values().all(|job| job.life == Life::Queued));
        eprintln!(
            "25 structured creates + scheduling, 1000 historical cards: {:?}",
            start.elapsed()
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[tokio::test]
    #[ignore]
    async fn measure_fanout_dispatch_with_subscriber() {
        use crate::{agent::tools::task::TaskToolRequest, ledger::task};
        use std::time::Instant;

        let mut inner = scratch_inner("fanout-dispatch-bench");
        inner
            .clients
            .insert("copilot".into(), super::super::outbox::Outbox::new());
        inner.agents.insert("copilot".into());
        std::fs::write(
            inner.data.join(crate::limits::CONFIG_FILE),
            r#"{"default":16}"#,
        )
        .unwrap();
        for (id, status) in [
            ("parent-done", task::TaskStatus::Done),
            ("parent-wait", task::TaskStatus::Paused),
            ("parent-fail", task::TaskStatus::Failed),
        ] {
            task::save(
                &inner.data,
                &task::TaskRecord {
                    id: id.into(),
                    dispatch_id: id.into(),
                    scope: "room".into(),
                    runner: "rumi".into(),
                    source: task::TaskSource {
                        from: "smc".into(),
                        ..Default::default()
                    },
                    goal: "历史任务正文。".repeat(512),
                    delivery_result: "实际工具回执。".repeat(4096),
                    status,
                    ..Default::default()
                },
            )
            .unwrap();
        }
        crate::ledger::enable_cache(&inner.data);
        for i in 0..180 {
            let deps = match i {
                0..16 => vec!["parent-done".into()],
                16..98 => vec!["parent-done".into(), "parent-wait".into()],
                _ => vec![
                    "parent-done".into(),
                    "parent-wait".into(),
                    "parent-fail".into(),
                ],
            };
            inner
                .task_tool_local(TaskToolRequest::Create {
                    text: format!("处理组合任务 {i}"),
                    runner: "copilot".into(),
                    to: None,
                    priority: i,
                    resources: vec![],
                    depends_on: deps,
                    from: "smc".into(),
                    acceptance: vec!["核对输入标记".into()],
                    dispatch: test_dispatch(),
                })
                .unwrap();
        }
        inner.task_subscribers.insert("copilot".into());
        inner.scheduling = false;
        let start = Instant::now();
        inner.schedule();
        let first = start.elapsed();
        assert_eq!(
            inner
                .jobs
                .values()
                .filter(|job| job.life == Life::Inflight)
                .count(),
            16
        );
        let start = Instant::now();
        for _ in 0..8 {
            inner.schedule();
        }
        eprintln!(
            "180-job fan-out: dispatch 16 = {first:?}; 8 warm passes = {:?}",
            start.elapsed()
        );
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    #[test]
    fn tool_create_returns_duplicate_receipt_with_duplicate_of() {
        let mut inner = scratch_inner("tool-create-duplicate-receipt");
        let first = create(&mut inner, "60 秒内重复提交这段正文", None);
        let first_id = first["task_id"].as_str().unwrap().to_string();
        let job = inner.jobs.values_mut().next().expect("应有在跑任务");
        job.life = Life::Inflight;
        job.accepted_ms = now_ms();

        let second = create(&mut inner, "60 秒内重复提交这段正文", None);
        assert_eq!(second["phase"], "duplicate");
        assert_eq!(second["duplicate_of"], first_id);
        assert_eq!(second["task_id"], second["duplicate_of"]);
        assert_eq!(second["duplicate_hint"], "先 show 该卡判断续跑");
    }

    #[test]
    fn tool_create_keeps_different_dispatch_contracts_separate() {
        use crate::{agent::tools::task::TaskToolRequest, ledger::task};

        for inflight in [false, true] {
            let mut inner = scratch_inner("tool-create-contract");
            let prerequisite = create(&mut inner, "读取前置夹具", None);
            let prerequisite = prerequisite["task_id"].as_str().unwrap();
            let text = "从固定夹具读取内容并记录这一行";
            let first = create(&mut inner, text, None);
            let first = first["task_id"].as_str().unwrap();
            if inflight {
                let job = inner.jobs.get_mut(first).unwrap();
                job.life = Life::Inflight;
                job.accepted_ms = now_ms();
            }
            for change in [
                "dependency",
                "version",
                "output",
                "checks",
                "resource",
                "priority",
            ] {
                let mut spec = test_dispatch().unwrap();
                if change == "version" {
                    spec.input.version = "v2".into();
                }
                if change == "output" {
                    spec.output.reference = "fixture/other".into();
                }
                let out = inner
                    .task_tool_local(TaskToolRequest::Create {
                        text: text.into(),
                        runner: "rumi".into(),
                        to: None,
                        priority: i32::from(change == "priority"),
                        resources: if change == "resource" {
                            vec!["fixture".into()]
                        } else {
                            vec![]
                        },
                        depends_on: if change == "dependency" {
                            vec![prerequisite.into()]
                        } else {
                            vec![]
                        },
                        from: "smc".into(),
                        acceptance: vec![if change == "checks" {
                            "回读常量第二行"
                        } else {
                            "回读常量原文"
                        }
                        .into()],
                        dispatch: Some(spec),
                    })
                    .unwrap();
                assert_eq!(out["phase"], "created", "{change}: {out}");
                let id = out["task_id"].as_str().unwrap();
                assert_ne!(id, first);
                if change == "dependency" {
                    let job = &inner.jobs[id];
                    assert!(job.life == Life::Queued);
                    assert_eq!(job.depends_on, [prerequisite]);
                    assert!(inner.waiting_reason(job).unwrap().contains(prerequisite));
                }
            }
            let original = task::load(&inner.data, first).unwrap();
            assert!(original.requirement_updates.is_empty());
            assert!(original.depends_on.is_empty());
            std::fs::remove_dir_all(&inner.data).unwrap();
        }
    }

    #[test]
    fn dependency_lookup_preserves_visibility_and_checks_transitive_edges() {
        use crate::ledger::task;

        let inner = scratch_inner("dependency-lookup");
        let put = |id: &str, scope: &str, depends_on: &[&str], merged_from: &[&str]| {
            task::save(
                &inner.data,
                &task::TaskRecord {
                    id: id.into(),
                    dispatch_id: id.into(),
                    scope: scope.into(),
                    runner: "copilot".into(),
                    goal: "核对文档".into(),
                    source: task::TaskSource {
                        from: "owner".into(),
                        ..Default::default()
                    },
                    depends_on: depends_on.iter().map(|id| (*id).into()).collect(),
                    merged_from: merged_from.iter().map(|id| (*id).into()).collect(),
                    ..Default::default()
                },
            )
            .unwrap();
        };
        put("private", "dm", &[], &[]);
        put("public", "room", &["private"], &[]);
        put("absorbed", "room", &[], &[]);
        put("merge", "room", &[], &["absorbed"]);
        put("cycle", "room", &["cycle"], &[]);
        crate::ledger::enable_cache(&inner.data);
        assert_eq!(
            inner
                .validate_dependencies("owner", "", vec!["public".into(), "public".into()])
                .unwrap(),
            ["public"]
        );
        for id in ["public", "absorbed", "missing"] {
            let error = inner
                .validate_dependencies("guest", "", vec![id.into()])
                .unwrap_err();
            assert!(error.contains("不存在或不可见"), "{id}: {error}");
        }
        assert!(inner
            .validate_dependencies("guest", "", vec!["cycle".into()])
            .unwrap_err()
            .contains("形成循环"));
        std::fs::remove_dir_all(&inner.data).unwrap();
    }

    /// 用户手打的 `Talk` 仍照旧落库，正文与 tag 与改动前一致。
    #[test]
    fn manual_talk_still_records_line() {
        let mut inner = scratch_inner("manual-talk");
        let expected_tag = inner.source_tag("smc");
        let created = inner
            .start_independent(
                HUB_CHAT_HOST,
                "smc",
                "手打一句".into(),
                "rumi".into(),
                None,
                false,
                0,
                Vec::new(),
                Vec::new(),
                None,
                true,
                None,
            )
            .expect("手打消息应成功");
        assert!(
            matches!(
                created,
                crate::hub::jobs::StartIndependentOutcome::Created { .. }
            ),
            "手打消息应建卡"
        );
        assert_eq!(inner.room.len(), 1, "手打消息仍要落进房间历史");
        match inner.room.front().expect("应有一条记录") {
            Hist::Msg {
                text, tag, task_id, ..
            } => {
                assert_eq!(text, "@rumi 手打一句");
                assert_eq!(tag, expected_tag, "tag 与改动前一致（人发的留空）");
                assert!(task_id.is_empty(), "刚发出时还没有卡号");
            }
            other => panic!("手打消息应是 Hist::Msg，实际 {other:?}"),
        }
    }
}
