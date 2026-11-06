//! Hub jobs responsibility.

const DISCONNECTED: &str = "断线取消";
use super::*;

/// `link_task` 的关联结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Link {
    /// 挂到目标链上（同链续派或前台关联）。
    Linked,
    /// 目标已是本任务后代，链关系不变。
    SameChain,
    /// 同一提出人跨链显式并入：本任务收尾，不再续跑。
    Merged,
}

impl Inner {
    pub(super) fn status_event(job: &Job) -> ServerMsg {
        ServerMsg::Prog {
            job_id: job.id.clone(),
            scope: job.scope,
            asker: job.asker.clone(),
            runner: shown_runner(job),
            to: job.to.clone(),
            phase: Phase::Thinking,
            text: job.status.clone(),
            ts: now_ms(),
        }
    }

    pub(super) fn update_status(&mut self, id: &str, text: String) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        job.status = text;
        crate::jobs::task::on_progress(&self.data, id, &job.status);
        let msg = Self::status_event(job);
        let watch = job.watch.clone();
        self.relay_prog(&msg, watch.as_deref());
    }

    pub(super) fn duplicate_submission(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        images: &[Image],
        submission_id: &str,
    ) -> bool {
        const RECENT_MS: u64 = 60_000;
        let duplicate = self.jobs.values().any(|job| {
            job.life == Life::Inflight
                && shown_runner(job) == runner
                && job.scope == scope
                && (scope == Scope::Room || (job.asker == asker && job.to.as_deref() == to))
                && job.text == text
                && job.images == images
                && job.accepted_ms != 0
                && now_ms().saturating_sub(job.accepted_ms) < RECENT_MS
        });
        if duplicate {
            // A rejected submission is not an alias or continuation of the existing job.
            self.publish(
                &ServerMsg::Prog {
                    job_id: submission_id.into(),
                    scope,
                    asker: asker.into(),
                    runner: runner.into(),
                    to: to.map(str::to_string),
                    phase: Phase::Done,
                    text: format!("{runner} 已有相同任务在处理（本句未派发）"),
                    ts: now_ms(),
                },
                None,
            );
        }
        duplicate
    }

    pub(super) fn relay_prog(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        if matches!(msg, ServerMsg::Prog { job_id, .. }
            if self.jobs.get(job_id).is_some_and(|job| !job.review_of.is_empty()))
        {
            return;
        }
        let ServerMsg::Prog {
            scope,
            asker,
            runner,
            to,
            ..
        } = msg
        else {
            return;
        };
        if *scope == Scope::Room {
            self.fanout(msg, None);
            return;
        }
        self.send_person(runner, msg);
        if asker != runner {
            self.send_person(asker, msg);
        }
        if let Some(to) = to {
            if to != runner && to != asker {
                self.send_person(to, msg);
            }
        }
        if let Some(w) = watch {
            if w != runner && w != asker && to.as_deref() != Some(w) {
                self.send_to(w, msg);
            }
        }
    }

    /// 追加到 log/jobs。不改房间、不改 log/chat、不改 hist.json。

    pub(super) fn find_line(&self, id: &str) -> Option<Hist> {
        let hit = |item: &&Hist| matches!(item, Hist::Msg { id: found, .. } if found == id);
        self.room.iter().find(hit).cloned().or_else(|| {
            self.dms
                .values()
                .flat_map(|log| log.iter())
                .find(hit)
                .cloned()
        })
    }

    pub(super) fn replay_line(&mut self, name: &str, id: &str) -> bool {
        if let Some(job) = self.jobs.values().find(|job| job.submission_id == id) {
            let fallback = ServerMsg::Msg {
                id: id.into(),
                scope: job.scope,
                from: job.asker.clone(),
                to: job.to.clone(),
                text: image_caption(&job.text, &job.images),
                ts: now_ms(),
            };
            let msg = self
                .find_line(id)
                .as_ref()
                .and_then(stored_msg)
                .unwrap_or(fallback);
            let status = (!job.status.is_empty() && job.review_of.is_empty())
                .then(|| Self::status_event(job));
            self.send_to(name, &msg);
            if let Some(status) = status {
                self.send_to(name, &status);
            }
            return true;
        }
        let Some(item) = self.find_line(id) else {
            return false;
        };
        if let Some(msg) = stored_msg(&item) {
            self.send_to(name, &msg);
            true
        } else {
            false
        }
    }

    pub(super) fn remember_job(&self, id: &str, phase: &str, result: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        self.archive(job, phase, result);
    }

    pub(super) fn archive(&self, job: &Job, phase: &str, result: &str) {
        let ts = now_ms();
        let kind = if job.managed {
            "managed_task"
        } else if !job.review_of.is_empty() {
            "review"
        } else if job.task {
            "task"
        } else {
            ""
        };
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        let runner = shown_runner(job);
        let record = crate::jobs::task::on_job(
            &self.data,
            &crate::jobs::task::JobEvent {
                id: &job.id,
                parent: &job.parent,
                from: &job.asker,
                runner: &runner,
                phase,
                text: &job.text,
                result,
                kind,
                review: !job.review_of.is_empty(),
                scope,
                submission_id: &job.submission_id,
                ts,
            },
        );
        if let Some(mut record) = record {
            let confirmation_review = !job.review_of.is_empty() && record.confirmation.is_some();
            if !confirmation_review
                && phase == "queued"
                && self.jobs.values().any(|other| {
                    other.id != job.id
                        && other.life == Life::Inflight
                        && !other.foreground
                        && crate::jobs::task::owner(&self.data, &other.id).as_deref()
                            == Some(&record.id)
                })
            {
                record.status = crate::jobs::task::TaskStatus::Running;
            }
            if !confirmation_review {
                record.priority = job.priority;
                record.resources = job.resources.clone();
                record.depends_on = job.depends_on.clone();
                record.queue_seq = job.seq;
                if job.review_of.is_empty() && !job.foreground {
                    let progress = record
                        .iteration
                        .get_or_insert(crate::protocol::TaskIteration {
                            current: job.iter,
                            total: job.loop_total,
                            budget: job.loop_max,
                        });
                    progress.current = progress.current.max(job.iter);
                    progress.total = progress.total.or(job.loop_total);
                }
            }
            if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                crate::log_err(&self.data, &format!("任务调度信息保存失败：{error}"));
            }
        }
        crate::jobs::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &runner,
            phase,
            &job.text,
            result,
            ts,
            &job.parent,
            job.iter,
            kind,
            scope,
            &job.submission_id,
        );
        // 普通对话进行中也列在 tasks 里，结束时要撤下，所以每次都推。
        self.publish_tasks();
    }

    pub(super) fn send_tasks(&self, name: &str) {
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(tx) = self.clients.get(name) {
            let mut tasks = crate::jobs::task::view(&self.data, &rows, &self.person_of(name));
            for task in &mut tasks {
                if let Some(active) = self.jobs.values().find(|job| {
                    task.status != "paused"
                        && job.life == Life::Inflight
                        && !job.foreground
                        && !job.chat
                        && (task.confirmation.is_none() || job.review_of.is_empty())
                        && crate::jobs::task::owner(&self.data, &job.id).as_deref()
                            == Some(&task.id)
                }) {
                    task.job_id = active.id.clone();
                    task.status = "inflight".into();
                }
                if let Some(job) = self
                    .jobs
                    .get(&task.job_id)
                    .filter(|job| task.confirmation.is_none() || job.review_of.is_empty())
                {
                    task.priority = job.priority;
                    task.resources = job.resources.clone();
                    task.depends_on = job.depends_on.clone();
                }
                task.queue_order = self.queue_order(&task.job_id);
                task.todos = crate::jobs::load_plan(&self.data, &task.job_id);
                let pending_answer = task
                    .confirmation
                    .as_ref()
                    .and_then(|confirmation| confirmation.answer.as_ref())
                    .is_some_and(|answer| {
                        crate::jobs::task::load(&self.data, &task.id).is_some_and(|record| {
                            record
                                .pending
                                .iter()
                                .any(|pending| pending.submission_id == answer.submission_id)
                        })
                    });
                let alive = self.jobs.contains_key(&task.job_id) || pending_answer;
                if crate::jobs::task::pause_orphan(task, alive) {
                    crate::jobs::task::mark_paused(&self.data, &task.id);
                }
            }
            let _ = deliver(
                tx,
                &ServerMsg::Tasks {
                    tasks,
                    pool: Some(self.task_pool(&self.person_of(name))),
                },
            );
        }
    }

    pub(super) fn publish_tasks(&self) {
        for name in &self.task_subscribers {
            if self.clients.contains_key(name) {
                self.send_tasks(name);
            }
        }
    }

    pub(super) fn relay_plan(&mut self, job_id: &str, items: Vec<crate::protocol::Todo>) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (scope, asker, to) = (job.scope, job.asker.clone(), job.to.clone());
        let step = items
            .iter()
            .find(|item| item.status == crate::protocol::TodoStatus::InProgress)
            .map(|item| item.title.clone());
        let event = ServerMsg::Plan {
            job_id: job_id.into(),
            scope,
            asker: asker.clone(),
            runner: shown_runner(job),
            to: to.clone(),
            items,
        };
        if scope == Scope::Room {
            self.fanout(&event, None);
        } else {
            self.send_person(&asker, &event);
            if let Some(to) = to {
                self.send_person(&to, &event);
            }
        }
        if let Some(step) = step {
            self.update_status(job_id, step);
        }
    }

    pub(super) fn start_independent(
        &mut self,
        name: &str,
        who: &str,
        text: String,
        runner: String,
        to: Option<String>,
        chat: bool,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
    ) {
        let text = text.trim().to_string();
        let runner = runner.trim();
        let runner = if crate::protocol::is_rumi(runner) {
            RUMI
        } else {
            runner
        };
        let resources = match super::scheduler::normalize_resources(resources) {
            Ok(resources) => resources,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return;
            }
        };
        let error = if text.is_empty() {
            Some("任务或对话不能为空")
        } else if to.as_ref().is_some_and(|to| to != runner || to == who) {
            Some("私信只能交给当前对方")
        } else if self.runner_host(runner).is_none() {
            Some("执行者不在线")
        } else {
            None
        };
        if let Some(message) = error {
            self.send_to(
                name,
                &ServerMsg::Err {
                    message: message.into(),
                },
            );
            return;
        }
        let depends_on = match self.validate_dependencies(who, "", depends_on) {
            Ok(dependencies) => dependencies,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return;
            }
        };
        let mut flags = AskFlags::task(None);
        flags.task = !chat;
        flags.managed = !chat;
        flags.chat = chat;
        flags.loop_on = !chat;
        flags.priority = if priority == crate::jobs::task::AUTO_PRIORITY {
            crate::jobs::task::infer_priority(&text)
        } else {
            priority
        };
        flags.resources = resources;
        flags.depends_on = depends_on;
        flags.edit = crate::protocol::is_rumi(runner) && self.editors.contains(who) && !chat;
        let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
        let line = ServerMsg::Msg {
            id: nid(),
            scope,
            from: who.into(),
            to: to.clone(),
            text: format!("@{runner} {text}"),
            ts: now_ms(),
        };
        if let ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } = &line
        {
            flags.submission_id = id.clone();
            let hist = Hist::Msg {
                id: id.clone(),
                scope: *scope,
                from: from.clone(),
                to: to.clone(),
                text: text.clone(),
                ts: *ts,
            };
            if *scope == Scope::Room {
                self.push_room(hist);
                self.fanout(&line, None);
            } else if let Some(peer) = to {
                self.push_dm(who, peer, hist);
                self.send_person(who, &line);
                self.send_person(peer, &line);
            }
        }
        if self.duplicate_submission(
            runner,
            scope,
            who,
            to.as_deref(),
            &text,
            &[],
            &flags.submission_id,
        ) {
            return;
        }
        if !chat
            && flags.depends_on.is_empty()
            && self.merge_similar_task(
                name,
                runner,
                scope,
                who,
                to.as_deref(),
                &text,
                &flags.submission_id,
            )
        {
            return;
        }
        self.assign(runner, scope, who, to, text, flags);
    }

    fn merge_similar_task(
        &mut self,
        session: &str,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        submission_id: &str,
    ) -> bool {
        use crate::jobs::task::{self, RequirementUpdate, TaskStatus};

        let scope_name = if scope == Scope::Room { "room" } else { "dm" };
        let mut candidates: Vec<_> = task::list(&self.data)
            .into_iter()
            .filter(|record| {
                !record.deleted
                    && record.source.from == asker
                    && record.scope == scope_name
                    && record.runner == runner
                    && matches!(
                        record.status,
                        TaskStatus::Queued | TaskStatus::Running | TaskStatus::Paused
                    )
                    && (task::similar_request(&record.original_request, text)
                        || record
                            .requirement_updates
                            .iter()
                            .any(|update| task::similar_request(&update.text, text)))
            })
            .collect();
        if candidates.len() != 1 {
            return false;
        }
        let record = candidates.pop().unwrap();
        let previous = record.clone();
        let update = RequirementUpdate {
            source: submission_id.to_string(),
            round: record.requirement_updates.len().saturating_add(1) as u32,
            text: text.to_string(),
            acceptance: String::new(),
        };
        let mut merged = match task::merge_requirement(&self.data, &record.id, update) {
            Ok(record) => record,
            Err(message) => {
                self.send_to(session, &ServerMsg::Err { message });
                return true;
            }
        };
        let mut related: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                !job.foreground
                    && !job.chat
                    && job.review_of.is_empty()
                    && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
            })
            .cloned()
            .collect();
        related.sort_by_key(|job| job.seq);

        if let Some(job) = related.iter().rev().find(|job| job.life == Life::Queued) {
            let id = job.id.clone();
            let old_text = job.text.clone();
            let old_goal = job.goal.clone();
            let queued = self.jobs.get_mut(&id).unwrap();
            queued.text = merged.goal.clone();
            queued.goal = merged.goal.clone();
            queued.priority = merged.priority;
            if let Err(message) = self.save_queue() {
                let queued = self.jobs.get_mut(&id).unwrap();
                queued.text = old_text;
                queued.goal = old_goal;
                queued.priority = record.priority;
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                self.send_to(session, &ServerMsg::Err { message });
                return true;
            }
            self.remember_job(&id, "queued", "");
        } else if let Some(job) = related.iter().rev().find(|job| job.life == Life::Inflight) {
            let mut flags = AskFlags::task(None);
            flags.parent = job.id.clone();
            flags.iter = job.iter.saturating_add(1);
            flags.loop_on = job.loop_on;
            flags.loop_max = job.loop_max;
            flags.loop_total = job.loop_total;
            flags.edit = job.edit;
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(merged.goal.clone());
            flags.priority = merged.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.submission_id = submission_id.to_string();
            let followup = format!(
                "同一任务新增要求：\n{text}\n\n完整任务目标：\n{}",
                merged.goal
            );
            if self
                .assign(
                    runner,
                    scope,
                    asker,
                    to.map(str::to_string),
                    followup,
                    flags,
                )
                .is_none()
            {
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                return true;
            }
        }

        let notice = format!("已并入 {}", record.id);
        let ts = now_ms();
        if scope == Scope::Room {
            self.note(&notice);
        } else {
            if let Some(peer) = to {
                self.push_dm(
                    asker,
                    peer,
                    Hist::Sys {
                        text: notice.clone(),
                        ts,
                    },
                );
                let message = ServerMsg::Sys { text: notice, ts };
                self.send_person(asker, &message);
                self.send_person(peer, &message);
            }
        }
        self.publish_tasks();
        true
    }

    pub(super) fn answer_task(
        &mut self,
        who: &str,
        answer: &crate::protocol::TaskAnswer,
    ) -> Result<(), crate::protocol::TaskAnswerError> {
        use crate::jobs::{control, task};
        let record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        // 已收取的同一提交可以重试，不受续接后的运行状态影响。
        if control::check_answer(&record, who, answer)? {
            self.schedule();
            self.publish_tasks();
            return Ok(());
        }
        let confirmation = record.confirmation.as_ref().unwrap();
        if self.jobs.values().any(|job| {
            !job.foreground
                && !job.chat
                && job.review_of.is_empty()
                && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
        }) {
            return Err("原任务仍在执行或排队，不能回答".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let parent = &confirmation.question.id;
        let source = rows
            .iter()
            .find(|row| &row.id == parent)
            .ok_or("任务链不完整")?;
        let progress = record.iteration.unwrap_or(crate::protocol::TaskIteration {
            current: source.iter.max(1),
            ..Default::default()
        });
        let option = answer.choice.as_ref().and_then(|id| {
            confirmation
                .question
                .options
                .iter()
                .find(|option| &option.id == id)
        });
        let mut text =
            control::resume_prompt(&record.id, &record.goal, &record.result, Some(&record));
        text.push_str(&format!(
            "\n\n原任务确认回答（task_id={}，question_id={}，version={}，submission_id={}）：\n问题：{}\n",
            record.id, answer.question_id, answer.version, answer.submission_id, confirmation.question.prompt,
        ));
        if let Some(option) = option {
            text.push_str(&format!("选择：{} — {}\n", option.id, option.label));
            if !option.cost.is_empty() {
                text.push_str(&format!("已确认代价：{}\n", option.cost));
            }
        }
        if !answer.text.trim().is_empty() {
            text.push_str(&format!("输入：{}\n", answer.text));
        }
        text.push_str(&format!(
            "原验收标准不变：{}\n仅按本次明确回答的范围续接；回答已接收不代表任务完成。",
            record.acceptance.join("；"),
        ));
        let reroute = rows
            .iter()
            .find(|row| row.id == record.id)
            .is_some_and(|root| source.from != root.from);
        let runner = if reroute {
            text.push_str(
                "\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；不要从头重跑。",
            );
            RUMI.to_string()
        } else {
            source.runner.clone()
        };
        control::answer(
            &self.data,
            who,
            answer,
            task::PendingContinuation {
                parent: parent.clone(),
                runner: runner.clone(),
                text,
                iter: progress.current.saturating_add(1),
                loop_on: true,
                loop_max: progress.budget,
                loop_total: progress.total,
                edit: crate::protocol::is_rumi(&runner) && self.editors.contains(who),
                rumi: crate::protocol::is_rumi(&runner),
                submission_id: answer.submission_id.clone(),
                to: (record.scope == "dm").then(|| record.runner.clone()),
                ..Default::default()
            },
        )?;
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn withdraw_task_answer(
        &mut self,
        who: &str,
        answer: &crate::protocol::TaskAnswer,
    ) -> Result<(), String> {
        use crate::jobs::task;
        let mut record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        if record.source.from != who {
            return Err("只能由原任务提出人撤回".into());
        }
        if record.deleted || record.status == task::TaskStatus::Cancelled {
            return Err("任务已删除或停止，不能撤回".into());
        }
        let confirmation = record.confirmation.as_ref().ok_or("该问题已处理")?;
        if confirmation.question.id != answer.question_id
            || confirmation.question.version != answer.version
        {
            return Err("问题已更新，不能撤回旧回复".into());
        }
        if confirmation.answer.as_ref() != Some(answer) {
            return Err("回复绑定不匹配，不能撤回".into());
        }
        if confirmation.withdrawn {
            return Ok(());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let matching: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.submission_id == answer.submission_id)
            .collect();
        // 与 launch 共用 Hub 锁；发出 Job 之前即视为执行开始，不猜远端是否已动手。
        if matching.iter().any(|job| job.life != Life::Queued)
            || rows
                .iter()
                .any(|row| row.submission_id == answer.submission_id && row.phase != "queued")
            || (matching.is_empty()
                && !record
                    .pending
                    .iter()
                    .any(|pending| pending.submission_id == answer.submission_id))
        {
            return Err("任务已执行，不能撤回".into());
        }
        let queued: Vec<_> = matching.iter().map(|job| job.id.clone()).collect();
        record.confirmation.as_mut().unwrap().withdrawn = true;
        for confirmation in record
            .steps
            .iter_mut()
            .flat_map(|step| &mut step.confirmations)
        {
            if confirmation.answer.as_ref() == Some(answer) {
                confirmation.withdrawn = true;
            }
        }
        record
            .pending
            .retain(|pending| pending.submission_id != answer.submission_id);
        record.status = if record.pending.is_empty() {
            task::TaskStatus::Paused
        } else {
            task::TaskStatus::Queued
        };
        record.result = "回复已撤回，旧链接已失效".into();
        record.updated_ms = now_ms();
        task::save(&self.data, &record).map_err(|error| {
            let message = format!("撤回保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })?;
        // 撤回标记是持久化提交点；即使队列清理失败，恢复和派发也会拒绝该提交。
        for id in queued {
            self.jobs.remove(&id);
        }
        if let Err(message) = self.save_queue() {
            self.review_error(who, &format!("撤回已保存，队列清理失败：{message}"));
        }
        task::append_log(
            &self.data,
            &record.id,
            "confirmation:withdraw",
            None,
            "",
            &answer.submission_id,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn control_task(
        &mut self,
        who: &str,
        id: &str,
        action: crate::protocol::TaskAction,
    ) -> Result<(), String> {
        use crate::protocol::TaskAction;
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = crate::jobs::task::view(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| task.id == id || task.job_id == id)
            .cloned()
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let held = live.as_ref().is_some_and(|id| self.jobs[id].held);
        if held && action == TaskAction::Delete {
            return Err("任务仍有暂停的待执行项，请先停止该任务再删除".into());
        }
        let alive = live.is_some() && !held;
        if let Some(id) = live {
            task.job_id = id;
            task.status = if held {
                "paused"
            } else if self.jobs[&task.job_id].life == Life::Inflight {
                "inflight"
            } else {
                "queued"
            }
            .into();
        }
        // 与 tasks 页一致：hub 里已没有的排队/执行任务按 paused 算（可删除）。
        let mut shown = task.clone();
        crate::jobs::task::pause_orphan(&mut shown, alive);
        let status = if action == TaskAction::Delete {
            &shown.status
        } else {
            &task.status
        };
        crate::jobs::control::check(action, status, alive)?;
        let rec = crate::jobs::task::load(&self.data, &task.id);
        if matches!(action, TaskAction::Resume | TaskAction::Start)
            && status != "cancelled"
            && rec
                .as_ref()
                .and_then(|rec| rec.confirmation.as_ref())
                .is_some_and(|confirmation| confirmation.answer.is_none())
        {
            return Err("请先回答进展区的待确认问题".into());
        }
        if matches!(action, TaskAction::Resume | TaskAction::Start)
            && status != "cancelled"
            && rec.as_ref().is_some_and(|record| {
                record
                    .confirmation
                    .as_ref()
                    .and_then(|confirmation| confirmation.answer.as_ref())
                    .is_some_and(|answer| {
                        record
                            .pending
                            .iter()
                            .any(|pending| pending.submission_id == answer.submission_id)
                    })
            })
        {
            if rec
                .as_ref()
                .is_some_and(|record| record.status == crate::jobs::task::TaskStatus::Paused)
            {
                crate::jobs::control::record(&self.data, &task.id, action, who, &task.job_id)?;
            }
            self.schedule();
            self.publish_tasks();
            return Ok(());
        }
        match action {
            TaskAction::Delete => {
                // 链上记 cleared（task_list / view / pending_tasks 都认），记录标 deleted；落盘后重启也不回来。
                let ts = now_ms();
                let mut ids = vec![task.job_id.clone()];
                if task.id != task.job_id {
                    ids.push(task.id.clone());
                }
                for job_id in &ids {
                    crate::jobs::persist_meta(
                        &self.data, job_id, "", "", "cleared", "", "", ts, "", 0, "", "", "",
                    );
                }
                if rec.is_none() {
                    crate::jobs::task::save(
                        &self.data,
                        &crate::jobs::task::TaskRecord {
                            id: task.id.clone(),
                            title: task.title.clone(),
                            runner: task.runner.clone(),
                            created_ms: ts,
                            ..Default::default()
                        },
                    )
                    .map_err(|error| format!("删除记录保存失败：{error}"))?;
                }
                crate::jobs::control::record(&self.data, &task.id, action, who, &task.job_id)?;
                self.publish_tasks();
            }
            TaskAction::Stop | TaskAction::Pause => {
                let queued: Vec<_> = self
                    .jobs
                    .values()
                    .filter(|job| {
                        job.life == Life::Queued
                            && (job.id == task.job_id
                                || crate::jobs::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id))
                    })
                    .cloned()
                    .collect();
                for job in &queued {
                    if action == TaskAction::Pause && job.id != task.job_id {
                        self.jobs.get_mut(&job.id).unwrap().held = true;
                    } else {
                        self.jobs.remove(&job.id);
                    }
                }
                let persist = self.save_queue().and_then(|()| {
                    crate::jobs::control::record(&self.data, &task.id, action, who, &task.job_id)
                });
                if let Err(error) = persist {
                    for job in queued {
                        self.jobs.insert(job.id.clone(), job);
                    }
                    self.save_queue()?;
                    return Err(error);
                }
                for job in &queued {
                    if !self.jobs.contains_key(&job.id) {
                        self.emit_terminal(job, Phase::Error, STOPPED.into());
                    }
                }
                if let Some(job) = self.jobs.get_mut(&task.job_id) {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_to(&host, &ServerMsg::Cancel { job_id });
                } else {
                    self.promote(&task.runner);
                }
                self.publish_tasks();
            }
            TaskAction::Resume | TaskAction::Start => {
                if held {
                    let ids: Vec<_> = self
                        .jobs
                        .values()
                        .filter(|job| {
                            job.held
                                && crate::jobs::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id)
                        })
                        .map(|job| job.id.clone())
                        .collect();
                    for id in &ids {
                        self.jobs.get_mut(id).unwrap().held = false;
                    }
                    let persist = self.save_queue().and_then(|()| {
                        crate::jobs::control::record(
                            &self.data,
                            &task.id,
                            action,
                            who,
                            &task.job_id,
                        )
                    });
                    if let Err(error) = persist {
                        for id in &ids {
                            self.jobs.get_mut(id).unwrap().held = true;
                        }
                        self.save_queue()?;
                        return Err(error);
                    }
                    self.schedule();
                    self.publish_tasks();
                    return Ok(());
                }
                let origin = crate::jobs::root(&rows, &task.job_id).ok_or("任务链不完整")?;
                let reroute = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .is_some_and(|row| !row.from.is_empty() && row.from != origin.from);
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = task.job_id.clone();
                let replay = matches!(
                    task.status.as_str(),
                    "paused" | "planned" | "queued" | "inflight"
                );
                let current = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .map_or(1, |row| row.iter.max(1));
                flags.iter = if replay {
                    current
                } else {
                    current.saturating_add(1)
                };
                let goal = rec
                    .as_ref()
                    .map_or(origin.task.as_str(), |record| record.goal.as_str());
                flags.goal = Some(goal.to_string());
                if let Some(record) = &rec {
                    if let Some(progress) = record.iteration {
                        flags.loop_max = progress.budget;
                        flags.loop_total = progress.total;
                        flags.iter = if replay {
                            progress.current
                        } else {
                            progress.current.saturating_add(1)
                        };
                    }
                    flags.priority = record.priority;
                    flags.resources = record.resources.clone();
                    flags.depends_on = record.depends_on.clone();
                }
                flags.edit = crate::protocol::is_rumi(&task.runner) && self.editors.contains(who);
                let text =
                    crate::jobs::control::resume_prompt(&task.id, goal, &task.result, rec.as_ref());
                let mut text = text;
                let runner = if reroute {
                    text.push_str(
                        "\n\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；按上面的续跑信息接着做，不要从头重跑。",
                    );
                    RUMI.to_string()
                } else {
                    task.runner.clone()
                };
                let (scope, peer, job_id) = (task.scope, task.peer.clone(), task.job_id.clone());
                let id = task.id.clone();
                if self
                    .assign(&runner, scope, who, peer, text, flags)
                    .is_none()
                {
                    return Err("执行者不在线，任务未恢复".into());
                }
                crate::jobs::control::record(&self.data, &id, action, who, &job_id)?;
            }
        }
        Ok(())
    }

    /// 关联续派/合并目标。返回值区分：普通挂链、目标已在本链内（无需改动）、
    /// 同一提出人跨链显式并入（本任务收尾，不再续跑）。
    pub(super) fn link_task(&self, job: &mut Job, id: &str) -> Result<Link, String> {
        if job.scope != Scope::Room {
            return Err("私信不能关联房间任务".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let owner = crate::jobs::root(&rows, &job.id).ok_or("当前任务链无法读取")?;
        let target = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("关联任务不存在")?;
        let origin = crate::jobs::root(&rows, id).ok_or("关联任务链无效")?;
        if target.scope != "room"
            || origin.from != owner.from
            || !matches!(target.kind.as_str(), "task" | "review" | "managed_task")
            || matches!(target.phase.as_str(), "cleared")
            || matches!(target.result.as_str(), STOPPED | "断线取消")
        {
            return Err("不能关联其他提出人、私信或已清空/停止的任务".into());
        }
        let mut cursor = target;
        loop {
            if cursor.phase == "cleared" {
                return Err("不能关联已清空的任务链".into());
            }
            if cursor.id == job.id {
                // 目标是自己的后代（追加要求挂成了子任务）：已在同一链内，按成功收尾。
                return Ok(Link::SameChain);
            }
            if cursor.parent.is_empty() {
                break;
            }
            cursor = rows
                .iter()
                .find(|row| row.id == cursor.parent)
                .ok_or("关联任务链无效")?;
        }
        let cross = owner.id != origin.id;
        let explicit = cross
            && !job.foreground
            && matches!(owner.kind.as_str(), "task" | "managed_task" | "review");
        if explicit {
            // 跨链只允许同一提出人显式并入未终态任务。
            use crate::jobs::task::TaskStatus;
            if crate::jobs::task::load(&self.data, &origin.id).is_some_and(|record| {
                record.deleted
                    || matches!(
                        record.status,
                        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled
                    )
            }) {
                return Err("不能并入已结束的任务".into());
            }
        }
        job.parent = id.to_string();
        job.task = true;
        job.managed |= origin.kind == "managed_task" || target.kind == "managed_task";
        if cross {
            let progress = crate::jobs::task::load(&self.data, &origin.id)
                .and_then(|record| record.iteration)
                .unwrap_or(crate::protocol::TaskIteration {
                    current: rows
                        .iter()
                        .filter(|row| {
                            row.kind != "review"
                                && crate::jobs::root(&rows, &row.id)
                                    .is_some_and(|root| root.id == origin.id)
                        })
                        .map(|row| row.iter)
                        .max()
                        .unwrap_or(1)
                        .max(1),
                    ..Default::default()
                });
            job.iter = progress.current;
            job.loop_total = progress.total;
            job.loop_max = progress.budget;
            job.goal = format!(
                "{}\n\n本次请求（不替代原验收标准）：\n{}",
                origin.task, job.goal,
            );
            if !job.foreground && !explicit {
                job.goal = crate::jobs::task::merge_requirement(
                    &self.data,
                    &origin.id,
                    crate::jobs::task::RequirementUpdate {
                        source: job.id.clone(),
                        round: job.iter,
                        text: job.text.clone(),
                        acceptance: String::new(),
                    },
                )?
                .goal;
            }
        }
        Ok(if explicit { Link::Merged } else { Link::Linked })
    }

    pub(super) fn queue_review(&mut self, job: &Job, phase: Phase, result: &str) {
        if let Some(reason) = crate::agent::job_loop::guard_reason(result) {
            self.record_guard(job, &reason);
            return;
        }
        if job.scope != Scope::Room || job.rumi || !job.task || self.reviews.contains_key(&job.id) {
            return;
        }
        let review_id = self
            .jobs
            .values()
            .find(|review| review.review_of == job.id)
            .map(|review| review.id.clone())
            .unwrap_or_default();
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let Some(origin) = crate::jobs::root(&rows, &job.id) else {
            self.review_error(&job.asker, "找不到原任务，结果未自动回传");
            return;
        };
        let asker = origin.from.clone();
        self.reviews.insert(
            job.id.clone(),
            ReviewEvent {
                asker: asker.clone(),
                runner: shown_runner(job),
                goal: job.goal.clone(),
                result: result.to_string(),
                phase: crate::jobs::phase_name(phase).into(),
                review_id,
            },
        );
        if let Err(error) = self.try_save() {
            self.review_error(&asker, &format!("回传事件保存失败：{error}"));
            return;
        }
        self.deliver_reviews();
    }

    pub(super) fn review_error(&mut self, asker: &str, message: &str) {
        crate::log_err(&self.data, message);
        self.send_person(
            asker,
            &ServerMsg::Err {
                message: message.to_string(),
            },
        );
    }

    pub(super) fn ack_review(&mut self, job: &Job) {
        if !self
            .reviews
            .get(&job.review_of)
            .is_some_and(|event| event.review_id == job.id)
        {
            return;
        }
        let event = self.reviews.remove(&job.review_of).unwrap();
        if let Err(error) = self.try_save() {
            let asker = event.asker.clone();
            self.reviews.insert(job.review_of.clone(), event);
            self.review_error(&asker, &format!("回传确认保存失败：{error}"));
        }
    }

    pub(super) fn deliver_reviews(&mut self) {
        if self.reviews.is_empty() || self.runner_host(RUMI).is_none() {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for (source, event) in self.reviews.clone() {
            if let Some(reason) = crate::agent::job_loop::guard_reason(&event.result) {
                self.record_guard_notice(&source, &event.runner, &reason);
                self.reviews.remove(&source);
                if let Err(error) = self.try_save() {
                    let asker = event.asker.clone();
                    self.reviews.insert(source, event);
                    self.review_error(&asker, &format!("守卫回传事件清理失败：{error}"));
                }
                continue;
            }
            if let Some(review_id) = self
                .jobs
                .values()
                .find(|job| job.review_of == source)
                .map(|job| job.id.clone())
            {
                if event.review_id != review_id {
                    self.reviews.get_mut(&source).unwrap().review_id = review_id;
                    if let Err(error) = self.try_save() {
                        self.reviews.get_mut(&source).unwrap().review_id = event.review_id.clone();
                        self.review_error(&event.asker, &format!("回传关联保存失败：{error}"));
                    }
                }
                continue;
            }
            if self.jobs.contains_key(&event.review_id) {
                continue;
            }
            if rows.iter().any(|row| {
                row.id == event.review_id
                    && (matches!(row.phase.as_str(), "accepted" | "blocked" | "cleared")
                        || (row.phase == "handoff"
                            && rows.iter().any(|child| child.parent == row.id))
                        || row.result == STOPPED)
            }) {
                self.reviews.remove(&source);
                self.save();
                continue;
            }
            if !event.review_id.is_empty() {
                crate::jobs::persist_meta(
                    &self.data,
                    &event.review_id,
                    "",
                    "",
                    "error",
                    "",
                    "断线取消",
                    now_ms(),
                    "",
                    0,
                    "",
                    "",
                    "",
                );
            }
            let text = serde_json::json!({
                "event": "task_result", "source_id": source, "from": event.runner,
                "asker": event.asker,
                "runner": event.runner, "goal": event.goal, "status": event.phase,
                "result": event.result,
            })
            .to_string();
            let mut flags = AskFlags::task(None);
            flags.parent = source.clone();
            flags.task = true;
            flags.managed = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: Some(source.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.edit = self.editors.contains(&event.asker);
            flags.review_of = source;
            flags.goal = Some(event.goal);
            self.assign(RUMI, Scope::Room, &event.asker, None, text, flags);
        }
    }

    pub(super) fn note(&mut self, text: &str) {
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.to_string(),
            ts,
        });
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts,
            },
            None,
        );
    }

    pub(super) fn record_guard(&mut self, job: &Job, reason: &str) {
        self.record_guard_notice(&job.id, &shown_runner(job), reason);
    }

    fn record_guard_notice(&mut self, source: &str, runner: &str, reason: &str) {
        let id = crate::jobs::task::owner(&self.data, source).unwrap_or_else(|| source.to_string());
        if crate::jobs::task::read_log(&self.data, &id)
            .iter()
            .any(|line| {
                line["event"] == "guard" && line["job_id"] == source && line["note"] == reason
            })
        {
            return;
        }
        crate::jobs::task::append_log(&self.data, &id, "guard", None, source, reason);
        self.note(&format!("{runner}：{reason}"));
    }

    pub(super) fn assign(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        mut flags: AskFlags,
    ) -> Option<String> {
        if flags.priority == crate::jobs::task::AUTO_PRIORITY {
            flags.priority = crate::jobs::task::infer_priority(&text);
        }
        let runner = if flags.rumi || crate::protocol::is_rumi(runner) {
            flags.rumi = true;
            RUMI
        } else {
            runner.trim()
        };
        let Some(host) = self.runner_host(runner) else {
            self.review_error(
                asker,
                &format!("无法解析执行 agent 或机器：{runner}；任务未入队"),
            );
            return None;
        };
        // Restore the chain's immutable plan, including explicit user resumptions.
        if !flags.parent.is_empty() && flags.review_of.is_empty() && !flags.foreground {
            if let Some(progress) = crate::jobs::task::owner(&self.data, &flags.parent)
                .and_then(|id| crate::jobs::task::load(&self.data, &id))
                .and_then(|record| record.iteration)
            {
                flags.loop_total = progress.total;
                flags.loop_max = progress.budget;
            } else if flags.loop_total.is_none() {
                flags.loop_max = crate::agent::job_loop::DEFAULT_MAX;
            }
        }
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let continue_parent = flags.continue_of.clone();
        let continue_watch = flags.watch.clone();
        let review_of = flags.review_of.clone();
        self.jobs.insert(
            job_id.clone(),
            Job {
                id: job_id.clone(),
                scope,
                asker: asker.to_string(),
                runner: runner.to_string(),
                host,
                to,
                goal: flags.goal.unwrap_or_else(|| text.clone()),
                text,
                sent_text: String::new(),
                images: flags.images,
                answer: String::new(),
                status: String::new(),
                execution: crate::protocol::ExecutionState::Running,
                life: Life::Queued,
                seq,
                edit: flags.edit,
                rumi: flags.rumi,
                watch: flags.watch,
                relay_path: flags.relay_path,
                loop_on: flags.loop_on,
                loop_max: flags.loop_max,
                loop_total: flags.loop_total,
                parent: flags.parent,
                iter: flags.iter.max(1),
                task: flags.task,
                review_of: flags.review_of,
                chat: flags.chat,
                isolated_stop: false,
                managed: flags.managed,
                submission_id: flags.submission_id,
                accepted_ms: now_ms(),
                foreground: flags.foreground,
                priority: flags.priority,
                resources: flags.resources,
                depends_on: flags.depends_on,
                held: false,
            },
        );
        if let Err(message) = self.save_queue() {
            self.jobs.remove(&job_id);
            self.send_person(asker, &ServerMsg::Err { message });
            return None;
        }
        if let Some(event) = self.reviews.get_mut(&review_of) {
            let previous = event.review_id.clone();
            event.review_id = job_id.clone();
            if let Err(error) = self.try_save() {
                self.jobs.remove(&job_id);
                if let Err(message) = self.save_queue() {
                    self.review_error(asker, &message);
                }
                self.reviews.get_mut(&review_of).unwrap().review_id = previous;
                self.review_error(asker, &format!("回传投递保存失败：{error}"));
                return None;
            }
        }
        self.remember_job(&job_id, "queued", "");
        let runner = shown_runner(self.jobs.get(&job_id).unwrap());
        self.update_status(&job_id, format!("{runner} 正在处理（排队中）"));
        if let Some(parent) = continue_parent {
            if let Some(watch) = continue_watch {
                let (scope, asker, runner_name, to) = {
                    let job = self.jobs.get(&job_id).unwrap();
                    (
                        job.scope,
                        job.asker.clone(),
                        shown_runner(job),
                        job.to.clone(),
                    )
                };
                self.send_to(
                    &watch,
                    &ServerMsg::Prog {
                        job_id: parent,
                        scope,
                        asker,
                        runner: runner_name,
                        to,
                        phase: Phase::Continue,
                        text: job_id.clone(),
                        ts: now_ms(),
                    },
                );
            }
        }
        self.schedule();
        Some(job_id)
    }

    pub(super) fn launch(&mut self, id: &str) {
        let record = crate::jobs::task::owner(&self.data, id)
            .and_then(|owner| crate::jobs::task::load(&self.data, &owner));
        if self.jobs.get(id).is_some_and(|job| {
            record.as_ref().is_some_and(|record| {
                crate::jobs::task::answer_withdrawn(record, &job.submission_id)
            })
        }) {
            return;
        }
        // A follow-up may have been queued before its predecessor declared the plan.
        if let Some(job) = self
            .jobs
            .get(id)
            .filter(|job| !job.foreground && job.review_of.is_empty())
        {
            if let Some(progress) = record.as_ref().and_then(|record| record.iteration) {
                let job_id = job.id.clone();
                let job = self.jobs.get_mut(&job_id).unwrap();
                job.loop_total = progress.total;
                job.loop_max = progress.budget;
            }
        }
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let queued = job.life == Life::Queued;
        let Some(host) = self.runner_host(if job.rumi { RUMI } else { &job.runner }) else {
            return;
        };
        if queued && !self.eligible(job) {
            return;
        }
        let runner = job.runner.clone();
        let voice = if job.chat {
            shown_runner(job)
        } else if host == runner || job.rumi {
            String::new()
        } else {
            runner.clone()
        };
        let scope = job.scope;
        let asker = job.asker.clone();
        let to = job.to.clone();
        let mut text = job.text.clone();
        let images = job.images.clone();
        let edit = job.edit;
        let rumi = job.rumi;
        let review = !job.review_of.is_empty();
        let chat = job.chat;
        let task = job.managed;
        let foreground = job.foreground;
        let iteration =
            (!chat && !review && !foreground).then_some(crate::protocol::TaskIteration {
                current: job.iter,
                total: job.loop_total,
                budget: job.loop_max,
            });
        if !chat {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let task_id = crate::jobs::root(&rows, id).map(|row| row.id.as_str());
            let cwd = self
                .mounts
                .get(&runner)
                .filter(|m| !m.cwd.is_empty())
                .map(|m| Path::new(&m.cwd));
            match crate::evidence::Store::new(&self.data).inject_for(
                cwd,
                &shown_runner(job),
                task_id,
                text.clone(),
            ) {
                Ok(injected) => text = injected,
                Err(error) => {
                    let message = format!("任务 {id} 证据索引读取失败：{error}");
                    crate::log_err(&self.data, &message);
                    self.send_person(
                        &asker,
                        &ServerMsg::Err {
                            message: message.clone(),
                        },
                    );
                    if let Some(job) = self.jobs.remove(id) {
                        self.settle(
                            job,
                            Phase::Error,
                            format!("{}{message}", crate::agent::copilot::STARTUP_FAILED),
                        );
                    }
                    return;
                }
            }
        }
        let mut transcript = self.transcript(scope, &asker, &runner);
        if scope == Scope::Room {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let owner = crate::jobs::root(&rows, id)
                .map(|row| row.from.as_str())
                .unwrap_or(&asker);
            let agents: Vec<_> = self
                .backend_rows()
                .into_iter()
                .map(|backend| {
                    let duty = if backend.name == RUMI {
                        None
                    } else {
                        crate::agent::backends::duty(&self.data, &backend.name)
                            .map(|body| crate::agent::prompt::clip_head(&body, 600))
                    };
                    serde_json::json!({"name": backend.name, "state": backend.state, "duty": duty})
                })
                .collect();
            let mut tasks = crate::jobs::room_tasks(&rows, owner, Some(&job.parent));
            tasks.retain(|task| task["id"] != id);
            transcript.push(Line {
                from: crate::agent::prompt::TASK_FROM.into(),
                text: serde_json::json!({
                    "request_id": id, "from": owner,
                    "related_task": job.parent, "goal": job.goal,
                    "iteration": iteration,
                    "checkpoint": record.as_ref().map(|record| &record.checkpoint),
                    "tasks": tasks, "agents": agents,
                })
                .to_string(),
            });
        } else if let Some(iteration) = iteration {
            transcript.push(Line {
                from: crate::agent::prompt::TASK_FROM.into(),
                text: serde_json::json!({
                    "iteration": iteration,
                    "checkpoint": record.as_ref().map(|record| &record.checkpoint),
                    "tasks": []
                })
                .to_string(),
            });
        }
        if let Some(job) = self.jobs.get_mut(id) {
            job.life = Life::Inflight;
            job.host = host.clone();
            job.sent_text = text.clone();
        }
        if queued {
            if let Err(message) = self.save_queue() {
                self.jobs.get_mut(id).unwrap().life = Life::Queued;
                self.send_person(&asker, &ServerMsg::Err { message });
                return;
            }
        }
        if queued {
            self.remember_job(id, "inflight", "");
        }
        let prior = String::new();
        let duty = if rumi {
            crate::agent::backends::duty(&self.data, RUMI).unwrap_or_default()
        } else if voice.is_empty() {
            String::new()
        } else {
            crate::agent::backends::duty(&self.data, &voice).unwrap_or_default()
        };
        self.update_status(
            id,
            format!(
                "{} 正在处理（准备处理 {}；等待接通）",
                shown_runner(self.jobs.get(id).unwrap()),
                crate::agent::copilot::one_line(&text)
            ),
        );
        self.send_to(
            &host,
            &ServerMsg::Job {
                job_id: id.to_string(),
                scope,
                asker,
                to,
                text,
                images,
                transcript,
                edit,
                rumi,
                review,
                voice,
                prior,
                duty,
                chat,
                task,
                foreground,
            },
        );
    }

    pub(super) fn promote(&mut self, _runner: &str) {
        if let Err(message) = self.save_queue() {
            self.note(&message);
            return;
        }
        self.schedule();
    }

    pub(super) fn emit_terminal(&mut self, job: &Job, phase: Phase, text: String) {
        self.emit_result(job, phase, text, crate::jobs::phase_name(phase));
    }

    fn emit_result(&mut self, job: &Job, phase: Phase, text: String, record_phase: &str) {
        self.archive(job, record_phase, &text);
        if !job.review_of.is_empty() && text.is_empty() {
            return;
        }
        self.publish_result(job, phase, text);
    }

    fn publish_result(&mut self, job: &Job, phase: Phase, mut text: String) {
        if job.task && job.review_of.is_empty() && matches!(phase, Phase::Accepted | Phase::Blocked)
        {
            if let Some(record) = crate::jobs::task::owner(&self.data, &job.id)
                .and_then(|id| crate::jobs::task::load(&self.data, &id))
            {
                let checks = crate::protocol::acceptance_checks(
                    &record.acceptance,
                    &record.acceptance_result,
                );
                if !checks.is_empty() {
                    text.push_str("\n核对：");
                    for check in checks {
                        text.push_str(&format!("\n{}", check.display()));
                    }
                } else if record.acceptance.iter().all(|item| item.trim().is_empty()) {
                    text.push_str("\n提示：当前任务未设置验收项，已跳过结构化核对。");
                }
            }
        }
        let watch = job.watch.clone();
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text,
                ts: now_ms(),
            },
            watch.as_deref(),
        );
    }

    fn emit_completed(&mut self, job: &Job, text: String) {
        self.archive(job, "done", &text);
        if !job.review_of.is_empty() {
            self.tell(job, Phase::Done, "");
            return;
        }
        // Done still releases the executor; Accepted replaces its dialogue with a scoped record.
        self.publish_result(job, Phase::Done, String::new());
        self.publish_result(
            job,
            Phase::Accepted,
            format!("{} 已完成", self.task_title(job)),
        );
    }

    /// 客户端/执行者断线。任务类 job 落成 paused（可续跑，不记 error）；
    /// 普通派发仍记「断线取消」，由客户端重连后重发，避免出现第二条链。
    /// 线上仍推 Error「断线取消」给在线客户端，旧客户端据此停止跟踪。
    pub(super) fn end_disconnected(&mut self, job: &Job) {
        if !(job.task || job.managed || !job.review_of.is_empty()) {
            self.emit_terminal(job, Phase::Error, DISCONNECTED.into());
            return;
        }
        // Prog 也会进 hist；ts 取在落盘之前，合并时同 id 以更晚/同时的 log/jobs 为准。
        let ts = now_ms();
        self.archive(job, "paused", crate::jobs::task::DISCONNECT_NOTE);
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase: Phase::Error,
                text: DISCONNECTED.into(),
                ts,
            },
            job.watch.as_deref(),
        );
    }

    /// `/stop` 和普通终态分开。停不进闭环。

    pub(super) fn finish_inflight(
        &mut self,
        host: &str,
        job_id: &str,
        phase: Phase,
        mut text: String,
    ) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        if phase == Phase::Done && text.is_empty() {
            text = job.answer.clone();
        }
        if let Some(reason) = crate::agent::job_loop::guard_reason(&text) {
            let job = job.clone();
            self.record_guard(&job, &reason);
            return;
        }
        let stop = phase == Phase::Error && text == STOPPED;
        let Some(job) = self.jobs.remove(job_id) else {
            return;
        };
        let runner = job.runner.clone();
        if stop && !job.chat {
            self.emit_terminal(&job, phase, text);
            self.ack_review(&job);
            self.promote(&runner);
            return;
        }
        self.settle(job, phase, text);
    }

    pub(super) fn settle(&mut self, mut job: Job, phase: Phase, full: String) {
        // A verbatim continuation prompt is not a new execution report.
        let full = if phase == Phase::Done
            && !job.foreground
            && job.review_of.is_empty()
            && !job.parent.is_empty()
            && (full.trim() == job.text.trim()
                || (!job.sent_text.is_empty() && full.trim() == job.sent_text.trim()))
        {
            String::new()
        } else {
            full
        };
        if let Some(reason) = crate::agent::job_loop::guard_reason(&full) {
            self.record_guard(&job, &reason);
            return;
        }
        if job.chat {
            self.emit_terminal(&job, phase, crate::agent::job_loop::progress_text(&full));
            self.promote(&job.runner);
            return;
        }
        if phase == Phase::Error && full.starts_with(crate::agent::copilot::STARTUP_FAILED) {
            self.emit_terminal(&job, phase, full.clone());
            self.queue_review(&job, phase, &full);
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        let mut relation_error = None;
        let mut merged_into = None;
        // A conversation answer must not become a terminal update of a live task.
        if !job.foreground {
            if let Ok(id) = crate::agent::job_loop::task_id(&full) {
                if !id.is_empty()
                    && id != job.parent
                    && !(id == job.id && crate::agent::job_loop::is_continuation(&full))
                {
                    match self.link_task(&mut job, &id) {
                        Ok(Link::Merged) => merged_into = Some(id),
                        Ok(Link::Linked | Link::SameChain) => {}
                        Err(error) => relation_error = Some(error),
                    }
                }
            }
        }
        let marked = crate::agent::job_loop::has_marker(&full);
        let short_conversation = job.foreground
            && !job.task
            && !marked
            && crate::agent::job_loop::is_short_conversation(&job.text);
        if !short_conversation && job.review_of.is_empty() && !job.foreground {
            match crate::agent::job_loop::planned_total(&full, job.iter, job.loop_total) {
                Ok(total) => job.loop_total = total,
                Err(reason) => relation_error = Some(reason),
            }
            match crate::agent::job_loop::checkpoint(&full) {
                Ok(Some(checkpoint)) => {
                    if let Some(mut record) = crate::jobs::task::owner(&self.data, &job.id)
                        .and_then(|id| crate::jobs::task::load(&self.data, &id))
                    {
                        record.checkpoint = checkpoint;
                        if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                            let message = format!("迭代断点保存失败：{error}");
                            self.review_error(&job.asker, &message);
                            relation_error = Some(message);
                        }
                    }
                }
                Ok(None) => {}
                Err(message) => {
                    self.review_error(&job.asker, &message);
                    relation_error = Some(message);
                }
            }
        }
        let relation_invalid = relation_error.is_some();
        let verdict = relation_error
            .map(|reason| crate::agent::job_loop::Verdict::Blocked { reason })
            .or_else(|| {
                (phase == Phase::Done && short_conversation)
                    .then_some(crate::agent::job_loop::Verdict::Pass)
            })
            .unwrap_or_else(|| {
                let source_status = if job.review_of.is_empty() {
                    None
                } else {
                    crate::agent::job_loop::task_result_status(&job.text)
                };
                let source_status = source_status.as_deref();
                crate::agent::job_loop::review(&crate::agent::job_loop::Input {
                    failed: phase == Phase::Error,
                    text: &full,
                    loop_on: job.loop_on,
                    task: !job.foreground
                        && job.review_of.is_empty()
                        && (job.task || crate::agent::job_loop::is_task(&full)),
                    review: !job.review_of.is_empty(),
                    source_status,
                })
            });
        // 显式并入后本任务到此收尾：不续跑、不转交，也不因关联标 blocked。
        let verdict = match (&merged_into, verdict) {
            (
                Some(_),
                crate::agent::job_loop::Verdict::Continue { .. }
                | crate::agent::job_loop::Verdict::Handoff { .. }
                | crate::agent::job_loop::Verdict::Blocked { .. },
            ) => crate::agent::job_loop::Verdict::Pass,
            (_, verdict) => verdict,
        };
        if let Some(id) = &merged_into {
            self.note(&format!("{} 已并入 {id}", job.id));
        }
        let runner = job.runner.clone();
        job.task |= (!job.foreground && job.managed)
            || (!short_conversation && crate::agent::job_loop::is_task(&full))
            || matches!(
                verdict,
                crate::agent::job_loop::Verdict::Continue { .. }
                    | crate::agent::job_loop::Verdict::Handoff { .. }
                    | crate::agent::job_loop::Verdict::Blocked { .. }
            );
        if job.foreground && crate::agent::job_loop::task_id(&full).is_ok_and(|id| !id.is_empty()) {
            job.task = false;
        }
        let mut verdict = verdict;
        let mut verification_checked = false;
        if phase == Phase::Done
            && job.task
            && !job.foreground
            && job.review_of.is_empty()
            && merged_into.is_none()
            && !relation_invalid
        {
            if let Some(mut rec) = crate::jobs::task::owner(&self.data, &job.id)
                .and_then(|id| crate::jobs::task::load(&self.data, &id))
            {
                verification_checked = true;
                verdict = crate::agent::job_loop::verification_verdict(&mut rec, &full, verdict);
                if let crate::agent::job_loop::Verdict::Continue { checkpoint, .. } = &verdict {
                    rec.checkpoint = checkpoint.clone();
                }
                if let Err(error) = crate::jobs::task::save(&self.data, &rec) {
                    let reason = format!("逐条核对结果保存失败：{error}");
                    crate::log_err(&self.data, &reason);
                    verdict = crate::agent::job_loop::Verdict::Blocked { reason };
                }
            } else if matches!(
                verdict,
                crate::agent::job_loop::Verdict::Accept | crate::agent::job_loop::Verdict::Pass
            ) {
                crate::log_err(
                    &self.data,
                    &format!(
                        "任务 {} 缺少核对记录，跳过结构化核对门禁并按当前判定收口",
                        job.id
                    ),
                );
            }
        }
        if verification_checked
            || matches!(verdict, crate::agent::job_loop::Verdict::Blocked { .. })
            || (phase == Phase::Done
                && matches!(
                    verdict,
                    crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
                ))
        {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let task_id = crate::jobs::root(&rows, &job.id).map(|row| row.id.as_str());
            if let Err(error) = crate::evidence::Store::new(&self.data).writeback_task(
                &job.id,
                &shown_runner(&job),
                task_id,
                &full,
            ) {
                let message = format!("任务 {} 证据回写失败：{error}", job.id);
                crate::log_err(&self.data, &message);
                self.send_person(
                    &job.asker,
                    &ServerMsg::Err {
                        message: message.clone(),
                    },
                );
                if verification_checked {
                    verdict = crate::agent::job_loop::Verdict::Blocked { reason: message };
                }
            }
        }
        match verdict {
            crate::agent::job_loop::Verdict::Pass => {
                let shown = terminal_line(
                    &job,
                    &crate::agent::job_loop::progress_text(&full),
                    "已完成",
                );
                if merged_into.is_some() {
                    self.emit_result(&job, phase, shown, "merged");
                } else if phase == Phase::Done && job.task {
                    self.emit_completed(&job, shown);
                } else {
                    self.emit_terminal(&job, phase, shown);
                }
                let relayed = phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Accept => {
                let allow_acceptance_line = phase == Phase::Done
                    && job.task
                    && job.review_of.is_empty()
                    && crate::jobs::task::owner(&self.data, &job.id)
                        .and_then(|id| crate::jobs::task::load(&self.data, &id))
                        .map_or(true, |rec| {
                            rec.status != crate::jobs::task::TaskStatus::Done
                        });
                let shown = if allow_acceptance_line {
                    terminal_line(&job, &full, "已验收")
                } else {
                    let progress = crate::agent::job_loop::progress_text(&full);
                    progress
                };
                if phase == Phase::Done && job.task {
                    self.emit_completed(&job, shown);
                } else {
                    self.emit_terminal(&job, phase, shown);
                }
                if job.loop_on || job.task {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, "");
                }
                let relayed = !marked
                    && phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Continue { task, checkpoint } => {
                let shown = {
                    let progress = crate::agent::job_loop::progress_text(&full);
                    if progress.trim().is_empty() {
                        crate::agent::job_loop::progress_text(&task)
                    } else {
                        progress
                    }
                };
                self.emit_result(&job, phase, shown, "continue");
                self.spawn_continue(&job, &task, &full, &checkpoint);
            }
            crate::agent::job_loop::Verdict::Handoff { to, task } => {
                let shown = {
                    let progress = crate::agent::job_loop::progress_text(&full);
                    if progress.trim().is_empty() {
                        crate::agent::job_loop::progress_text(&task)
                    } else {
                        progress
                    }
                };
                self.emit_result(&job, phase, shown, "handoff");
                self.handoff(&job, &to, &task, &full);
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Blocked { reason } => {
                let duplicate = !job.review_of.is_empty()
                    && crate::jobs::query(
                        &self.data,
                        &crate::jobs::JobQuery {
                            id: Some(job.review_of.clone()),
                            limit: 1,
                        },
                    )
                    .iter()
                    .any(|row| row.phase == "blocked");
                if duplicate {
                    self.archive(&job, "blocked", &reason);
                    self.ack_review(&job);
                    self.promote(&runner);
                    return;
                }
                // 保留执行结束信号，卡点正文只留在任务详情。
                self.emit_result(&job, phase, String::new(), "blocked");
                self.mark_blocked(&job, &reason);
                let question = crate::agent::job_loop::question(&full);
                let owner = crate::jobs::task::owner(&self.data, &job.id);
                match question {
                    Ok(question) => {
                        if let Some(mut record) = owner
                            .as_deref()
                            .and_then(|id| crate::jobs::task::load(&self.data, id))
                        {
                            crate::jobs::task::archive_confirmation(&mut record);
                            let step = crate::jobs::task::confirmation_step(&record);
                            record.confirmation = question.map(|mut question| {
                                // 每轮问题版本由 Hub 分配，不信任模型生成的ID。
                                question.id = job.id.clone();
                                question.version = job.id.clone();
                                crate::protocol::TaskConfirmation {
                                    withdrawn: false,
                                    step,
                                    question,
                                    answer: None,
                                }
                            });
                            if record.confirmation.is_some() {
                                crate::jobs::task::bind_confirmation(&mut record);
                            }
                            if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                                self.review_error(
                                    &job.asker,
                                    &format!("确认问题保存失败：{error}"),
                                );
                            }
                            self.publish_tasks();
                        }
                    }
                    Err(error) => {
                        if let Some(mut record) = owner
                            .as_deref()
                            .and_then(|id| crate::jobs::task::load(&self.data, id))
                        {
                            crate::jobs::task::archive_confirmation(&mut record);
                            record.confirmation = None;
                            if let Err(save_error) = crate::jobs::task::save(&self.data, &record) {
                                self.review_error(
                                    &job.asker,
                                    &format!("失效确认问题保存失败：{save_error}"),
                                );
                            }
                            self.publish_tasks();
                        }
                        self.review_error(&job.asker, &error);
                    }
                }
                // 评审自身卡住不再二次 queue_review，避免 review→blocked→review 闭环。
                if job.review_of.is_empty() {
                    self.queue_review(&job, Phase::Blocked, &full);
                }
                self.ack_review(&job);
            }
            crate::agent::job_loop::Verdict::Error { reason } => {
                self.emit_terminal(
                    &job,
                    Phase::Error,
                    crate::agent::job_loop::progress_text(&reason),
                );
                self.ack_review(&job);
            }
        }
        self.promote(&runner);
    }

    fn followup_source(&self, job: &Job, full: &str) -> Result<Job, String> {
        let mut linked = job.clone();
        if job.foreground {
            let id = crate::agent::job_loop::task_id(full)?;
            if !id.is_empty() {
                if id == job.id {
                    linked.task = true;
                } else {
                    self.link_task(&mut linked, &id)?;
                }
                if let Some(owner) = crate::jobs::task::owner(&self.data, &id) {
                    let record = crate::jobs::task::merge_requirement(
                        &self.data,
                        &owner,
                        crate::jobs::task::RequirementUpdate {
                            source: job.id.clone(),
                            round: job.iter,
                            text: job.goal.clone(),
                            acceptance: String::new(),
                        },
                    )?;
                    linked.goal = record.goal;
                    linked.priority = record.priority;
                    linked.resources = record.resources;
                    linked.depends_on = record.depends_on;
                }
            }
        }
        if !job.review_of.is_empty() {
            if let Some(progress) = crate::jobs::task::owner(&self.data, &job.review_of)
                .and_then(|id| crate::jobs::task::load(&self.data, &id))
                .and_then(|record| record.iteration)
            {
                linked.iter = progress.current;
                linked.loop_total = progress.total;
                linked.loop_max = progress.budget;
            }
        }
        Ok(linked)
    }

    pub(super) fn spawn_continue(
        &mut self,
        job: &Job,
        task: &str,
        full: &str,
        checkpoint: &crate::agent::job_loop::Checkpoint,
    ) {
        let source = job;
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        let job = &linked;
        if self.runner_host(&job.runner).is_none() {
            self.mark_blocked(job, "执行者不在，没法继续");
            self.queue_review(job, Phase::Blocked, "执行者不在，没法继续");
            self.ack_review(job);
            return;
        }
        let parent = if job.foreground && !job.parent.is_empty() {
            job.parent.clone()
        } else {
            job.id.clone()
        };
        // 同一源任务已有未完成续派时不再叠加（防双 continue），不挡兄弟链/评审真续派。
        if self.jobs.values().any(|active| {
            active.parent == source.id && matches!(active.life, Life::Queued | Life::Inflight)
        }) {
            self.mark_blocked(source, "同链已有未完成续派，不再叠加");
            self.ack_review(source);
            return;
        }
        let owner = crate::jobs::task::owner(&self.data, &parent);
        let mut goal = job.goal.clone();
        if let Some(id) = &owner {
            if let Some(record) = crate::jobs::task::load(&self.data, id) {
                goal = record.goal;
            }
        }
        self.archive(
            source,
            if job.foreground && !job.parent.is_empty() {
                "accepted"
            } else {
                "continue"
            },
            "",
        );
        let next = crate::agent::job_loop::continuation_task(
            &goal,
            task,
            full,
            checkpoint,
            job.iter.saturating_add(1),
        );
        let mut flags = AskFlags::task(job.watch.clone());
        flags.edit = job.edit;
        flags.rumi = job.rumi;
        flags.relay_path = job.relay_path.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.loop_total = job.loop_total;
        flags.parent = parent.clone();
        flags.submission_id = job.submission_id.clone();
        flags.iter = job.iter.saturating_add(1);
        flags.task = job.task;
        flags.managed = job.managed;
        flags.review_of = job.review_of.clone();
        flags.continue_of = Some(job.id.clone());
        flags.goal = Some(goal);
        flags.priority = job.priority;
        flags.resources = job.resources.clone();
        flags.depends_on = job.depends_on.clone();
        if let Some(id) = owner {
            if self.jobs.values().any(|active| {
                !active.foreground
                    && !active.chat
                    && crate::jobs::task::owner(&self.data, &active.id).as_deref() == Some(&id)
            }) {
                let Some(mut record) = crate::jobs::task::load(&self.data, &id) else {
                    self.review_error(&source.asker, "续派任务记录无法读取");
                    return;
                };
                record.pending.push(crate::jobs::task::PendingContinuation {
                    parent,
                    runner: job.runner.clone(),
                    text: next,
                    iter: flags.iter,
                    loop_on: flags.loop_on,
                    loop_max: flags.loop_max,
                    loop_total: flags.loop_total,
                    watch: flags.watch,
                    relay_path: flags.relay_path,
                    edit: flags.edit,
                    rumi: flags.rumi,
                    review_of: flags.review_of,
                    submission_id: flags.submission_id,
                    to: job.to.clone(),
                });
                record.status = crate::jobs::task::TaskStatus::Running;
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("续派待办保存失败：{error}"));
                }
                self.publish_tasks();
                return;
            }
        }
        self.assign(
            &job.runner,
            job.scope,
            &job.asker,
            job.to.clone(),
            next,
            flags,
        );
    }

    pub(super) fn handoff(&mut self, job: &Job, to: &str, task: &str, full: &str) {
        let Some(target) = canon_agent(to) else {
            self.mark_blocked(job, "交接目标无效");
            self.queue_review(job, Phase::Blocked, "交接目标无效");
            return;
        };
        let sender = shown_runner(job);
        if target == RUMI && !job.rumi && job.scope == Scope::Room {
            self.archive(job, "handoff", task);
            self.queue_review(job, Phase::Handoff, full);
            return;
        }
        if target == sender || job.relay_path.iter().any(|name| name == &target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return;
        }
        if self.runner_host(&target).is_none() {
            let why = crate::agent::backends::offline_reason(&target, self.counts(&target));
            self.mark_blocked(job, &why);
            self.queue_review(job, Phase::Blocked, &why);
            return;
        }
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        self.archive(job, "handoff", &format!("{target} {task}"));
        self.tell(job, Phase::Handoff, &format!("交给 {target}"));
        let mut path = job.relay_path.clone();
        path.push(sender.clone());
        self.note(&dispatch_notice(&sender, &format!("[{}] {task}", job.id)));
        let mut flags = AskFlags::task(None);
        flags.relay_path = path;
        flags.parent = if job.foreground && !linked.parent.is_empty() {
            linked.parent.clone()
        } else {
            job.id.clone()
        };
        flags.loop_on = true;
        flags.loop_max = job.loop_max;
        flags.loop_total = linked.loop_total;
        flags.iter = linked.iter.saturating_add(1);
        flags.task = linked.task;
        flags.managed = linked.managed;
        flags.goal = Some(linked.goal.clone());
        flags.priority = linked.priority;
        flags.resources = linked.resources.clone();
        flags.depends_on = linked.depends_on.clone();
        let prompt = handoff_prompt(&job.id, &sender, &job.text, task);
        self.assign(&target, Scope::Room, &sender, None, prompt, flags);
    }

    pub(super) fn mark_blocked(&mut self, job: &Job, reason: &str) {
        self.archive(job, "blocked", reason);
        self.note(&format!("{} 待确认", self.task_title(job)));
        self.publish_result(job, Phase::Blocked, reason.to_string());
    }

    fn task_title(&self, job: &Job) -> String {
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let root = crate::jobs::root(&rows, &job.id);
        crate::jobs::task::view(&self.data, &rows, &job.asker)
            .into_iter()
            .find(|task| root.is_some_and(|root| task.id == root.id))
            .map(|task| task.title)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| {
                crate::agent::prompt::clip_head(job.goal.lines().next().unwrap_or(&job.id), 200)
            })
    }

    /// 只打给静默派发方。房间正文仍是 Done / Error 那一行。

    pub(super) fn tell(&mut self, job: &Job, phase: Phase, text: &str) {
        let Some(watch) = job.watch.as_deref() else {
            return;
        };
        self.send_to(
            watch,
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: text.to_string(),
                ts: now_ms(),
            },
        );
    }

    pub(super) fn relay_answer(&mut self, job: &Job, text: &str) -> bool {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return false;
        };
        let mut names = self.agents();
        names.extend(["rumi".to_string(), "copilot".to_string()]);
        names.extend(self.mounts.keys().cloned());
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        names.dedup();
        let separator = |c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c);
        let Some((target, body)) = names.iter().find_map(|name| {
            let rest = address.strip_prefix(name.as_str())?;
            if !rest.is_empty() && !rest.starts_with(separator) {
                return None;
            }
            let target = if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            };
            Some((target.to_string(), rest.trim_start_matches(separator)))
        }) else {
            return false;
        };
        let sender = shown_runner(job);
        if body.is_empty() {
            return false;
        }
        if target == sender {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if target == RUMI && !job.rumi && job.task {
            self.queue_review(job, Phase::Done, text);
            return true;
        }
        if job.relay_path.contains(&target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if self.runner_host(&target).is_none() {
            self.note(&format!(
                "{sender} → {target} 未派发：{}",
                crate::agent::backends::offline_reason(&target, self.counts(&target))
            ));
            return false;
        }
        let mut relay_path = job.relay_path.clone();
        relay_path.push(sender.clone());
        let mut flags = AskFlags::task(None);
        flags.relay_path = relay_path;
        flags.parent = job.id.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.loop_total = job.loop_total;
        flags.iter = job.iter.saturating_add(1);
        flags.task = job.task;
        flags.managed = job.managed;
        self.note(&dispatch_notice(&sender, body));
        self.assign(&target, Scope::Room, &sender, None, body.to_string(), flags)
            .is_some()
    }

    pub(super) fn publish(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        let ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } = msg
        else {
            return;
        };
        let hist = Hist::Prog {
            job_id: job_id.clone(),
            scope: *scope,
            asker: asker.clone(),
            runner: runner.clone(),
            to: to.clone(),
            phase: *phase,
            text: text.clone(),
            ts: *ts,
        };
        if *scope == Scope::Room {
            self.push_room(hist);
        } else if let Some(other) = to.as_deref().or(Some(asker.as_str())) {
            self.push_dm(asker, other, hist);
        }
        self.relay_prog(msg, watch);
    }
}

/// 转交给下一棒的完整 prompt：交接说明 + 来源引用 + 原任务全文。不截断。
pub(super) fn handoff_prompt(
    source_id: &str,
    sender: &str,
    source_text: &str,
    task: &str,
) -> String {
    let mut out = task.trim().to_string();
    out.push_str(&format!(
        "\n\n---\n来源任务：{source_id}（来自 {sender}）\n回溯全文：rumi jobs show {source_id}"
    ));
    let original = source_text.trim();
    if !original.is_empty() && original != task.trim() {
        out.push_str("\n原任务全文：\n");
        out.push_str(original);
    }
    out
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[tokio::test]
    async fn foreground_checkpoint_is_not_a_merged_acceptance_check() {
        use crate::jobs::task;

        let data = std::env::temp_dir().join(format!("rumi-merge-checkpoint-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner.clients.insert("owner".into(), Outbox::new());
            let mut ids = Vec::new();
            for (runner, foreground, text) in [
                ("worker", false, "原任务目标"),
                ("dialogue", true, "新增边界要求"),
            ] {
                inner.clients.insert(runner.into(), Outbox::new());
                let mut flags = AskFlags::task(None);
                flags.managed = !foreground;
                flags.foreground = foreground;
                flags.loop_on = false;
                ids.push(
                    inner
                        .assign(runner, Scope::Room, "owner", None, text.into(), flags)
                        .unwrap(),
                );
            }
            let mut original = task::load(&data, &ids[0]).unwrap();
            original.acceptance = vec!["原验收".into()];
            task::save(&data, &original).unwrap();
            let job = inner.jobs[&ids[1]].clone();
            let checkpoint = crate::agent::job_loop::Checkpoint {
                acceptance: "完成原链并给出结构化结果".into(),
                pending: vec!["尚未完成的边界验证".into()],
                ..Default::default()
            };
            let full = format!(
                "RUMI_LOOP {}",
                serde_json::json!({
                    "decision": "continue",
                    "task_id": ids[0],
                    "task": "继续边界验证",
                    "checkpoint": checkpoint,
                })
            );
            let linked = inner.followup_source(&job, &full).unwrap();
            assert_eq!(linked.parent, original.id);
            assert!(linked.goal.contains(&original.goal));
            assert!(linked.goal.contains("新增边界要求"));
            let merged = task::load(&data, &original.id).unwrap();
            assert_eq!(merged.acceptance, original.acceptance);
            assert_eq!(merged.requirement_updates.len(), 1);
            assert!(merged.requirement_updates[0].acceptance.is_empty());
            assert_eq!(merged.requirement_updates[0].text, job.goal);
            assert_eq!(
                crate::agent::job_loop::checkpoint(&full).unwrap(),
                Some(checkpoint)
            );
            let after = task::on_plan_update(
                &data,
                &original.id,
                "worker",
                None,
                Some(&crate::protocol::PlanMeta {
                    acceptance: original.acceptance.clone(),
                    ..Default::default()
                }),
            )
            .unwrap();
            assert_eq!(after.acceptance, original.acceptance);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[cfg(test)]
mod pause_tests {
    use super::*;
    use crate::protocol::TaskAction;

    fn submit(inner: &mut Inner, runner: &str) -> String {
        inner
            .clients
            .entry(runner.into())
            .or_insert_with(Outbox::new);
        let mut flags = AskFlags::task(None);
        flags.managed = true;
        flags.loop_on = false;
        inner
            .assign(runner, Scope::Room, "owner", None, "暂停测试".into(), flags)
            .unwrap()
    }

    fn snapshot(inner: &Inner, id: &str) -> crate::protocol::Task {
        let outbox = &inner.clients["owner"];
        outbox.inner.lock().unwrap().q.clear();
        inner.send_tasks("owner");
        let queue = outbox.inner.lock().unwrap();
        let frame = &queue.q.back().unwrap().frame;
        let msg: ServerMsg = serde_json::from_slice(&frame[4..]).unwrap();
        let ServerMsg::Tasks { tasks, .. } = msg else {
            panic!("expected tasks snapshot");
        };
        tasks.into_iter().find(|task| task.id == id).unwrap()
    }

    #[tokio::test]
    async fn cancelled_start_preserves_progress_and_isolates_old_receipts() {
        use crate::jobs::task::{self, TaskStatus};
        use crate::protocol::{StepStatus, TaskStep};

        for queued in [false, true] {
            let data = std::env::temp_dir().join(format!("rumi-restart-{}", nid()));
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            {
                let mut inner = hub.inner.lock().await;
                inner.clients.insert("owner".into(), Outbox::new());
                if queued {
                    for runner in ["busy-a", "busy-b", "busy-c"] {
                        submit(&mut inner, runner);
                    }
                }
                let id = submit(&mut inner, "worker");
                let mut before = task::load(&data, &id).unwrap();
                before.acceptance = vec!["原验收".into()];
                before.cursor = 2;
                before.steps = vec![
                    TaskStep {
                        n: 1,
                        title: "已完成".into(),
                        status: StepStatus::Done,
                        summary: "完成证据".into(),
                        ..Default::default()
                    },
                    TaskStep {
                        n: 2,
                        title: "待完成".into(),
                        ..Default::default()
                    },
                ];
                before.checkpoint.acceptance = "原检查点".into();
                task::save(&data, &before).unwrap();
                inner.control_task("owner", &id, TaskAction::Stop).unwrap();
                if !queued {
                    assert!(inner.control_task("owner", &id, TaskAction::Start).is_err());
                    inner.finish_inflight("worker", &id, Phase::Error, STOPPED.into());
                }
                assert_eq!(snapshot(&inner, &id).status, "cancelled");
                inner.schedule();
                assert!(inner.task_job(&id).unwrap().is_none(), "取消后不自动派发");
                assert!(inner
                    .control_task("owner", &id, TaskAction::Resume)
                    .is_err());
                let mut stopped = task::load(&data, &id).unwrap();
                stopped.confirmation = Some(crate::protocol::TaskConfirmation {
                    step: 2,
                    withdrawn: false,
                    answer: None,
                    question: crate::protocol::TaskQuestion {
                        id: "cancelled-question".into(),
                        version: "v1".into(),
                        prompt: "旧问题".into(),
                        allow_input: true,
                        ..Default::default()
                    },
                });
                task::save(&data, &stopped).unwrap();
                let old_answer = crate::protocol::TaskAnswer {
                    task_id: id.clone(),
                    question_id: "cancelled-question".into(),
                    version: "v1".into(),
                    submission_id: "old-answer".into(),
                    choice: None,
                    text: "旧回答不能恢复执行".into(),
                };
                assert!(
                    crate::jobs::control::check_answer(&stopped, "owner", &old_answer).is_err()
                );
                let worker = inner.clients.remove("worker").unwrap();
                assert!(inner.control_task("owner", &id, TaskAction::Start).is_err());
                assert_eq!(task::load(&data, &id).unwrap(), stopped);
                inner.clients.insert("worker".into(), worker);
                let tmp = data.join("log/queue.json.tmp");
                std::fs::create_dir(&tmp).unwrap();
                assert!(inner.control_task("owner", &id, TaskAction::Start).is_err());
                assert_eq!(task::load(&data, &id).unwrap(), stopped);
                assert!(inner.task_job(&id).unwrap().is_none());
                std::fs::remove_dir(&tmp).unwrap();

                inner.control_task("owner", &id, TaskAction::Start).unwrap();
                let restarted = snapshot(&inner, &id);
                assert_ne!(restarted.job_id, id);
                assert_eq!(restarted.status, if queued { "queued" } else { "inflight" });
                let job = &inner.jobs[&restarted.job_id];
                assert_eq!(job.parent, id);
                assert!(job.text.contains("从第 2 步开始"));
                assert!(job.text.contains("✓ 1. 已完成 — 完成证据"));
                let after = task::load(&data, &id).unwrap();
                assert_eq!(
                    after.status,
                    if queued {
                        TaskStatus::Queued
                    } else {
                        TaskStatus::Running
                    }
                );
                assert_eq!(after.steps, before.steps);
                assert_eq!(after.cursor, before.cursor);
                assert_eq!(after.goal, before.goal);
                assert_eq!(after.original_request, before.original_request);
                assert_eq!(after.acceptance, before.acceptance);
                assert_eq!(after.checkpoint, before.checkpoint);
                assert!(after.confirmation.is_none());
                assert!(crate::jobs::control::check_answer(&after, "owner", &old_answer).is_err());
                assert_eq!(after.jobs, [id.clone(), restarted.job_id.clone()]);
                assert!(inner.control_task("owner", &id, TaskAction::Start).is_err());
                assert!(inner
                    .control_task("owner", &restarted.job_id, TaskAction::Start)
                    .is_err());
                for (phase, text) in [(Phase::Error, STOPPED), (Phase::Done, "旧执行结果")] {
                    inner.finish_inflight("worker", &id, phase, text.into());
                    assert_eq!(task::load(&data, &id).unwrap(), after);
                    assert!(inner.jobs.contains_key(&restarted.job_id));
                }
                assert!(task::read_log(&data, &id)
                    .iter()
                    .any(|e| e["event"] == "control:stop"));
                assert!(task::read_log(&data, &id)
                    .iter()
                    .any(|e| e["event"] == "control:start"));
                if queued {
                    let restored = super::super::scheduler::load_queue(&data).unwrap();
                    assert!(restored.contains_key(&restarted.job_id));
                }
                inner.control_task("owner", &id, TaskAction::Stop).unwrap();
                if !queued {
                    inner.finish_inflight(
                        "worker",
                        &restarted.job_id,
                        Phase::Error,
                        STOPPED.into(),
                    );
                }
                inner
                    .control_task("owner", &id, TaskAction::Delete)
                    .unwrap();
                assert!(inner.control_task("owner", &id, TaskAction::Start).is_err());
                assert!(task::load(&data, &id).unwrap().deleted);
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn manual_pause_is_visible_before_ack_and_preserved_after_ack_and_reopen() {
        for queued in [false, true] {
            let data = std::env::temp_dir().join(format!("rumi-pause-{}", nid()));
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            {
                let mut inner = hub.inner.lock().await;
                inner.clients.insert("owner".into(), Outbox::new());
                if queued {
                    for runner in ["busy-a", "busy-b", "busy-c"] {
                        submit(&mut inner, runner);
                    }
                }
                let id = submit(&mut inner, "worker");
                assert_eq!(inner.jobs[&id].life == Life::Queued, queued);
                let before = crate::jobs::task::load(&data, &id).unwrap();
                inner.control_task("owner", &id, TaskAction::Pause).unwrap();
                let shown = snapshot(&inner, &id);
                assert_eq!(shown.status, "paused");
                assert_eq!(shown.result, "owner 手动暂停，可续跑");
                if !queued {
                    assert!(inner.jobs.contains_key(&id), "尚未收到取消回执");
                    inner.finish_inflight("worker", &id, Phase::Error, STOPPED.into());
                }
                let reopened = snapshot(&inner, &id);
                assert_eq!(reopened.status, "paused");
                assert_eq!(reopened.result, shown.result);
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(after.result, shown.result);
                assert_eq!(after.steps, before.steps);
                assert_eq!(after.cursor, before.cursor);
                inner
                    .control_task("owner", &id, TaskAction::Resume)
                    .unwrap();
                let resumed = snapshot(&inner, &id);
                assert_ne!(resumed.status, "paused");
                assert_ne!(resumed.job_id, id);
                assert_eq!(resumed.steps, before.steps);
                assert_eq!(resumed.cursor, before.cursor);
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn disconnected_and_orphaned_pause_reasons_survive_reopened_snapshots() {
        for orphaned in [false, true] {
            let data = std::env::temp_dir().join(format!("rumi-pause-recovery-{}", nid()));
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            {
                let mut inner = hub.inner.lock().await;
                inner.clients.insert("owner".into(), Outbox::new());
                let id = submit(&mut inner, "worker");
                let job = inner.jobs.remove(&id).unwrap();
                if !orphaned {
                    inner.end_disconnected(&job);
                }
                let reason = if orphaned {
                    crate::jobs::task::ORPHAN_NOTE
                } else {
                    crate::jobs::task::DISCONNECT_NOTE
                };
                for _ in 0..2 {
                    let shown = snapshot(&inner, &id);
                    assert_eq!(shown.status, "paused");
                    assert_eq!(shown.result, reason);
                    assert_eq!(crate::jobs::task::load(&data, &id).unwrap().result, reason);
                }
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }
}

#[cfg(test)]
mod handoff_prompt_tests {
    use super::handoff_prompt;

    #[test]
    fn handoff_prompt_carries_source_and_full_text() {
        let long = "订位要求：".to_string() + &"细节".repeat(2_000);
        let p = handoff_prompt("1a19b49e7e0-13", "rumi-bot", &long, "去订餐厅");
        assert!(p.starts_with("去订餐厅"));
        assert!(p.contains("来源任务：1a19b49e7e0-13（来自 rumi-bot）"));
        assert!(p.contains("rumi jobs show 1a19b49e7e0-13"));
        assert!(p.ends_with(&long));
    }
}
