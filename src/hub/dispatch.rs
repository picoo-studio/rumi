//! Hub dispatch responsibility.

use super::*;

const TURN_CHUNK_ACTION: &str = "turn_chunk";
const RUNNER_HEARTBEAT_ACTION: &str = "job_heartbeat";
const OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT: u64 = 3 * 60 * 60 * 1000;
const OFFLINE_QUEUE_WAIT_REMIND_ENV: &str = "RUMI_OFFLINE_QUEUE_WAIT_REMIND_MS";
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

    fn offline_queue_wait_remind_ms(&self) -> u64 {
        std::env::var(OFFLINE_QUEUE_WAIT_REMIND_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT)
    }

    fn format_wait_window(ms: u64) -> String {
        if ms >= 3_600_000 {
            format!("{} 小时", (ms + 3_599_999) / 3_600_000)
        } else {
            format!("{} 分钟", (ms + 59_999) / 60_000)
        }
    }

    fn runner_workdir_issue(&self, runner: &str) -> Option<String> {
        let (_, device, agent) = crate::protocol::device_agent_parts(runner)?;
        if agent.trim().is_empty() {
            return None;
        }
        // rumi 随工作空间自动挂载：由该设备上的 runner/TUI 在自身仓库目录执行，
        // 不登记 device_mounts，且目录按设备各自解析，hub 无需（也不能）预检。
        if crate::protocol::is_rumi(&agent) {
            return None;
        }
        let mount = self
            .device_mounts
            .iter()
            .find_map(|((name, owner, mounted_device), mount)| {
                if mounted_device != &device || !name.eq_ignore_ascii_case(&agent) {
                    return None;
                }
                let Some((target_owner, _, _)) = crate::protocol::device_agent_parts(runner) else {
                    return None;
                };
                if target_owner != "*" && !owner.eq_ignore_ascii_case(&target_owner) {
                    return None;
                }
                Some(mount)
            });
        let Some(mount) = mount else {
            return Some(format!("设备 {device} 的执行者 {agent} 缺少工作目录挂载"));
        };
        let cwd = mount.cwd.trim();
        if cwd.is_empty() {
            return Some(format!("设备 {device} 的执行者 {agent} 未设置工作目录"));
        }
        None
    }

    fn is_repository_card(text: &str) -> bool {
        crate::repo_policy::is_repository_card(text)
    }

    fn identity_pin_reason(&self, job: &Job) -> Option<&'static str> {
        for text in [&job.goal, &job.text] {
            if text
                .split(|c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c))
                .any(|token| {
                    token.strip_prefix('@').is_some_and(|target| {
                        valid_name(target) || crate::protocol::is_device_agent_target(target)
                    })
                })
            {
                return Some("显式 @ 指定执行者，不改派");
            }
            if self.identity_server_hint(text).is_some()
                || super::link_mcp::detect(&self.data, text).is_some()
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
        self.identity_runner_rejection(runner, text).or_else(|| {
            if Self::is_repository_card(text) {
                self.runner_workdir_issue(runner)
            } else {
                None
            }
        })
    }

    fn maybe_capture_preference_candidate(
        &mut self,
        who: &str,
        scope: Scope,
        peer: Option<&str>,
        submission_id: &str,
        text: &str,
    ) {
        let Some(content) = crate::prefs::extract_candidate(text) else {
            return;
        };
        let candidate = match crate::prefs::append_candidate(
            &self.data,
            who,
            &content,
            Some(submission_id),
            None,
        ) {
            Ok(Some(entry)) => entry,
            Ok(None) => return,
            Err(error) => {
                crate::log_err(&self.data, &format!("偏好候选写入失败：{error}"));
                return;
            }
        };
        let now = now_ms();
        let task_id = format!("pref-{}", crate::protocol::nid());
        let mut record = crate::jobs::task::TaskRecord {
            id: task_id.clone(),
            title: crate::agent::prompt::clip_head(&format!("偏好候选确认：{}", content), 80),
            goal: format!("检测到长期偏好候选：{content}"),
            original_request: content.clone(),
            source: crate::jobs::task::TaskSource {
                kind: crate::jobs::task::SourceKind::Chat,
                from: who.to_string(),
                submission_id: format!("prefs:{submission_id}"),
            },
            status: crate::jobs::task::TaskStatus::Blocked,
            scope: if scope == Scope::Room { "room" } else { "dm" }.to_string(),
            runner: peer.unwrap_or(RUMI).to_string(),
            result: "检测到长期指令，等待确认或忽略；未静默生效。".to_string(),
            refs: vec![format!("pref:candidate:{who}:{}", candidate.id)],
            created_ms: now,
            updated_ms: now,
            ..Default::default()
        };
        let question = crate::protocol::TaskQuestion {
            id: task_id.clone(),
            version: format!("{task_id}:{now}"),
            prompt: format!("是否将以下偏好设为生效？\n{}", candidate.content),
            options: vec![
                crate::protocol::TaskOption {
                    id: "confirm".to_string(),
                    label: "确认生效".to_string(),
                    cost: "会取代该用户当前已生效偏好（保留历史）".to_string(),
                    explanation: None,
                },
                crate::protocol::TaskOption {
                    id: "ignore".to_string(),
                    label: "忽略候选".to_string(),
                    cost: "保留为候选，不生效".to_string(),
                    explanation: None,
                },
            ],
            default_option: Some("ignore".to_string()),
            allow_input: false,
            ..Default::default()
        };
        record.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 1,
            question,
            answer: None,
        });
        crate::jobs::task::bind_confirmation(&mut record);
        if let Err(error) = crate::jobs::task::save(&self.data, &record) {
            crate::log_err(&self.data, &format!("偏好确认任务保存失败：{error}"));
            return;
        }
        self.publish_tasks();
    }

    fn block_queued_job_with_confirmation(
        &mut self,
        job_id: &str,
        reason: &str,
        title: &str,
        options: Vec<crate::protocol::TaskOption>,
    ) {
        let Some(job) = self.jobs.get(job_id).cloned() else {
            return;
        };
        if title == "离线排队超时" && crate::jobs::task::owner(&self.data, job_id).is_none() {
            if let Some(record) = crate::jobs::task::on_job(
                &self.data,
                &crate::jobs::task::JobEvent {
                    id: job_id,
                    from: &job.asker,
                    runner: &shown_runner(&job),
                    phase: "queued",
                    text: &job.text,
                    kind: "task",
                    scope: if job.scope == Scope::Room {
                        "room"
                    } else {
                        "dm"
                    },
                    ts: now_ms(),
                    ..Default::default()
                },
            ) {
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    crate::log_err(&self.data, &format!("离线任务记录保存失败：{error}"));
                    return;
                }
            }
        }
        if let Some(task_id) = crate::jobs::task::owner(&self.data, job_id) {
            if let Some(mut record) = crate::jobs::task::load(&self.data, &task_id) {
                crate::jobs::task::archive_confirmation(&mut record);
                record.confirmation = Some(crate::protocol::TaskConfirmation {
                    withdrawn: false,
                    step: 0,
                    question: crate::protocol::TaskQuestion {
                        id: job_id.to_string(),
                        version: format!("{task_id}:{}", now_ms()),
                        title: title.to_string(),
                        prompt: reason.to_string(),
                        default_option: options.first().map(|option| option.id.clone()),
                        options,
                        allow_input: title != "离线排队超时",
                        ..Default::default()
                    },
                    answer: None,
                });
                crate::jobs::task::bind_confirmation(&mut record);
                record.status = crate::jobs::task::TaskStatus::Blocked;
                record.result = reason.to_string();
                record.updated_ms = now_ms();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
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

    pub(super) fn apply_offline_queue_timeout(&mut self, now: u64, reroute_ms: u64) {
        let clocks: Vec<_> = self
            .jobs
            .values()
            .map(|job| {
                let offline = job.life == Life::Queued
                    && !job.foreground
                    && !job.chat
                    && !job.held
                    && job.aide_wait.is_none()
                    && crate::protocol::is_device_agent_target(&shown_runner(job))
                    && self.runner_host(&shown_runner(job)).is_none();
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
        let stale: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.offline_since_ms.is_some())
            .map(|job| job.id.clone())
            .collect();
        if stale.is_empty() {
            return;
        }
        for id in stale {
            let Some(job) = self.jobs.get(&id).cloned() else {
                continue;
            };
            if self.offline_queue_pin_reason(&job).is_none() {
                if now.saturating_sub(job.offline_since_ms.unwrap()) >= reroute_ms {
                    self.reroute_offline_repository_job(&job, reroute_ms);
                }
                continue;
            }
            if now.saturating_sub(job.offline_since_ms.unwrap())
                < self.offline_queue_wait_remind_ms()
            {
                continue;
            }
            let window = Self::format_wait_window(self.offline_queue_wait_remind_ms());
            let runner = shown_runner(&job);
            let Some((_, device, _)) = crate::protocol::device_agent_parts(&runner) else {
                continue;
            };
            let reason =
                format!("等待设备 {device} 已超过 {window}；请选择继续等或取消（不自动改派）");
            self.block_queued_job_with_confirmation(
                &id,
                &reason,
                "离线排队超时",
                vec![
                    crate::protocol::TaskOption {
                        id: "continue_wait".into(),
                        label: "继续等待".into(),
                        cost: "保持原设备排队，不改派".into(),
                        explanation: None,
                    },
                    crate::protocol::TaskOption {
                        id: "cancel".into(),
                        label: "取消任务".into(),
                        cost: "终止当前任务链，不再自动续跑".into(),
                        explanation: None,
                    },
                ],
            );
        }
    }

    fn reroute_offline_repository_job(&mut self, job: &Job, timeout_ms: u64) {
        let Some((_, original_device, agent)) = crate::protocol::device_agent_parts(&job.runner)
        else {
            return;
        };
        // 同名挂载是现有路由的逻辑仓库绑定；路径由各设备自行解析。
        // rumi 随工作空间自动挂载，不要求额外的角色标签或 device_mounts 条目。
        let mut candidates: Vec<_> = self
            .device_backends()
            .into_iter()
            .filter_map(|row| {
                let (owner, device, name) = crate::protocol::device_agent_parts(&row.name)?;
                if device == original_device
                    || !(name == agent
                        || crate::protocol::is_rumi(&name) && crate::protocol::is_rumi(&agent))
                {
                    return None;
                }
                if !job.rumi
                    && (!self
                        .device_mounts
                        .keys()
                        .any(|(name, _, device)| name == &agent && device == &original_device)
                        || !self.device_mounts.contains_key(&(name, owner, device)))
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
            "原设备 {original_device} 离线超过 {}，仓库卡自动改派到 {runner}（同仓库挂载，预检通过）",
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

    fn submit_task_answer(&mut self, name: &str, who: &str, answer: crate::protocol::TaskAnswer) {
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

    fn on_task_event(
        &mut self,
        name: &str,
        job_id: &str,
        action: &str,
        target: &str,
        result: &str,
    ) -> String {
        if action == crate::task_cli::CONTINUE_ACTION {
            let who = if target.is_empty() { name } else { target };
            let reply = self.continue_task(who, job_id, result);
            self.send_to(
                name,
                &match reply {
                    Ok(()) => ServerMsg::Sys {
                        text: format!("任务 {job_id} 已发送到原会话；结果将回写同卡"),
                        ts: now_ms(),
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
        if action == "copilot_session" {
            if let Some(id) = crate::jobs::task::owner(&self.data, job_id) {
                if let Err(error) = crate::jobs::task::add_external_link(
                    &self.data,
                    &id,
                    crate::protocol::TaskExternalLink {
                        kind: "copilot".into(),
                        r#ref: target.into(),
                        open: format!("copilot --resume {target}"),
                        label: "Copilot 会话".into(),
                    },
                ) {
                    crate::log_err(&self.data, &error.to_string());
                }
            }
            self.publish_tasks();
            return name.to_string();
        }
        if let Err(error) =
            crate::agent::aide_poll::record(&self.data, job_id, action, target, result, &job.runner)
        {
            crate::log_err(&self.data, &error);
        }
        self.publish_tasks();
        name.to_string()
    }

    pub(super) fn continue_task(&mut self, who: &str, id: &str, text: &str) -> Result<(), String> {
        let record = crate::jobs::task::load(&self.data, id).ok_or("任务不存在")?;
        if !crate::jobs::control::same_requester_identity(&record.source.from, who) {
            return Err("只能由原任务提出人继续".into());
        }
        if self.task_job(id)?.is_some() {
            return Err("任务仍在执行或排队；未重复发送".into());
        }
        let request = crate::task_cli::continue_request(&record, Some(text))?;
        if self.runner_host(&record.runner).is_none() {
            return Err("原执行器不在线；未改派、未新建会话".into());
        }
        if record.jobs.is_empty() {
            let bound = crate::jobs::task::on_job(
                &self.data,
                &crate::jobs::task::JobEvent {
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
            crate::jobs::task::save(&self.data, &bound)
                .map_err(|error| format!("原任务绑定保存失败：{error}"))?;
        }
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = false;
        flags.loop_on = false;
        flags.parent = record
            .jobs
            .last()
            .cloned()
            .unwrap_or_else(|| record.id.clone());
        flags.goal = Some(record.goal.clone());
        flags.priority = record.priority;
        flags.resources = record.resources.clone();
        flags.depends_on = record.depends_on.clone();
        flags.submission_id = format!("manual-continue:{}", nid());
        let scope = if record.scope == "dm" {
            Scope::Dm
        } else {
            Scope::Room
        };
        let peer = (scope == Scope::Dm).then(|| record.runner.clone());
        let job_id = self
            .assign(&record.runner, scope, who, peer, request.encode(), flags)
            .ok_or("继续请求未入队")?;
        crate::jobs::task::append_log(
            &self.data,
            id,
            "continue_input",
            None,
            &job_id,
            &request.text,
        );
        Ok(())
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

    pub(super) fn on_client(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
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
                if let Some(seat) = self.seats.get_mut(name) {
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
                return name.into();
            }
            _ => {}
        }
        if self.silent.contains(name) {
            return self.on_dispatch(name, msg);
        }
        if self
            .seats
            .get(name)
            .is_some_and(|seat| seat.agent && seat.session == crate::client::runner::SESSION)
        {
            if let ClientMsg::Mount {
                name: agent,
                on: true,
                cwd,
                context,
            } = &msg
            {
                return self.mount(name, agent, true, cwd.clone(), context.clone());
            }
        }

        if self.is_extra(name) {
            match &msg {
                ClientMsg::Grant { .. }
                | ClientMsg::Mount { .. }
                | ClientMsg::Rumi { .. }
                | ClientMsg::Clear { .. }
                | ClientMsg::Compact { .. } => {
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
                let error = if images.is_empty() {
                    Some("没有图片".to_string())
                } else if to.is_some() && runner.is_some() {
                    Some("私信图片不能指定其他执行者".to_string())
                } else {
                    validate_images(&images).err()
                };
                if let Some(message) = error {
                    self.send_to(name, &ServerMsg::Err { message });
                    return name.to_string();
                }
                let text = if text.trim().is_empty() {
                    "请识别图片内容".to_string()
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
            msg => (msg, Vec::new()),
        };
        match msg {
            ClientMsg::RunnerDrain { .. }
            | ClientMsg::Devices { .. }
            | ClientMsg::DevicePong { .. }
            | ClientMsg::DeviceStatus { .. } => unreachable!(),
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
            ClientMsg::TaskAnswer { answer, .. } => {
                self.submit_task_answer(name, &who, answer);
            }
            ClientMsg::Tasks => {
                self.task_subscribers.insert(name.to_string());
                self.send_tasks(name);
            }
            ClientMsg::TaskMerge {
                goal,
                sources,
                runner,
                to,
            } => {
                match crate::jobs::task::merge(
                    &self.data,
                    &who,
                    &goal,
                    &runner,
                    to.as_deref(),
                    &sources,
                ) {
                    Ok(record) => {
                        let text = format!("已合并 {} 个任务为 {}：{}；来源已从清单移除，记录和在途执行保留。新任务待开始。", sources.len(), record.id, record.title);
                        if let Some(peer) = to {
                            let ts = now_ms();
                            self.push_dm(
                                &who,
                                &peer,
                                Hist::TaskMerged {
                                    scope: Scope::Dm,
                                    asker: who.clone(),
                                    to: Some(peer.clone()),
                                    text: text.clone(),
                                    ts,
                                },
                            );
                            let msg = ServerMsg::TaskMerged {
                                scope: Scope::Dm,
                                asker: who.clone(),
                                to: Some(peer.clone()),
                                text,
                                ts,
                            };
                            self.send_person(&who, &msg);
                            self.send_person(&peer, &msg);
                        } else {
                            self.note(&text);
                        }
                        self.publish_tasks();
                        self.send_tasks(name);
                    }
                    Err(message) => self.send_to(name, &ServerMsg::Err { message }),
                }
            }
            ClientMsg::Crons => {
                self.cron_subscribers.insert(name.to_string());
                self.send_crons(name);
            }
            ClientMsg::CronControl { id, action, .. } => {
                if let Err(message) = self.cron_control(&who, &id, action) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::CronSave { def, .. } => {
                let msg = match self.cron_put(&who, &def) {
                    Ok(text) => ServerMsg::Sys { text, ts: now_ms() },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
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
                    self.resolve_unqualified_room_runner(name, &text, &resources)
                } else {
                    self.resolve_runner_for_sender(name, &text, Some(&raw), &resources)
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
                self.start_independent(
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
                );
            }
            ClientMsg::Talk { text, runner, to } => {
                self.start_independent(
                    name,
                    &who,
                    text,
                    runner,
                    to,
                    true,
                    0,
                    Vec::new(),
                    Vec::new(),
                    None,
                );
            }
            ClientMsg::TaskUpdate {
                id,
                priority,
                resources,
                depends_on,
                ..
            } => {
                if let Err(message) = self.update_task(&who, &id, priority, resources, depends_on) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::JobCancel { id, .. } => {
                let reply = self.cancel_job(&who, &id);
                let msg = match reply {
                    Ok(()) => ServerMsg::Sys {
                        text: format!("job {id} 已停止"),
                        ts: now_ms(),
                    },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
            }
            ClientMsg::TaskControl { id, action, .. } => {
                if let Err(message) = self.control_task(&who, &id, action) {
                    self.send_to(name, &ServerMsg::Err { message });
                    // 客户端可能已乐观移除（如 dd），按 hub 为准把列表推回去。
                    self.send_tasks(name);
                }
            }
            ClientMsg::Plan {
                job_id,
                items,
                meta,
                meta_only,
            } => {
                if self.jobs.get(&job_id).is_some_and(|job| {
                    job_host(job) == name && job.life == Life::Inflight && !job.chat
                }) {
                    let validation = crate::agent::tools::plan::validate(&items).and_then(|()| {
                        crate::jobs::task::validate_plan_results(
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
                                if crate::jobs::task::on_plan_update(
                                    &self.data,
                                    &job_id,
                                    &agent,
                                    None,
                                    meta.as_ref(),
                                )
                                .is_none()
                                {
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
                            if let Err(error) = crate::jobs::save_plan(&self.data, &job_id, &items)
                            {
                                self.send_to(
                                    name,
                                    &ServerMsg::Err {
                                        message: format!("任务计划保存失败：{error}"),
                                    },
                                );
                            } else {
                                if let Some(job) = self.jobs.get(&job_id) {
                                    let agent = super::util::shown_runner(job);
                                    if crate::jobs::task::on_plan_update(
                                        &self.data,
                                        &job_id,
                                        &agent,
                                        Some(&items),
                                        meta.as_ref(),
                                    )
                                    .is_none()
                                    {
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
                                self.relay_plan(&job_id, items);
                                self.publish_tasks();
                            }
                        }
                        Err(message) => self.send_to(name, &ServerMsg::Err { message }),
                    }
                } else {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "计划不属于当前执行".into(),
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
                let target = if action == crate::task_cli::CONTINUE_ACTION {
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
                loop_on,
                loop_max,
            } => {
                return self.dispatch(
                    name, text, runner, from, priority, resources, depends_on, to, loop_on,
                    loop_max,
                );
            }
            ClientMsg::Rename { name: next } => return self.rename(name, &next),
            ClientMsg::Grant { name: who, on } => return self.grant(name, &who, on),
            ClientMsg::Mount {
                name: who,
                on,
                cwd,
                context,
            } => return self.mount(name, &who, on, cwd, context),
            ClientMsg::Ready { name: who, on } => return self.voice_ready(name, &who, on),
            ClientMsg::Rumi { to, text } => return self.rumi_say(name, &to, &text),
            ClientMsg::Clear { to } => return self.clear(name, to),
            ClientMsg::Compact { to } => {
                if let Err(message) = self.start_compact(name, to) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                return name.to_string();
            }
            ClientMsg::CompactResult { id, summary, error } => {
                if let Err(message) = self.finish_compact(name, &id, summary, error) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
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
                let legacy_replay = crate::protocol::replayed_text(&text);
                let text = legacy_replay.unwrap_or(&text).trim().to_string();
                if text.is_empty() {
                    return name.to_string();
                }
                let id = accept_line_id(&id);
                if self.replay_line(name, &id) {
                    return name.to_string();
                }
                let raw = runner.filter(|r| !r.trim().is_empty());
                let unqualified = raw.as_deref().is_none_or(|runner| !runner.contains('/'));
                let (runner, fallback_reason) = if ask {
                    if let Some(explicit) = raw.as_deref() {
                        match self.resolve_runner_for_sender(name, &text, Some(explicit), &[]) {
                            Ok(runner) => (runner, None),
                            Err(message) => {
                                self.send_to(name, &ServerMsg::Err { message });
                                return name.to_string();
                            }
                        }
                    } else {
                        match self.resolve_unqualified_room_runner(name, &text, &[]) {
                            Ok(resolved) => resolved,
                            Err(message) => {
                                self.send_to(name, &ServerMsg::Err { message });
                                return name.to_string();
                            }
                        }
                    }
                } else {
                    (raw.unwrap_or_default(), None)
                };
                if ask {
                    if let Some(message) = self.identity_runner_rejection(&runner, &text) {
                        self.send_to(name, &ServerMsg::Err { message });
                        return name.to_string();
                    }
                }
                if ask
                    && legacy_replay.is_some()
                    && !text.contains('\n')
                    && self.jobs.values().any(|job| {
                        job.scope == Scope::Room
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
                        },
                    );
                    return name.to_string();
                }
                let rumi_edit = ask && crate::protocol::is_rumi(&runner);
                if ask
                    && !rumi_edit
                    && self.runner_host(&runner).is_none()
                    && !(unqualified && crate::protocol::is_device_agent_target(&runner))
                {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: crate::agent::backends::offline_reason(
                                &runner,
                                self.counts(&runner),
                            ),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = image_caption(&text, &images);
                let entry = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Room,
                    from: who.clone(),
                    to: None,
                    text: shown.clone(),
                    ts,
                };
                self.push_room(entry);
                self.fanout(
                    &ServerMsg::Msg {
                        id: id.clone(),
                        scope: Scope::Room,
                        from: who.clone(),
                        to: None,
                        text: shown,
                        ts,
                    },
                    None,
                );
                self.maybe_capture_preference_candidate(&who, Scope::Room, None, &id, &text);
                if ask
                    && self.duplicate_submission(
                        &runner,
                        Scope::Room,
                        &who,
                        None,
                        &text,
                        &images,
                        &id,
                    )
                {
                    return name.to_string();
                }
                let assigned = if rumi_edit {
                    self.start_rumi(&who, &runner, text, images, id)
                } else if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id;
                    self.assign(&runner, Scope::Room, &who, None, text, flags)
                } else {
                    None
                };
                if let (Some(job_id), Some(reason)) = (assigned, fallback_reason.as_deref()) {
                    self.note_fallback_reason(&job_id, reason);
                }
            }
            ClientMsg::Dm { to, text, ask, id } => {
                let to = to.trim().to_string();
                let text = crate::protocol::replayed_text(&text)
                    .unwrap_or(&text)
                    .trim()
                    .to_string();
                if to.is_empty() || text.is_empty() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "用法 /dm 名字 内容".into(),
                        },
                    );
                    return name.to_string();
                }
                let id = accept_line_id(&id);
                if self.replay_line(name, &id) {
                    return name.to_string();
                }
                if to == who {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "不能私信自己".into(),
                        },
                    );
                    return name.to_string();
                }
                if !self.live(&to) {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: format!("{to} 不在线"),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = image_caption(&text, &images);
                let hist = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown.clone(),
                    ts,
                };
                self.push_dm(&who, &to, hist);
                let msg = ServerMsg::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown,
                    ts,
                };
                self.send_person(&who, &msg);
                self.send_person(&to, &msg);
                self.maybe_capture_preference_candidate(&who, Scope::Dm, Some(&to), &id, &text);
                if ask
                    && self.duplicate_submission(
                        &to,
                        Scope::Dm,
                        &who,
                        Some(&to),
                        &text,
                        &images,
                        &id,
                    )
                {
                    return name.to_string();
                }
                if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id;
                    self.assign(&to, Scope::Dm, &who, Some(to.clone()), text, flags);
                }
            }
            ClientMsg::Prog {
                job_id,
                scope,
                asker,
                to,
                phase,
                text,
            } => {
                let _ = scope;
                let _ = asker;
                let _ = to;
                let Some(job) = self.jobs.get(&job_id) else {
                    return name.to_string();
                };
                if job_host(job) != name || job.life != Life::Inflight {
                    return name.to_string();
                }
                if let Some(reason) = crate::agent::job_loop::guard_reason(&text) {
                    let job = job.clone();
                    self.record_guard(&job, &reason);
                    return name.to_string();
                }
                match phase {
                    Phase::Pulse => {
                        self.update_execution(&job_id, &text);
                        if let Some(job) = self.jobs.get(&job_id) {
                            self.touch_job_progress(job, now_ms());
                        }
                    }
                    Phase::Streaming | Phase::Replace => {
                        // 不扇出；全文留给空 Done 的终态评审。
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            match phase {
                                Phase::Streaming => job.answer.push_str(&text),
                                Phase::Replace => job.answer = text,
                                _ => {}
                            }
                        }
                    }
                    Phase::Thinking | Phase::Note => {
                        let text = crate::agent::job_loop::progress_text(&text);
                        // Tool status/timer updates have no call identity and belong only in live state.
                        if phase == Phase::Note {
                            crate::jobs::task::on_progress(&self.data, &job_id, &text);
                        }
                        let ts = now_ms();
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            let step = text.trim();
                            if !step.is_empty() {
                                job.status = step.to_string();
                            }
                        }
                        let Some(job) = self.jobs.get(&job_id) else {
                            return name.to_string();
                        };
                        self.touch_job_progress(job, ts);
                        self.publish_tasks();
                        let watch = job.watch.clone();
                        let msg = ServerMsg::Prog {
                            job_id,
                            scope: job.scope,
                            asker: job.asker.clone(),
                            runner: shown_runner(job),
                            to: job.to.clone(),
                            phase,
                            text,
                            ts,
                        };
                        self.relay_prog(&msg, watch.as_deref());
                    }
                    Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                    Phase::Done | Phase::Error => {
                        self.finish_inflight(name, &job_id, phase, text);
                    }
                }
            }
        }
        name.to_string()
    }

    fn sync_mcp_config(&mut self, name: &str, config: Option<String>) {
        let person = self.person_of(name);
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

    pub(super) fn start_rumi(
        &mut self,
        asker: &str,
        runner: &str,
        text: String,
        images: Vec<Image>,
        submission_id: String,
    ) -> Option<String> {
        let may_edit = self.editors.contains(asker);
        let mut flags = AskFlags::task(None);
        flags.edit = may_edit;
        flags.rumi = true;
        flags.foreground = true;
        flags.images = images;
        flags.submission_id = submission_id;
        if super::scheduler::is_rumi_repo_edit_request(&text) {
            flags.task = true;
            flags.managed = true;
        }
        self.assign(runner, Scope::Room, asker, None, text, flags)
    }

    pub(super) fn retry_job(
        &mut self,
        name: &str,
        who: &str,
        id: &str,
        images: Vec<Image>,
    ) -> Result<(), String> {
        validate_images(&images)?;
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let source = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("重连任务记录缺失，不能安全重放")?;
        let origin = crate::jobs::root(&rows, id).ok_or("重连任务链缺失")?;
        if origin.from != who || source.kind == "managed_task" || source.kind == "review" {
            return Err("不能重放他人任务或独立任务".into());
        }
        if let Some(live) = self
            .jobs
            .values()
            .find(|job| crate::jobs::root(&rows, &job.id).is_some_and(|root| root.id == origin.id))
        {
            let live_id = live.id.clone();
            if job_host(live) == name {
                self.launch(&live_id);
                return Ok(());
            }
            return Err("原任务仍在执行或等工具；没有启动第二条链".into());
        }
        if rows.iter().any(|row| {
            crate::jobs::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
                && (matches!(row.phase.as_str(), "accepted" | "cleared") || row.result == STOPPED)
        }) || source.result != "断线取消"
        {
            return Err("原任务并非断线取消；先核对结果，不能自动重放".into());
        }
        let source = rows
            .iter()
            .find(|row| {
                crate::jobs::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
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
        let mut text = crate::protocol::replayed_text(&origin.task)
            .unwrap_or(&origin.task)
            .to_string();
        let mut flags = AskFlags::task(None);
        flags.parent = source.id.clone();
        flags.goal = Some(origin.task.clone());
        flags.iter = source.iter.max(1);
        flags.images = images;
        flags.edit = crate::protocol::is_rumi(&source.runner) && self.editors.contains(who);
        flags.rumi = crate::protocol::is_rumi(&source.runner);
        flags.submission_id = origin.submission_id.clone();
        if let Some(record) = crate::jobs::task::load(&self.data, &origin.id) {
            if let Some(progress) = record.iteration {
                flags.loop_total = progress.total;
                flags.loop_max = progress.budget;
                // Replaying an interrupted execution does not consume another round.
                flags.iter = progress.current;
            }
            if record.checkpoint != Default::default() {
                text = crate::jobs::control::resume_prompt(
                    &origin.id,
                    &record.goal,
                    &record.result,
                    Some(&record),
                );
            }
        }
        let record = crate::jobs::task::load(&self.data, &origin.id);
        let runner = pinned_runner_parts(
            &source.runner,
            record
                .as_ref()
                .map(|record| record.execution_device.as_str())
                .unwrap_or(""),
            crate::protocol::is_rumi(&source.runner),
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

    pub(super) fn on_dispatch(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
            ClientMsg::TaskEvent {
                job_id,
                action,
                target,
                result,
            } => self.on_task_event(name, &job_id, &action, &target, &result),
            ClientMsg::TaskAnswer { answer, from } => {
                let who = from.unwrap_or_default().trim().to_string();
                self.submit_task_answer(name, &who, answer);
                name.to_string()
            }
            ClientMsg::TaskUpdate {
                id,
                priority,
                resources,
                depends_on,
                from,
            } => {
                let who = from.unwrap_or_default().trim().to_string();
                let reply = if who.is_empty() {
                    Err("缺少 --from".into())
                } else {
                    self.update_task(&who, &id, priority, resources, depends_on)
                };
                let msg = match reply {
                    Ok(()) => ServerMsg::Sys {
                        text: format!("任务 {id} 调度信息已更新"),
                        ts: now_ms(),
                    },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
                name.to_string()
            }
            ClientMsg::Assign {
                text,
                runner,
                from,
                priority,
                resources,
                depends_on,
                to,
                loop_on,
                loop_max,
            } => self.dispatch(
                name, text, runner, from, priority, resources, depends_on, to, loop_on, loop_max,
            ),
            ClientMsg::JobCancel { id, from } => {
                let who = from.unwrap_or_default().trim().to_string();
                let reply = if who.is_empty() {
                    Err("缺少 --from".into())
                } else {
                    self.cancel_job(&who, &id)
                };
                let msg = match reply {
                    Ok(()) => ServerMsg::Sys {
                        text: format!("job {id} 已停止"),
                        ts: now_ms(),
                    },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
                name.to_string()
            }
            // `rumi task stop|pause|start|resume`：以 from 的身份操作，结果用 Err / Notice 回给这条连接。
            ClientMsg::TaskControl { id, action, from } => {
                let who = from.unwrap_or_default().trim().to_string();
                let reply = if who.is_empty() {
                    Err("缺少 --from".to_string())
                } else {
                    self.control_task(&who, &id, action)
                };
                let msg = match reply {
                    Ok(()) => ServerMsg::Sys {
                        text: format!("任务 {id} 已{}", crate::jobs::control::verb(action)),
                        ts: now_ms(),
                    },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
                name.to_string()
            }
            // `rumi cron run|pause|resume|delete|approve|dry` 与 `rumi cron add`：同样以 from 的身份。
            ClientMsg::CronControl { id, action, from } => {
                let who = from.unwrap_or_default().trim().to_string();
                let msg = if who.is_empty() {
                    ServerMsg::Err {
                        message: "缺少 --from".into(),
                    }
                } else {
                    match self.cron_control(&who, &id, action) {
                        Ok(()) => ServerMsg::Sys {
                            text: format!("定时任务 {id} 已{}", super::cron::verb(action)),
                            ts: now_ms(),
                        },
                        Err(message) => ServerMsg::Err { message },
                    }
                };
                self.send_to(name, &msg);
                name.to_string()
            }
            ClientMsg::CronSave { def, from } => {
                let who = from.unwrap_or_default().trim().to_string();
                let msg = match if who.is_empty() {
                    Err("缺少 --from".into())
                } else {
                    self.cron_put(&who, &def)
                } {
                    Ok(text) => ServerMsg::Sys { text, ts: now_ms() },
                    Err(message) => ServerMsg::Err { message },
                };
                self.send_to(name, &msg);
                name.to_string()
            }
            _ => {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "只能派发".into(),
                    },
                );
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
        loop_on: Option<bool>,
        _loop_max: Option<u32>,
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
        let priority = priority.unwrap_or(crate::jobs::task::AUTO_PRIORITY);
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
            self.push_dm(
                &from,
                &peer,
                Hist::Sys {
                    text: note.clone(),
                    ts,
                },
            );
            let msg = ServerMsg::Sys { text: note, ts };
            self.send_to(session, &msg);
            self.send_person(&peer, &msg);
            let mut flags = AskFlags::task(Some(session.to_string()));
            flags.task = true;
            flags.managed = true;
            flags.loop_on = loop_on.unwrap_or(false);
            flags.rumi = crate::protocol::is_rumi(&peer);
            flags.edit = flags.rumi && self.editors.contains(&from);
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
            match self.resolve_unqualified_room_runner(session, &text, &resources) {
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
        self.note(&dispatch_notice(&from, &text));
        let mut flags = AskFlags::task(Some(session.to_string()));
        flags.task = true;
        flags.managed = true;
        flags.loop_on = loop_on.unwrap_or(false);
        flags.rumi = crate::protocol::is_rumi(&runner);
        flags.edit = flags.rumi && self.editors.contains(&from);
        flags.priority = priority;
        flags.resources = resources;
        flags.depends_on = depends_on;
        let assigned = self.assign(&runner, Scope::Room, &from, None, text, flags);
        if let (Some(job_id), Some(reason)) = (assigned.clone(), fallback_reason.as_deref()) {
            self.note_fallback_reason(&job_id, reason);
        }
        if let (Some(job_id), Some(issue)) = (assigned, preflight_issue) {
            self.block_queued_job_with_confirmation(
                &job_id,
                &issue,
                "派发前预检未通过",
                Vec::new(),
            );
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
    ) -> Result<(String, Option<String>), String> {
        let (hinted, from_sender_device) = self.hinted_runner_for_unqualified_room(host, text)?;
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
        let host = crate::protocol::device_agent_parts(runner)
            .and_then(|(_, device, agent)| {
                let editor = crate::protocol::is_rumi(&agent);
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
    ) -> Result<(Option<String>, bool), String> {
        if let Some(explicit) = self.explicit_runner_hint_from_text(host, text)? {
            return Ok((Some(explicit), false));
        }
        if let Some(device) = self.link_device_hint(host, text)? {
            return Ok((
                Some(crate::protocol::device_agent_target("*", &device, RUMI)),
                false,
            ));
        }
        if let Some(device) = self.identity_device_hint(host, text)? {
            return Ok((
                Some(crate::protocol::device_agent_target("*", &device, RUMI)),
                false,
            ));
        }
        let Some(seat) = self.seats.get(host) else {
            return Ok((None, false));
        };
        if seat.device.trim().is_empty() {
            return Ok((None, false));
        }
        Ok((
            Some(crate::protocol::device_agent_target(
                "*",
                &seat.device,
                RUMI,
            )),
            true,
        ))
    }

    fn explicit_runner_hint_from_text(
        &self,
        host: &str,
        text: &str,
    ) -> Result<Option<String>, String> {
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
            self.qualified_host(token)?;
            return Ok(Some(token.to_string()));
        }
        let candidate = if crate::protocol::is_rumi(token) {
            RUMI.to_string()
        } else {
            token.to_string()
        };
        self.resolve_runner_for_sender(host, text, Some(&candidate), &[])
            .map(Some)
    }

    fn link_device_hint(&self, host: &str, text: &str) -> Result<Option<String>, String> {
        let Some(binding) = super::link_mcp::detect(&self.data, text) else {
            return Ok(None);
        };
        let mut devices = super::link_mcp::devices_for_binding(&self.data, &binding);
        if devices.is_empty() {
            return Err(super::link_mcp::missing_device_message(
                &self.data,
                self.seats.get(host).map(|seat| seat.device.as_str()),
                &binding,
            ));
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
            "链接 {} 所需 MCP 能力在多个设备上存在：{}；请显式指定目标设备",
            binding.domain,
            devices.join(", ")
        ))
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
        if let Some(binding) = super::link_mcp::detect(&self.data, text) {
            let all = super::link_mcp::devices_for_binding(&self.data, &binding);
            if all.is_empty() {
                return Some(super::link_mcp::missing_device_message(
                    &self.data, None, &binding,
                ));
            }
            if let Some((_, device, _)) = crate::protocol::device_agent_parts(runner) {
                if !super::link_mcp::device_supports_binding(&self.data, &device, &binding) {
                    return Some(format!(
                        "设备 {device} 未配置链接 {} 所需 MCP 能力 {}；请派到具备该能力的设备",
                        binding.domain,
                        binding.capabilities.join("、")
                    ));
                }
            }
        }
        let server = self.identity_server_hint(text)?;
        let (_, device, _) = crate::protocol::device_agent_parts(runner)?;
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
        if let Some(mounted) = self.resolve_explicit_mount_runner(explicit, None)? {
            return Ok(mounted);
        }
        if let Some((owner, device, agent)) = explicit.and_then(crate::protocol::device_agent_parts)
        {
            if owner == "*" {
                return self.resolve_device_runner(&device, &agent);
            }
        }
        if let Some(target) = explicit
            .map(str::trim)
            .filter(|target| target.contains('/'))
        {
            self.qualified_host(target)?;
            return Ok(target.into());
        }
        let explicit = explicit.map(|name| {
            let name = name.trim();
            if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            }
        });
        let mut names = self.dispatch_agents();
        for name in &names {
            let _ = crate::agent::backends::duty(&self.data, name);
        }
        names.extend(self.device_backends().into_iter().map(|row| row.name));
        if explicit.is_none() {
            names.retain(|name| !name.contains('/'));
        }
        if let Some(name) = explicit.as_deref() {
            if !crate::protocol::is_rumi(name) {
                let _ = crate::agent::backends::duty(&self.data, name);
            }
        }
        let background: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight && !job.foreground && !job.chat)
            .collect();
        crate::agent::backends::choose_runner(
            explicit,
            &names,
            |name| self.runner_host(name).is_some(),
            |name| self.counts(name),
            |name| {
                let host = self.runner_host(name)?;
                if self.node_background_count(&host) >= self.node_background_limit(&host).ok()?
                    || background
                        .iter()
                        .any(|job| resources.iter().any(|key| job.resources.contains(key)))
                {
                    return None;
                }
                Some(
                    self.jobs
                        .values()
                        .filter(|job| job.life == Life::Inflight && job_host(job) == host)
                        .count(),
                )
            },
        )
    }

    fn resolve_runner_for_sender(
        &self,
        host: &str,
        text: &str,
        explicit: Option<&str>,
        resources: &[String],
    ) -> Result<String, String> {
        let explicit = explicit.map(str::trim);
        if explicit.is_some_and(|name| {
            !name.contains('/') && !crate::protocol::is_rumi(name) && self.mounts.contains_key(name)
        }) {
            let identity = match self.link_device_hint(host, text)? {
                Some(device) => Some(device),
                None => self.identity_device_hint(host, text)?,
            };
            let preferred = identity
                .as_deref()
                .or_else(|| self.seats.get(host).map(|seat| seat.device.as_str()));
            if let Some(mounted) = self.resolve_explicit_mount_runner(explicit, preferred)? {
                return Ok(mounted);
            }
        }
        self.resolve_runner_for_resources(explicit, resources)
    }

    fn resolve_explicit_mount_runner(
        &self,
        explicit: Option<&str>,
        preferred_device: Option<&str>,
    ) -> Result<Option<String>, String> {
        let Some(name) = explicit
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.contains('/'))
        else {
            return Ok(None);
        };
        if crate::protocol::is_rumi(name) || !self.mounts.contains_key(name) {
            return Ok(None);
        }
        let mut devices: Vec<String> = self
            .device_mounts
            .keys()
            .filter(|(agent, _, _)| agent == name)
            .map(|(_, _, device)| device.clone())
            .collect();
        devices.sort();
        devices.dedup();
        if let Some(device) = preferred_device.filter(|device| devices.iter().any(|d| d == device))
        {
            return self.resolve_device_runner(device, name).map(Some);
        }
        let backends = self.device_backends();
        let online: Vec<_> = devices
            .iter()
            .filter(|device| {
                backends.iter().any(|backend| {
                    crate::protocol::device_agent_parts(&backend.name)
                        .is_some_and(|(_, candidate, agent)| candidate == **device && agent == name)
                })
            })
            .collect();
        if let [device] = online.as_slice() {
            return self.resolve_device_runner(device, name).map(Some);
        }
        match devices.as_slice() {
            [] => Ok(None),
            [device] => self.resolve_device_runner(device, name).map(Some),
            _ => Err(format!(
                "执行者 {name} 挂载在多个设备；请显式指定：{}",
                devices
                    .iter()
                    .map(|device| format!(
                        "@{}",
                        crate::protocol::device_agent_target("*", device, name)
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    fn resolve_device_runner(&self, requested: &str, agent: &str) -> Result<String, String> {
        let mut online: Vec<_> = self
            .device_list()
            .into_iter()
            .map(|row| row.device)
            .collect();
        online.retain(|name| !name.is_empty());
        online.sort();
        online.dedup();
        let mut known = online.clone();
        known.extend(crate::client::device::load_linked_devices(&self.data).devices);
        known.extend(
            self.device_mounts
                .keys()
                .map(|(_, _, device)| device.clone()),
        );
        known.extend(self.jobs.values().filter_map(|job| {
            crate::protocol::device_agent_parts(&job.runner).map(|(_, device, _)| device)
        }));
        known.sort();
        known.dedup();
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
            [] => {
                return Err(format!(
                    "未知设备 {requested}；在线设备：{}",
                    online.join(", ")
                ))
            }
            _ => {
                return Err(format!(
                    "设备名 {requested} 不唯一：{}",
                    matches.into_iter().cloned().collect::<Vec<_>>().join(", ")
                ))
            }
        };
        let agent = if crate::protocol::is_rumi(agent) {
            RUMI
        } else {
            agent
        };
        let target = crate::protocol::device_agent_target("*", device, agent);
        // Reject ambiguous live seats, but retain an offline target in the queue.
        if self.device_backends().iter().any(|row| {
            crate::protocol::device_agent_parts(&row.name)
                .is_some_and(|(_, name, runner)| name == *device && runner == agent)
        }) {
            self.qualified_host(&target)?;
        }
        Ok(target)
    }

    // Archive this dispatch without publishing room/history chat.
}

#[cfg(test)]
mod runner_selection_tests {
    use super::*;

    async fn hub() -> Hub {
        let data = std::env::temp_dir().join(format!("rumi-runner-selection-{}", nid()));
        start_hub("127.0.0.1", 0, String::new(), data)
            .await
            .unwrap()
    }

    fn join(inner: &mut Inner, device: &str) -> String {
        join_with_editor(inner, device, false)
    }

    fn join_editor(inner: &mut Inner, device: &str) -> String {
        join_with_editor(inner, device, true)
    }

    fn join_with_editor(inner: &mut Inner, device: &str, editor: bool) -> String {
        join_named(inner, "fiction-pilot", device, editor)
    }

    fn join_named(inner: &mut Inner, name: &str, device: &str, editor: bool) -> String {
        join_seat(inner, name, device, true, editor)
    }

    fn join_seat(inner: &mut Inner, name: &str, device: &str, agent: bool, editor: bool) -> String {
        inner
            .join(
                &Outbox::new(),
                ClientMsg::Join {
                    name: name.into(),
                    token: String::new(),
                    agent,
                    editor,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: device.into(),
                },
            )
            .unwrap()
            .0
    }

    fn task(inner: &mut Inner, host: &str, runner: &str, resources: &[&str]) {
        task_text(
            inner,
            host,
            runner,
            &format!("fiction task {}", nid()),
            resources,
        );
    }

    fn task_text(inner: &mut Inner, host: &str, runner: &str, text: &str, resources: &[&str]) {
        inner.on_client(
            host,
            ClientMsg::Task {
                text: text.to_string(),
                runner: runner.into(),
                to: None,
                priority: 0,
                resources: resources.iter().map(|key| (*key).into()).collect(),
                depends_on: Vec::new(),
            },
        );
    }

    #[tokio::test]
    async fn turn_chunks_reuse_one_file_and_one_index_row() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let runner = join(&mut inner, "fiction-copper");
            task(&mut inner, &runner, &runner, &[]);
            let job = inner.jobs.values().next().unwrap().clone();
            for seq in 1..=64 {
                let meta = serde_json::json!({
                    "seq": seq,
                    "source": "fiction-copper",
                    "done": seq == 64,
                });
                inner
                    .on_turn_chunk(&job, &meta.to_string(), "chunk\n")
                    .unwrap();
            }
            assert_eq!(std::fs::read_dir(data.join("log/t")).unwrap().count(), 1);
            let index = std::fs::read_to_string(data.join("log/index")).unwrap();
            assert_eq!(index.lines().count(), 1, "{index}");
            assert_eq!(index.split_whitespace().nth(1), Some(job.id.as_str()));
            let file = std::fs::read_dir(data.join("log/t"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let body = std::fs::read_to_string(file).unwrap();
            assert_eq!(body.matches("chunk\n").count(), 64);
            assert_eq!(body.matches("--- source\n").count(), 1);
            assert_eq!(body.matches("--- relay\ndone\n").count(), 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn device_selection_waits_offline_and_only_selected_device_claims() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            let requested = crate::protocol::device_agent_target(
                "*",
                "FICTION-INDIGO.tail.example.",
                "fiction-pilot",
            );
            let selected = inner.resolve_runner(Some(&requested)).unwrap();
            assert_eq!(
                selected,
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-pilot")
            );
            task(&mut inner, &a, &selected, &[]);
            let id = inner.jobs.values().next().unwrap().id.clone();
            assert!(inner.jobs[&id].life == Life::Queued);
            assert!(inner.jobs[&id].execution_device.is_empty());
            assert!(inner
                .waiting_reason(&inner.jobs[&id])
                .unwrap()
                .contains("等待设备 fiction-indigo"));
            let queue: serde_json::Value =
                serde_json::from_slice(&std::fs::read(data.join("log/queue.json")).unwrap())
                    .unwrap();
            assert_eq!(queue[0]["runner"], selected);
            let task_id = crate::jobs::task::owner(&data, &id).unwrap();
            let rec = crate::jobs::task::load(&data, &task_id).unwrap();
            assert!(
                crate::task_cli::render_list_record(&rec).contains("fiction-pilot@fiction-indigo")
            );
            let error = inner
                .resolve_device_runner("fiction-missing", "fiction-pilot")
                .unwrap_err();
            assert!(
                error.contains("未知设备") && error.contains("fiction-copper"),
                "{error}"
            );
            inner.schedule();
            assert!(inner.jobs[&id].life == Life::Queued);
            let b = join(&mut inner, "fiction-indigo");
            inner.schedule();
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(job_host(&inner.jobs[&id]), b);
            assert_eq!(inner.jobs[&id].execution_device, "fiction-indigo");
            for (host, expected) in [(&a, false), (&b, true)] {
                let sent = inner.clients[host].inner.lock().unwrap();
                assert_eq!(
                    sent.q.iter().any(|frame| {
                        matches!(serde_json::from_slice::<ServerMsg>(&frame.frame[4..]).unwrap(),
                        ServerMsg::Job { job_id, .. } if job_id == id)
                    }),
                    expected
                );
            }
            inner.on_client(
                &a,
                ClientMsg::Prog {
                    job_id: id.clone(),
                    scope: Scope::Room,
                    asker: "fiction-pilot".into(),
                    to: None,
                    phase: Phase::Done,
                    text: "wrong device".into(),
                },
            );
            assert!(
                inner.jobs.contains_key(&id),
                "other device cannot finish selected job"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn device_selection_rejects_ambiguous_names_and_preserves_rumi_offline() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(
                &data,
                vec![
                    "fiction-owl.one.example".into(),
                    "fiction-owl.two.example".into(),
                    "fiction-silver".into(),
                ],
            )
            .unwrap();
            assert!(inner
                .resolve_device_runner("fiction-owl", RUMI)
                .unwrap_err()
                .contains("不唯一"));
            let runner = inner
                .resolve_device_runner("fiction-silver", "copilot")
                .unwrap();
            let id = inner
                .assign(
                    &runner,
                    Scope::Room,
                    "fiction-source",
                    None,
                    "fiction task".into(),
                    AskFlags::task(None),
                )
                .unwrap();
            assert!(inner.jobs[&id].rumi);
            assert!(inner.jobs[&id].life == Life::Queued);
            assert!(inner
                .waiting_reason(&inner.jobs[&id])
                .unwrap()
                .contains("不改派"));
            assert_ne!(job_host(&inner.jobs[&id]), a);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn explicit_at_runner_routes_to_registered_mount_device() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            std::fs::create_dir_all(data.join("agents")).unwrap();
            std::fs::write(data.join("agents/max-restaurant.md"), "fiction duty").unwrap();
            let requester = join(&mut inner, "fiction-copper");
            let mounted = join(&mut inner, "fiction-indigo");
            inner.mount(
                &mounted,
                "max-restaurant",
                true,
                Some("/Users/sm0397/Documents/GitHub/max-restaurant".into()),
                None,
            );
            let expected =
                crate::protocol::device_agent_target("*", "fiction-indigo", "max-restaurant");
            inner.on_client(
                &requester,
                ClientMsg::Say {
                    text: "@max-restaurant 看看tv的进展怎么样".into(),
                    ask: true,
                    runner: None,
                    id: String::new(),
                },
            );
            let job = inner.jobs.values().next().expect("job queued");
            assert_eq!(job.runner, expected);
            assert_eq!(job_host(job), mounted);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    fn mount_mention_worker(inner: &mut Inner, host: &str) {
        std::fs::create_dir_all(inner.data.join("agents")).unwrap();
        std::fs::write(inner.data.join("agents/fiction-worker.md"), "fiction duty").unwrap();
        let mount = crate::agent::backends::Mount {
            owner: inner.person_of(host),
            cwd: String::new(),
            context: String::new(),
        };
        inner.mounts.insert("fiction-worker".into(), mount.clone());
        inner.register_device_mount(host, "fiction-worker", &mount);
    }

    #[tokio::test]
    async fn mounted_mention_prefers_sender_device() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let sender = join(&mut inner, "fiction-copper");
            let remote = join(&mut inner, "fiction-indigo");
            mount_mention_worker(&mut inner, &sender);
            mount_mention_worker(&mut inner, &remote);
            let requester = join_seat(
                &mut inner,
                "fiction-requester",
                "fiction-copper",
                false,
                false,
            );
            let expected =
                crate::protocol::device_agent_target("*", "fiction-copper", "fiction-worker");
            for runner in [None, Some("fiction-worker".into())] {
                inner.on_client(
                    &requester,
                    ClientMsg::Say {
                        text: format!("@fiction-worker inspect {}", nid()),
                        ask: true,
                        runner,
                        id: String::new(),
                    },
                );
            }
            task_text(
                &mut inner,
                &requester,
                "fiction-worker",
                "inspect task",
                &[],
            );
            assert_eq!(inner.jobs.len(), 3);
            assert!(inner.jobs.values().all(|job| job.runner == expected));
            assert!(inner.jobs.values().all(|job| job_host(job) == sender));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn mounted_mention_uses_only_online_mount_without_local_mount() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let sender = join(&mut inner, "fiction-copper");
            let offline = join(&mut inner, "fiction-indigo");
            let online = join(&mut inner, "fiction-silver");
            mount_mention_worker(&mut inner, &offline);
            mount_mention_worker(&mut inner, &online);
            inner.drop_peer(&offline, None);
            let expected =
                crate::protocol::device_agent_target("*", "fiction-silver", "fiction-worker");
            for runner in [None, Some("fiction-worker".into())] {
                inner.on_client(
                    &sender,
                    ClientMsg::Say {
                        text: format!("@fiction-worker inspect {}", nid()),
                        ask: true,
                        runner,
                        id: String::new(),
                    },
                );
            }
            task_text(&mut inner, &sender, "fiction-worker", "inspect task", &[]);
            assert_eq!(inner.jobs.len(), 3);
            assert!(inner.jobs.values().all(|job| job.runner == expected));
            assert!(inner.jobs.values().all(|job| job_host(job) == online));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn mounted_mention_ambiguity_lists_completable_candidates() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let sender = join(&mut inner, "fiction-copper");
            for device in ["fiction-indigo", "fiction-silver"] {
                let host = join(&mut inner, device);
                mount_mention_worker(&mut inner, &host);
            }
            for runner in [None, Some("fiction-worker".into())] {
                inner.on_client(
                    &sender,
                    ClientMsg::Say {
                        text: "@fiction-worker inspect".into(),
                        ask: true,
                        runner,
                        id: String::new(),
                    },
                );
            }
            assert!(inner.jobs.is_empty());
            let outbox = inner.clients[&sender].inner.lock().unwrap();
            let errors: Vec<_> = outbox
                .q
                .iter()
                .filter_map(|frame| {
                    match serde_json::from_slice::<ServerMsg>(&frame.frame[4..]).unwrap() {
                        ServerMsg::Err { message } => Some(message),
                        _ => None,
                    }
                })
                .collect();
            assert_eq!(errors.len(), 2);
            for error in errors {
                assert!(
                    error.contains("@*/fiction-indigo/fiction-worker"),
                    "{error}"
                );
                assert!(
                    error.contains("@*/fiction-silver/fiction-worker"),
                    "{error}"
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn mounted_mention_explicit_device_overrides_sender() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let sender = join(&mut inner, "fiction-copper");
            let remote = join(&mut inner, "fiction-indigo");
            mount_mention_worker(&mut inner, &sender);
            mount_mention_worker(&mut inner, &remote);
            let expected =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            for runner in [None, Some(expected.clone())] {
                inner.on_client(
                    &sender,
                    ClientMsg::Say {
                        text: format!("@{expected} inspect {}", nid()),
                        ask: true,
                        runner,
                        id: String::new(),
                    },
                );
            }
            task_text(&mut inner, &sender, &expected, "inspect task", &[]);
            assert_eq!(inner.jobs.len(), 3);
            assert!(inner.jobs.values().all(|job| job.runner == expected));
            assert!(inner.jobs.values().all(|job| job_host(job) == remote));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn mounted_mention_identity_waits_for_offline_holder() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let sender = join(&mut inner, "fiction-copper");
            let holder = join(&mut inner, "fiction-indigo");
            mount_mention_worker(&mut inner, &sender);
            mount_mention_worker(&mut inner, &holder);
            crate::client::device::set_device_mcp_servers(
                &data,
                "fiction-indigo",
                vec!["fiction-login".into()],
            )
            .unwrap();
            inner.drop_peer(&holder, None);
            let expected =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            for runner in [None, Some("fiction-worker".into())] {
                inner.on_client(
                    &sender,
                    ClientMsg::Say {
                        text: format!("@fiction-worker inspect fiction-login {}", nid()),
                        ask: true,
                        runner,
                        id: String::new(),
                    },
                );
            }
            task_text(
                &mut inner,
                &sender,
                "fiction-worker",
                "inspect fiction-login task",
                &[],
            );
            assert_eq!(inner.jobs.len(), 3);
            let now = now_ms();
            for job in inner.jobs.values_mut() {
                job.accepted_ms = now.saturating_sub(OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT + 1);
                job.offline_since_ms = Some(job.accepted_ms);
            }
            assert!(inner
                .jobs
                .values()
                .all(|job| job.runner == expected && job.life == Life::Queued));
            for job in inner.jobs.values() {
                assert!(inner.waiting_reason(job).unwrap().contains("不改派"));
            }
            let wrong =
                crate::protocol::device_agent_target("*", "fiction-copper", "fiction-worker");
            task_text(&mut inner, &sender, &wrong, "inspect fiction-login", &[]);
            assert_eq!(inner.jobs.len(), 3);
            inner.apply_offline_queue_timeout(now, 1_000);
            assert!(inner.jobs.is_empty());
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: 10,
                },
            );
            assert_eq!(rows.len(), 3);
            assert!(rows
                .iter()
                .all(|row| row.phase == "blocked" && row.runner == expected));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn rumi_edit_accepts_sender_device_without_rumi_dev_role() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let host = join_editor(&mut inner, "fiction-copper");
            let asker = inner
                .seats
                .get(&host)
                .expect("sender editor seat")
                .person
                .clone();
            inner.start_rumi(
                &asker,
                RUMI,
                "请修改 src/hub/jobs.rs 并提交".into(),
                Vec::new(),
                String::new(),
            );
            let job = inner.jobs.values().next().expect("job queued");
            assert!(job.edit && job.rumi);
            assert_eq!(job.host, host);
            assert_eq!(job.execution_device, "fiction-copper");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queued_task_has_static_context_without_executor_preparation() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let host = join(&mut inner, "fiction-copper");
            let requester = join_seat(
                &mut inner,
                "fiction-requester",
                "fiction-copper",
                false,
                false,
            );
            let target = crate::protocol::device_agent_target(
                "fiction-pilot",
                "fiction-copper",
                "fiction-pilot",
            );
            task(&mut inner, &host, &target, &["fiction-resource"]);
            task(&mut inner, &requester, &target, &["fiction-resource"]);
            let id = inner
                .jobs
                .values()
                .find(|job| job.life == Life::Queued)
                .unwrap()
                .id
                .clone();
            let task_id = crate::jobs::task::owner(&data, &id).unwrap();
            let rec = crate::jobs::task::load(&data, &task_id).unwrap();
            let bytes = crate::jobs::context::measured_bytes(&rec);
            assert!(bytes > 0);
            let messages: Vec<ServerMsg> = inner.clients[&host]
                .inner
                .lock()
                .unwrap()
                .q
                .iter()
                .map(|item| serde_json::from_slice(&item.frame[4..]).unwrap())
                .collect();
            assert!(!messages.iter().any(|message| matches!(
                message, ServerMsg::Job { job_id, .. } if job_id == &id
            )));
            let saved = crate::jobs::task::load(&data, &task_id).unwrap();
            assert_eq!(crate::jobs::context::measured_bytes(&saved), bytes);
            assert!(inner.jobs[&id].life == Life::Queued);
            assert!(inner.jobs[&id].execution_device.is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn different_editors_claim_device_tasks_and_current_routes_locally() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let copper = join_named(&mut inner, "fiction-copper", "desk-copper", true);
            let indigo = join_named(&mut inner, "fiction-indigo", "desk-indigo", true);
            for (host, device) in [(&copper, "desk-copper"), (&indigo, "desk-indigo")] {
                assert!(inner.seats[host].editor);
                let target = crate::protocol::device_agent_target("*", device, RUMI);
                task(&mut inner, host, &target, &[]);
                inner.on_client(
                    host,
                    ClientMsg::Say {
                        text: format!("fiction current from {device}"),
                        ask: true,
                        runner: None,
                        id: String::new(),
                    },
                );
                let jobs: Vec<_> = inner
                    .jobs
                    .values()
                    .filter(|job| job_host(job) == *host)
                    .collect();
                assert_eq!(jobs.len(), 2);
                for job in &jobs {
                    assert!(
                        job.life == Life::Inflight && job.edit,
                        "text={} edit={} inflight={} status={}",
                        job.text,
                        job.edit,
                        job.life == Life::Inflight,
                        job.status
                    );
                }
                assert!(jobs.iter().all(|job| {
                    crate::protocol::device_agent_parts(&job.runner)
                        .is_some_and(|(_, routed, agent)| routed == device && agent == RUMI)
                }));
                let out = inner.clients[host].inner.lock().unwrap();
                assert_eq!(
                    out.q
                        .iter()
                        .filter(|item| matches!(
                            serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                            ServerMsg::Job { .. }
                        ))
                        .count(),
                    2
                );
                drop(out);
                let current = jobs
                    .iter()
                    .find(|job| job.text.starts_with("fiction current"))
                    .unwrap()
                    .id
                    .clone();
                inner.finish_inflight(host, &current, Phase::Done, "fiction result".into());
            }
            mount_mention_worker(&mut inner, &indigo);
            inner.on_client(
                &copper,
                ClientMsg::Say {
                    text: "@fiction-worker fictional directed task".into(),
                    ask: true,
                    runner: None,
                    id: String::new(),
                },
            );
            let directed = inner
                .jobs
                .values()
                .find(|job| job.text.contains("directed task"))
                .unwrap();
            assert_eq!(job_host(directed), indigo);
            assert!(directed.life == Life::Inflight);
            assert!(
                crate::protocol::device_agent_parts(&directed.runner).is_some_and(
                    |(_, device, agent)| device == "desk-indigo" && agent == "fiction-worker"
                )
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn current_fallback_records_reason_and_runs_on_available_device() {
        for offline in [false, true] {
            for entry in ["say", "task", "dispatch"] {
                let hub = hub().await;
                let data;
                {
                    let mut inner = hub.inner.lock().await;
                    data = inner.data.clone();
                    let local = join_named(&mut inner, "fiction-copper", "desk-copper", true);
                    let remote = join_named(&mut inner, "fiction-indigo", "desk-indigo", true);
                    let sender =
                        join_seat(&mut inner, "fiction-requester", "desk-copper", false, false);
                    if offline {
                        let seat = inner.seats.get_mut(&local).unwrap();
                        seat.editor = false;
                        seat.agent = false;
                        inner.agents.remove("fiction-copper");
                    } else {
                        let target = crate::protocol::device_agent_target("*", "desk-copper", RUMI);
                        for _ in 0..crate::protocol::BACKGROUND_SLOTS {
                            inner
                                .assign(
                                    &target,
                                    Scope::Room,
                                    "fiction-requester",
                                    None,
                                    format!("occupied {}", nid()),
                                    AskFlags::task(None),
                                )
                                .unwrap();
                        }
                    }
                    let text = format!("fiction fallback {entry} offline={offline}");
                    match entry {
                        "say" => {
                            inner.on_client(
                                &sender,
                                ClientMsg::Say {
                                    text: text.clone(),
                                    ask: true,
                                    runner: None,
                                    id: String::new(),
                                },
                            );
                        }
                        "task" => task_text(&mut inner, &sender, "", &text, &[]),
                        "dispatch" => {
                            inner.dispatch(
                                &sender,
                                text.clone(),
                                None,
                                Some("fiction-copper".into()),
                                None,
                                Vec::new(),
                                Vec::new(),
                                None,
                                None,
                                None,
                            );
                        }
                        _ => unreachable!(),
                    }
                    let job = inner
                        .jobs
                        .values()
                        .find(|job| job.text == text)
                        .unwrap_or_else(|| {
                            let out = inner.clients[&sender].inner.lock().unwrap();
                            let errors: Vec<_> = out
                                .q
                                .iter()
                                .filter_map(|item| {
                                    match serde_json::from_slice::<ServerMsg>(&item.frame[4..])
                                        .unwrap()
                                    {
                                        ServerMsg::Err { message } => Some(message),
                                        _ => None,
                                    }
                                })
                                .collect();
                            panic!("missing {text}: {errors:?}");
                        });
                    assert_eq!(job_host(job), remote, "{entry} offline={offline}");
                    assert!(job.life == Life::Inflight);
                    let reason = if offline {
                        "本机设备不在线"
                    } else {
                        "本机无空槽"
                    };
                    assert!(job.status.contains(reason), "{}: {}", text, job.status);
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(data).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn unqualified_room_task_prefers_sender_device_and_keeps_explicit_target() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            let b = join(&mut inner, "fiction-indigo");
            let mount_root = data.join("mounts");
            std::fs::create_dir_all(&mount_root).unwrap();
            let copper_cwd = mount_root.join("fiction-copper");
            let indigo_cwd = mount_root.join("fiction-indigo");
            std::fs::create_dir_all(&copper_cwd).unwrap();
            std::fs::create_dir_all(&indigo_cwd).unwrap();
            inner.mounts.insert(
                RUMI.to_string(),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-copper".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-indigo".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: indigo_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            let target_a = crate::protocol::device_agent_target(
                "fiction-pilot",
                "fiction-copper",
                "fiction-pilot",
            );
            task(&mut inner, &a, "", &[]);
            task(&mut inner, &b, "", &[]);
            task(&mut inner, &b, &target_a, &[]);
            assert_eq!(
                inner.jobs.values().filter(|job| job_host(job) == a).count(),
                2
            );
            assert_eq!(
                inner.jobs.values().filter(|job| job_host(job) == b).count(),
                1
            );
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job_host(job) == a && job.runner == target_a)
                    .count(),
                1
            );
            assert!(inner.jobs.values().any(|job| {
                job_host(job) == a
                    && crate::protocol::device_agent_parts(&job.runner).is_some_and(
                        |(_, device, agent)| device == "fiction-copper" && agent == RUMI,
                    )
            }));
            assert!(inner.jobs.values().any(|job| {
                job_host(job) == b
                    && crate::protocol::device_agent_parts(&job.runner).is_some_and(
                        |(_, device, agent)| device == "fiction-indigo" && agent == RUMI,
                    )
            }));
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job.life == Life::Queued)
                    .count(),
                0
            );
            assert_eq!(inner.resolve_runner(None).unwrap(), "fiction-pilot");
            assert_eq!(inner.resolve_runner(Some(&target_a)).unwrap(), target_a);
            assert_eq!(
                inner.resolve_runner(Some("fiction-away")).unwrap_err(),
                "fiction-away 不在线"
            );
            let missing = crate::protocol::device_agent_target(
                "fiction-pilot",
                "fiction-absent",
                "fiction-pilot",
            );
            assert!(inner
                .resolve_runner(Some(&missing))
                .unwrap_err()
                .contains("不在线"));
            assert_eq!(inner.jobs.len(), 3);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn unqualified_room_task_falls_back_when_sender_device_has_no_slot() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            let mount_root = data.join("mounts");
            std::fs::create_dir_all(&mount_root).unwrap();
            let copper_cwd = mount_root.join("fiction-copper");
            let indigo_cwd = mount_root.join("fiction-indigo");
            std::fs::create_dir_all(&copper_cwd).unwrap();
            std::fs::create_dir_all(&indigo_cwd).unwrap();
            inner.mounts.insert(
                RUMI.to_string(),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-copper".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-indigo".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: indigo_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            let target_a = crate::protocol::device_agent_target("*", "fiction-copper", RUMI);
            for _ in 0..crate::protocol::BACKGROUND_SLOTS {
                inner
                    .assign(
                        &target_a,
                        Scope::Room,
                        "fiction-requester",
                        None,
                        format!("occupied {}", nid()),
                        AskFlags::task(None),
                    )
                    .unwrap();
            }
            inner.dispatch(
                &a,
                "本机满载回落测试".into(),
                None,
                Some("fiction-source".into()),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            let fallback = inner
                .jobs
                .values()
                .find(|job| job.text == "本机满载回落测试")
                .unwrap();
            assert!(
                fallback.status.contains("回落派发"),
                "status={}",
                fallback.status
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn identity_mcp_tasks_route_to_identity_device_and_reject_wrong_device() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "fiction-indigo".into()],
            )
            .unwrap();
            crate::client::device::set_device_mcp_servers(
                &data,
                "fiction-indigo",
                vec!["max-bridge".into()],
            )
            .unwrap();
            task_text(&mut inner, &a, "", "请用 max-bridge 做身份校验", &[]);
            let routed = inner
                .jobs
                .values()
                .find(|job| job.text.contains("max-bridge"))
                .unwrap()
                .clone();
            assert!(routed.life == Life::Queued);
            assert!(crate::protocol::device_agent_parts(&routed.runner)
                .is_some_and(|(_, device, _)| device == "fiction-indigo"));
            let wrong = crate::protocol::device_agent_target("*", "fiction-copper", RUMI);
            task_text(&mut inner, &a, &wrong, "继续 max-bridge 身份任务", &[]);
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job.runner == wrong)
                    .count(),
                0
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn alidocs_link_routes_to_device_with_dingtalk_mcp() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            join(&mut inner, "smc20502");
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "smc20502".into()],
            )
            .unwrap();
            crate::client::device::set_device_mcp_servers(
                &data,
                "smc20502",
                vec!["dingtalk-doc-reader".into()],
            )
            .unwrap();
            let hinted = inner
                .hinted_runner_for_unqualified_room(
                    &a,
                    "请整理 https://alidocs.dingtalk.com/i/nodes/G1DKw2zgV2R0ozlktdrx4pYZVB5r9YAn",
                )
                .unwrap()
                .0
                .expect("device hint");
            assert!(crate::protocol::device_agent_parts(&hinted)
                .is_some_and(|(_, device, agent)| device == "smc20502" && agent == RUMI));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn alidocs_link_without_mcp_device_turns_into_pending_confirmation() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "fiction-indigo".into()],
            )
            .unwrap();
            let error = inner
                .hinted_runner_for_unqualified_room(
                    &a,
                    "看下这个文档 https://alidocs.dingtalk.com/i/nodes/G1DKw2zgV2R0ozlktdrx4pYZVB5r9YAn",
                )
                .unwrap_err();
            assert!(error.contains("待确认"), "{error}");
            assert!(error.contains("dingtalk"), "{error}");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn room_dispatch_without_runner_sticks_to_sender_device_and_honors_identity_guard() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            let mount_root = data.join("mounts");
            std::fs::create_dir_all(&mount_root).unwrap();
            let copper_cwd = mount_root.join("fiction-copper");
            let indigo_cwd = mount_root.join("fiction-indigo");
            std::fs::create_dir_all(&copper_cwd).unwrap();
            std::fs::create_dir_all(&indigo_cwd).unwrap();
            inner.mounts.insert(
                RUMI.to_string(),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-copper".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: copper_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            inner.device_mounts.insert(
                (
                    RUMI.to_string(),
                    "fiction-pilot".into(),
                    "fiction-indigo".into(),
                ),
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: indigo_cwd.to_string_lossy().into_owned(),
                    context: String::new(),
                },
            );
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "fiction-indigo".into()],
            )
            .unwrap();
            crate::client::device::set_device_mcp_servers(
                &data,
                "fiction-indigo",
                vec!["max-bridge".into()],
            )
            .unwrap();
            let from = Some("fiction_source".into());
            inner.dispatch(
                &a,
                "普通房间任务".into(),
                None,
                from.clone(),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            let plain = inner
                .jobs
                .values()
                .find(|job| job.text == "普通房间任务")
                .unwrap();
            assert!(crate::protocol::device_agent_parts(&plain.runner)
                .is_some_and(|(_, device, agent)| device == "fiction-copper" && agent == RUMI));
            inner.dispatch(
                &a,
                "请用 max-bridge 做身份校验".into(),
                None,
                from.clone(),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            let routed = inner
                .jobs
                .values()
                .find(|job| job.text.contains("max-bridge"))
                .unwrap();
            assert!(crate::protocol::device_agent_parts(&routed.runner)
                .is_some_and(|(_, device, _)| device == "fiction-indigo"));
            let wrong = crate::protocol::device_agent_target("*", "fiction-copper", RUMI);
            let before = inner.jobs.len();
            inner.dispatch(
                &a,
                "继续 max-bridge 身份任务".into(),
                Some(wrong),
                from,
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            assert_eq!(inner.jobs.len(), before);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn start_rumi_keeps_edit_on_sender_device_without_role() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join_editor(&mut inner, "fiction-copper");
            inner.on_client(
                &a,
                ClientMsg::Say {
                    text: "请修改 src/hub/jobs.rs 并提交".into(),
                    ask: true,
                    runner: None,
                    id: String::new(),
                },
            );
            let job = inner
                .jobs
                .values()
                .find(|job| job.text.contains("请修改 src/hub/jobs.rs 并提交"))
                .unwrap();
            assert_eq!(job_host(job), a);
            assert!(crate::protocol::device_agent_parts(&job.runner)
                .is_some_and(|(_, device, agent)| device == "fiction-copper" && agent == RUMI));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn automatic_task_with_global_resource_conflict_queues() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            let requester = join_seat(
                &mut inner,
                "fiction-requester",
                "fiction-copper",
                false,
                false,
            );
            task(&mut inner, &a, "fiction-pilot", &["fiction-lock"]);
            let first_id = inner.jobs.values().next().unwrap().id.clone();
            assert_eq!(
                inner.resolve_runner(Some("fiction-pilot")).unwrap(),
                "fiction-pilot"
            );
            task(&mut inner, &requester, "", &[" fiction-lock "]);
            assert_eq!(inner.jobs.len(), 2, "资源冲突时应入队等待，不应直接丢弃");
            let resources = vec!["fiction-lock".into()];
            assert_eq!(
                inner
                    .resolve_runner_for_resources(None, &resources)
                    .unwrap_err(),
                "没有可用 runner：槽位已满或资源冲突"
            );
            let queued = inner
                .jobs
                .values()
                .find(|job| job.life == Life::Queued && job.id != first_id)
                .unwrap();
            assert!(inner.waiting_reason(queued).is_some());
            assert!(queued
                .resources
                .iter()
                .any(|resource| resource == "fiction-lock"));
            inner.jobs.remove(&first_id);
            assert!(inner
                .resolve_runner_for_resources(None, &["fiction-other".into()])
                .is_ok());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dispatch_preflight_blocks_when_identity_capability_is_missing() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let requester = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "fiction-indigo".into()],
            )
            .unwrap();
            crate::client::device::set_device_mcp_servers(
                &data,
                "fiction-indigo",
                vec!["max-bridge".into()],
            )
            .unwrap();
            let wrong = crate::protocol::device_agent_target("*", "fiction-copper", RUMI);
            inner.dispatch(
                &requester,
                "请用 max-bridge 做身份校验".into(),
                Some(wrong),
                Some("fiction-pilot".into()),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            let blocked = crate::jobs::task::list(&data)
                .into_iter()
                .find(|record| record.goal.contains("max-bridge"))
                .expect("blocked task");
            assert_eq!(blocked.status, crate::jobs::task::TaskStatus::Blocked);
            let prompt = blocked
                .confirmation
                .as_ref()
                .expect("pending confirmation")
                .question
                .prompt
                .clone();
            assert!(prompt.contains("未配置身份能力 max-bridge"), "{prompt}");
            assert!(!inner
                .jobs
                .values()
                .any(|job| job.text.contains("max-bridge") && job.life == Life::Inflight));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dispatch_preflight_only_checks_repository_card_workdirs() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let requester = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            let target =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            let mount_key = (
                "fiction-worker".to_string(),
                "fiction-pilot".to_string(),
                "fiction-indigo".to_string(),
            );
            for (case, cwd, expected_issue) in [
                ("unmounted", None, Some("缺少工作目录挂载")),
                ("empty", Some(String::new()), Some("未设置工作目录")),
                (
                    "remote-path",
                    Some("/fictional/remote/repo".to_string()),
                    None,
                ),
                ("valid", Some(data.display().to_string()), None),
            ] {
                inner.device_mounts.remove(&mount_key);
                if let Some(cwd) = cwd {
                    inner.device_mounts.insert(
                        mount_key.clone(),
                        crate::agent::backends::Mount {
                            owner: "fiction-pilot".into(),
                            cwd,
                            context: String::new(),
                        },
                    );
                }
                for text in [
                    "【AIDE卡】\n标题：查询【修复卡】的结果",
                    "【查询卡】\n标题：查询项目",
                    "查询项目状态",
                ] {
                    assert_eq!(
                        inner.preflight_issue_for_dispatch(&target, text),
                        None,
                        "{case}: {text}"
                    );
                }
                for header in ["【修复卡】", "【代码修改卡】"] {
                    let text = format!("  {header}\n标题：修改代码，查询【AIDE卡】不改变卡型");
                    let issue = inner.preflight_issue_for_dispatch(&target, &text);
                    match expected_issue {
                        Some(expected) => {
                            assert!(issue.as_deref().is_some_and(|s| s.contains(expected)));
                        }
                        None => assert_eq!(issue, None),
                    }
                }
                for header in ["【AIDE卡】", "【修复卡】"] {
                    let text = format!("{header}\n标题：{case}");
                    inner.dispatch(
                        &requester,
                        text.clone(),
                        Some(target.clone()),
                        Some("fiction-pilot".into()),
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                        None,
                        None,
                    );
                    if header == "【修复卡】" && expected_issue.is_some() {
                        let record = crate::jobs::task::list(&data)
                            .into_iter()
                            .find(|record| record.goal == text)
                            .expect("blocked fix card");
                        assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
                        assert!(
                            record.result.contains(expected_issue.unwrap()),
                            "{}",
                            record.result
                        );
                        assert!(!inner.jobs.values().any(|job| job.text == text));
                    } else {
                        let job = inner
                            .jobs
                            .values()
                            .find(|job| job.text == text)
                            .expect("card must remain dispatchable");
                        assert_eq!(job.runner, target);
                        assert!(matches!(job.life, Life::Queued | Life::Inflight));
                    }
                }
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn explicit_device_rumi_task_skips_mount_precheck_but_other_agents_do_not() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let requester = join(&mut inner, "fiction-copper");
            join(&mut inner, "fiction-indigo");
            crate::client::device::save_linked_devices(
                &data,
                vec!["fiction-copper".into(), "fiction-indigo".into()],
            )
            .unwrap();
            let rumi_target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            assert!(!inner
                .device_mounts
                .keys()
                .any(|(agent, _, _)| crate::protocol::is_rumi(agent)));
            assert_eq!(inner.runner_workdir_issue(&rumi_target), None);
            inner.dispatch(
                &requester,
                "虚构设备上的 rumi 定向任务".into(),
                Some(rumi_target),
                Some("fiction-pilot".into()),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            assert!(!crate::jobs::task::list(&data).into_iter().any(|record| {
                record.goal.contains("虚构设备上的 rumi 定向任务")
                    && (record.status == crate::jobs::task::TaskStatus::Blocked
                        || record.result.contains("缺少工作目录挂载"))
            }));
            assert!(inner
                .jobs
                .values()
                .any(|job| job.text == "虚构设备上的 rumi 定向任务"));

            let worker_target =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            let issue = inner
                .runner_workdir_issue(&worker_target)
                .expect("non-rumi agent without mount must be flagged");
            assert!(issue.contains("缺少工作目录挂载"), "{issue}");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_repository_reroutes_only_after_threshold_and_preflight() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let original = join(&mut inner, "fiction-indigo");
            let replacement = join(&mut inner, "fiction-copper");
            std::fs::create_dir_all(data.join("agents")).unwrap();
            std::fs::write(data.join("agents/fiction-worker.md"), "fiction duty").unwrap();
            inner.mount(
                &original,
                "fiction-worker",
                true,
                Some("/fiction/remote/repository".into()),
                None,
            );
            inner.register_device_mount(
                &replacement,
                "fiction-worker",
                &crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: "/different/device/repository".into(),
                    context: String::new(),
                },
            );
            inner.drop_peer(&original, None);
            let target =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            flags.loop_on = false;
            let id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "【修复卡】\n标题：修改虚构仓库代码\n规则：文案中的 @ 符号不是指派".into(),
                    flags,
                )
                .unwrap();
            let since = inner.jobs[&id].offline_since_ms.unwrap();
            assert!(inner
                .waiting_reason(&inner.jobs[&id])
                .unwrap()
                .contains("在线同仓设备"));
            inner.apply_offline_queue_timeout(since + 999, 1_000);
            assert_eq!(inner.jobs[&id].runner, target);
            assert_eq!(
                super::super::scheduler::load_queue(&data).unwrap()[&id].offline_since_ms,
                Some(since)
            );

            let mount_key = (
                "fiction-worker".into(),
                "fiction-pilot".into(),
                "fiction-copper".into(),
            );
            inner.device_mounts.get_mut(&mount_key).unwrap().cwd.clear();
            inner.apply_offline_queue_timeout(since + 1_000, 1_000);
            assert_eq!(
                inner.jobs[&id].runner, target,
                "invalid workdir must not be used"
            );
            inner.device_mounts.remove(&mount_key);
            inner.apply_offline_queue_timeout(since + 1_000, 1_000);
            assert_eq!(
                inner.jobs[&id].runner, target,
                "unregistered endpoints must not be used"
            );
            inner.device_mounts.insert(
                mount_key,
                crate::agent::backends::Mount {
                    owner: "fiction-pilot".into(),
                    cwd: "/different/device/repository".into(),
                    context: String::new(),
                },
            );
            inner.apply_offline_queue_timeout(since + 1_000, 1_000);
            let job = &inner.jobs[&id];
            assert_eq!(
                job.runner,
                crate::protocol::device_agent_target(
                    "fiction-pilot",
                    "fiction-copper",
                    "fiction-worker"
                )
            );
            assert_eq!(job.offline_since_ms, None);
            assert_eq!(
                inner.preflight_issue_for_dispatch(&job.runner, &job.goal),
                None
            );
            let record = crate::jobs::task::owner(&data, &id).unwrap();
            assert!(crate::jobs::task::read_log(&data, &record)
                .iter()
                .any(|line| {
                    line["event"] == "guard"
                        && line["note"]
                            .as_str()
                            .is_some_and(|s| s.contains("自动改派"))
                }));
            assert_eq!(
                super::super::scheduler::load_queue(&data).unwrap()[&id].runner,
                job.runner
            );
            inner.schedule();
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(inner.jobs[&id].host, replacement);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_rumi_repository_uses_online_workspace_without_role_pin() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let original = join_editor(&mut inner, "fiction-indigo");
            let replacement = join_editor(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            inner.drop_peer(&original, None);
            let target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            let id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "【代码修改卡】\n标题：修改 rumi 的调度".into(),
                    flags,
                )
                .unwrap();
            inner.jobs.get_mut(&id).unwrap().offline_since_ms =
                Some(now_ms().saturating_sub(inner.offline_queue_reroute_ms() + 1));
            inner.schedule();
            let job = &inner.jobs[&id];
            assert!(job.life == Life::Inflight);
            assert!(job.rumi);
            assert_eq!(job.host, replacement);
            assert_eq!(job.execution_device, "fiction-copper");
            assert_eq!(
                inner.preflight_issue_for_dispatch(&job.runner, &job.goal),
                None
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_identity_and_explicit_mentions_block_without_reassignment() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let original = join_editor(&mut inner, "fiction-indigo");
            join_editor(&mut inner, "fiction-copper");
            for device in ["fiction-indigo", "fiction-copper"] {
                crate::client::device::set_device_mcp_servers(
                    &data,
                    device,
                    vec!["fiction-login".into()],
                )
                .unwrap();
            }
            inner.drop_peer(&original, None);
            let target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            for text in [
                "【修复卡】\n规则：用 fiction-login 登录态",
                "@fiction-worker 【修复卡】\n标题：明确指定",
                "【修复卡】\n执行者：@fiction-worker",
            ] {
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.loop_on = false;
                let id = inner
                    .assign(
                        &target,
                        Scope::Room,
                        "fiction-pilot",
                        None,
                        text.into(),
                        flags,
                    )
                    .unwrap();
                let now = now_ms();
                let job = inner.jobs.get_mut(&id).unwrap();
                job.accepted_ms = now.saturating_sub(OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT + 1);
                job.offline_since_ms = Some(job.accepted_ms);
                let before_timeout = job.accepted_ms + OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT - 1;
                inner.apply_offline_queue_timeout(before_timeout, 1_000);
                assert!(inner.jobs[&id].life == Life::Queued);
                assert_eq!(crate::cli::active_running_jobs(&data), 0);
                let job = &inner.jobs[&id];
                let reason = inner.waiting_reason(job).unwrap();
                assert!(
                    reason.contains("身份/登录态") || reason.contains("显式 @"),
                    "{reason}"
                );
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(id.clone()),
                        limit: 1,
                    },
                );
                assert!(crate::jobs_cli::render_list(&rows).contains("等待设备 fiction-indigo"));
                inner.apply_offline_queue_timeout(now, 1_000);
                assert!(!inner.jobs.contains_key(&id));
                let record = crate::jobs::task::owner(&data, &id)
                    .and_then(|id| crate::jobs::task::load(&data, &id))
                    .unwrap();
                assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
                assert_eq!(record.runner, target);
                assert_eq!(crate::cli::active_running_jobs(&data), 0);
                let question = &record.confirmation.as_ref().unwrap().question;
                assert_eq!(question.options[0].id, "continue_wait");
                assert_eq!(question.options[1].id, "cancel");
                assert!(record.result.contains("等待设备 fiction-indigo"));
                let answer = crate::protocol::TaskAnswer {
                    task_id: record.id.clone(),
                    question_id: question.id.clone(),
                    version: question.version.clone(),
                    submission_id: nid(),
                    choice: Some(
                        if text.contains("fiction-login") {
                            "continue_wait"
                        } else {
                            "cancel"
                        }
                        .into(),
                    ),
                    text: String::new(),
                };
                inner.answer_task("fiction-pilot", &answer).unwrap();
                if answer.choice.as_deref() == Some("continue_wait") {
                    let resumed = inner.jobs.values().find(|job| job.parent == id).unwrap();
                    assert_eq!(resumed.runner, target);
                    assert!(resumed.life == Life::Queued);
                    assert!(resumed.offline_since_ms.unwrap() >= now);
                    let resumed_id = resumed.id.clone();
                    inner.cancel_job("fiction-pilot", &resumed_id).unwrap();
                }
                assert_eq!(
                    crate::jobs::task::load(&data, &record.id).unwrap().status,
                    crate::jobs::task::TaskStatus::Cancelled
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_clock_resets_when_original_device_reconnects() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let original = join_editor(&mut inner, "fiction-indigo");
            join_editor(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            inner.drop_peer(&original, None);
            let target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.depends_on = vec!["fiction-dependency".into()];
            let id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "【修复卡】\n标题：修改虚构仓库".into(),
                    flags,
                )
                .unwrap();
            inner.jobs.get_mut(&id).unwrap().offline_since_ms = Some(1);
            let original = join_editor(&mut inner, "fiction-indigo");
            assert_eq!(inner.jobs[&id].offline_since_ms, None);
            inner.drop_peer(&original, None);
            inner.schedule();
            let since = inner.jobs[&id].offline_since_ms.unwrap();
            inner.apply_offline_queue_timeout(since + 999, 1_000);
            assert_eq!(inner.jobs[&id].runner, target);
            inner.apply_offline_queue_timeout(since + 1_000, 1_000);
            assert_ne!(inner.jobs[&id].runner, target);
            assert_eq!(inner.jobs[&id].depends_on, ["fiction-dependency"]);
            assert!(inner.jobs[&id].life == Life::Queued);
        }

        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_jobs_cancel_legacy_preserves_original_log_and_other_jobs() {
        let hub = hub().await;
        let data;
        let id;
        let other;
        let original_log;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            join_editor(&mut inner, "fiction-copper");
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            let target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "legacy offline identity @fiction-worker".into(),
                    AskFlags::task(None),
                )
                .unwrap();
            other = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "other legacy job".into(),
                    AskFlags::task(None),
                )
                .unwrap();
            assert!(crate::jobs::task::owner(&data, &id).is_none());
            assert!(inner.cancel_job("fiction-stranger", &id).is_err());
            assert_eq!(crate::cli::active_running_jobs(&data), 0);
            original_log = std::fs::read(data.join("log/jobs")).unwrap();
        }
        assert_eq!(
            crate::jobs_cli::cancel(&[
                id.clone(),
                "--data".into(),
                data.display().to_string(),
                "--port".into(),
                hub.addr.port().to_string(),
            ])
            .await,
            0
        );
        {
            let inner = hub.inner.lock().await;
            assert!(!inner.jobs.contains_key(&id));
            assert!(inner.jobs.contains_key(&other));
            assert!(std::fs::read(data.join("log/jobs"))
                .unwrap()
                .starts_with(&original_log));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(id.clone()),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].result, STOPPED);
            assert_eq!(rows[0].phase, "error");
            assert!(rows[0].task.contains("legacy offline identity"));
            assert!(crate::jobs::task::owner(&data, &id).is_none());
            assert!(!super::super::scheduler::load_queue(&data)
                .unwrap()
                .contains_key(&id));
        }
        assert_eq!(
            crate::jobs_cli::cancel(&[
                id,
                "--data".into(),
                data.display().to_string(),
                "--port".into(),
                hub.addr.port().to_string(),
            ])
            .await,
            0
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_jobs_cancel_one_inflight_preserves_same_task_successor() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let runner = join_editor(&mut inner, "fiction-copper");
            let target = crate::protocol::device_agent_target("*", "fiction-copper", RUMI);
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            let id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "first fixture".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&id].life == Life::Inflight);
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.parent = id.clone();
            flags.depends_on = vec!["fiction-unfinished-dependency".into()];
            let other = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "same task successor".into(),
                    flags,
                )
                .unwrap();
            let owner = crate::jobs::task::owner(&data, &id).unwrap();
            assert_eq!(
                crate::jobs::task::owner(&data, &other).as_ref(),
                Some(&owner)
            );
            inner.cancel_job("fiction-pilot", &id).unwrap();
            assert!(inner.jobs[&id].isolated_stop);
            inner.finish_inflight(&runner, &id, Phase::Done, "late fixture answer".into());
            assert!(!inner.jobs.contains_key(&id));
            assert!(inner.jobs.contains_key(&other));
            assert_ne!(
                crate::jobs::task::load(&data, &owner).unwrap().status,
                crate::jobs::task::TaskStatus::Cancelled
            );
            inner.cancel_job("fiction-pilot", &other).unwrap();
            assert!(!inner.jobs.contains_key(&other));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn offline_queue_timeout_turns_into_confirmation_with_continue_or_cancel() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let requester = join(&mut inner, "fiction-copper");
            let offline = join(&mut inner, "fiction-indigo");
            std::fs::create_dir_all(data.join("agents")).unwrap();
            std::fs::write(data.join("agents/fiction-worker.md"), "fiction duty").unwrap();
            inner.mount(
                &offline,
                "fiction-worker",
                true,
                Some(data.display().to_string()),
                None,
            );
            inner.drop_peer(&offline, None);
            crate::client::device::save_linked_devices(&data, vec!["fiction-indigo".into()])
                .unwrap();
            let target =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            inner.dispatch(
                &requester,
                "离线排队提醒测试".into(),
                Some(target),
                Some("fiction-pilot".into()),
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                None,
            );
            let queued_id = inner
                .jobs
                .values()
                .find(|job| job.text == "离线排队提醒测试")
                .map(|job| job.id.clone())
                .expect("queued job");
            if let Some(job) = inner.jobs.get_mut(&queued_id) {
                job.accepted_ms = now_ms().saturating_sub(OFFLINE_QUEUE_WAIT_REMIND_MS_DEFAULT + 1);
                job.offline_since_ms = Some(job.accepted_ms);
            }
            inner.apply_offline_queue_timeout(now_ms(), 1_000);
            assert!(
                !inner.jobs.contains_key(&queued_id),
                "timeout reminder should stop queued execution"
            );
            let blocked = crate::jobs::task::owner(&data, &queued_id)
                .and_then(|id| crate::jobs::task::load(&data, &id))
                .expect("blocked task record");
            assert_eq!(blocked.status, crate::jobs::task::TaskStatus::Blocked);
            let question = &blocked
                .confirmation
                .as_ref()
                .expect("timeout confirmation")
                .question;
            assert!(
                question.prompt.contains("继续等或取消"),
                "{}",
                question.prompt
            );
            assert_eq!(
                question
                    .options
                    .iter()
                    .map(|option| option.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["continue_wait", "cancel"]
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    fn last_err(inner: &Inner, host: &str) -> Option<String> {
        let sent = inner.clients[host].inner.lock().unwrap();
        sent.q.iter().rev().find_map(|frame| {
            match serde_json::from_slice::<ServerMsg>(&frame.frame[4..]).ok()? {
                ServerMsg::Err { message } => Some(message),
                _ => None,
            }
        })
    }

    #[tokio::test]
    async fn resume_and_continue_keep_original_device_when_same_agent_is_elsewhere() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let copper = join(&mut inner, "fiction-copper");
            let indigo = join(&mut inner, "fiction-indigo");
            mount_mention_worker(&mut inner, &copper);
            mount_mention_worker(&mut inner, &indigo);
            let pinned =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            task_text(
                &mut inner,
                &indigo,
                &pinned,
                "在独立 worktree 修改仓库并提交",
                &[],
            );
            inner.schedule();
            let job = inner.jobs.values().next().cloned().expect("pinned job");
            assert_eq!(job_host(&job), indigo);
            assert_eq!(job.execution_device, "fiction-indigo");
            let task_id = crate::jobs::task::owner(&data, &job.id).unwrap();
            inner.archive(&job, "paused", "执行端重启/断线，进程已不在");
            inner.jobs.remove(&job.id);
            // 模拟已落盘但 runner 字段被写成未限定名的暂停卡。
            let mut record = crate::jobs::task::load(&data, &task_id).unwrap();
            record.runner = "fiction-worker".into();
            record.execution_device = "fiction-indigo".into();
            record.status = crate::jobs::task::TaskStatus::Paused;
            crate::jobs::task::save(&data, &record).unwrap();
            inner
                .control_task(
                    "fiction-pilot",
                    &task_id,
                    crate::protocol::TaskAction::Resume,
                )
                .unwrap();
            let resumed = inner
                .jobs
                .values()
                .find(|candidate| candidate.id != job.id)
                .cloned()
                .expect("resumed job");
            assert_eq!(resumed.runner, pinned);
            assert_eq!(job_host(&resumed), indigo);
            assert_ne!(job_host(&resumed), copper);

            // 同名 agent 多设备时，continue 也必须钉原设备。
            let mut continued = inner.jobs.remove(&resumed.id).unwrap();
            continued.runner = "fiction-worker".into();
            continued.execution_device = "fiction-indigo".into();
            let mut record = crate::jobs::task::load(&data, &task_id).unwrap();
            record.status = crate::jobs::task::TaskStatus::Running;
            crate::jobs::task::save(&data, &record).unwrap();
            inner.spawn_continue(
                &continued,
                "继续在独立 worktree 修改仓库并提交",
                "已完成一部分",
                &crate::agent::job_loop::Checkpoint::default(),
            );
            let child = inner
                .jobs
                .values()
                .find(|candidate| candidate.parent == continued.id)
                .cloned()
                .expect("continued job");
            assert_eq!(child.runner, pinned);
            assert_eq!(job_host(&child), indigo);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn in_job_same_agent_followup_without_parent_is_rejected() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let copper = join(&mut inner, "fiction-copper");
            let indigo = join(&mut inner, "fiction-indigo");
            mount_mention_worker(&mut inner, &copper);
            mount_mention_worker(&mut inner, &indigo);
            let pinned =
                crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker");
            task_text(
                &mut inner,
                &indigo,
                &pinned,
                "在独立 worktree 修改仓库并提交",
                &[],
            );
            inner.schedule();
            assert_eq!(inner.jobs.len(), 1);
            let before = inner.jobs.keys().cloned().collect::<Vec<_>>();
            task_text(
                &mut inner,
                &indigo,
                "fiction-worker",
                "再开一张同类修复卡继续改仓库",
                &[],
            );
            assert_eq!(inner.jobs.len(), 1);
            assert_eq!(inner.jobs.keys().cloned().collect::<Vec<_>>(), before);
            let err = last_err(&inner, &indigo).expect("rejection");
            assert!(err.contains("父卡") && err.contains("拒绝"), "{err}");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn identity_card_is_not_rerouted_by_pure_runner_policy() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let original = join_editor(&mut inner, "fiction-indigo");
            let copper = join_editor(&mut inner, "fiction-copper");
            for device in ["fiction-indigo", "fiction-copper"] {
                crate::client::device::set_device_mcp_servers(
                    &data,
                    device,
                    vec!["fiction-login".into()],
                )
                .unwrap();
            }
            inner.drop_peer(&original, None);
            let target = crate::protocol::device_agent_target("*", "fiction-indigo", RUMI);
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            flags.loop_on = false;
            let id = inner
                .assign(
                    &target,
                    Scope::Room,
                    "fiction-pilot",
                    None,
                    "【修复卡】\n规则：用 fiction-login 登录态改仓库".into(),
                    flags,
                )
                .unwrap();
            let offline_since = now_ms().saturating_sub(inner.offline_queue_reroute_ms() + 1);
            let job = inner.jobs.get_mut(&id).unwrap();
            job.offline_since_ms = Some(offline_since);
            inner.schedule();
            let job = inner.jobs.get(&id).expect("identity job stays queued");
            assert_eq!(job.runner, target);
            assert_ne!(job.host, copper);
            let reason = inner
                .offline_queue_pin_reason(job)
                .expect("identity stays pinned");
            assert!(
                reason.contains("身份") || reason.contains("登录"),
                "{reason}"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
