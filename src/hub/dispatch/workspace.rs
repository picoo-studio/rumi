//! Workspace requests shared by room clients, silent RPC, and local tools.

use crate::hub::{
    jobs::StartIndependentOutcome, scheduler::normalize_resources, types::HUB_CHAT_HOST, Inner,
};
use rumi_core::protocol::{now_ms, valid_source, ClientMsg, ServerMsg};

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

impl Inner {
    pub(in crate::hub) fn task_tool_local(
        &mut self,
        request: crate::agent::tools::task::TaskToolRequest,
    ) -> Result<serde_json::Value, String> {
        match request {
            crate::agent::tools::task::TaskToolRequest::Read { args } => {
                super::task_queries::execute_read(&self.data, &args)
            }
            crate::agent::tools::task::TaskToolRequest::ReadAccess { access, args } => {
                self.task_read_local(&access, &args)
            }
            crate::agent::tools::task::TaskToolRequest::Link {
                task_id,
                kind,
                reference,
                open,
                label,
                ..
            } => {
                let (task_id, link) = crate::task_ops::link_task(
                    &self.data,
                    &task_id,
                    &kind,
                    &reference,
                    open,
                    label,
                )?;
                Ok(crate::agent::tools::task::link_receipt(task_id, link))
            }
            crate::agent::tools::task::TaskToolRequest::Create {
                text,
                runner,
                priority,
                resources,
                depends_on,
                from,
                dispatch,
                agent_driver,
                origin,
                decision_scope,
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
                    HUB_CHAT_HOST,
                    who,
                    text,
                    runner.clone(),
                    false,
                    priority,
                    resources,
                    depends_on,
                    None,
                    false,
                    Some(dispatch),
                    agent_driver,
                    origin,
                )? {
                    StartIndependentOutcome::Created {
                        task_id,
                        dispatch_id,
                    } => {
                        let pins = crate::ledger::decision::pin_task(&self.data, &task_id, &decision_scope)?;
                        let mut receipt =
                            self.created_task_receipt(&task_id, dispatch_id.as_deref(), &runner);
                        receipt["note"] = serde_json::json!(
                            "建卡成功；不代表执行器已接单。请引用 task_id，当前状态用 show 核对。"
                        );
                        receipt["decision_refs"] = serde_json::json!(pins.iter().map(|pin| format!("{}@v{}", pin.id, pin.revision)).collect::<Vec<_>>());
                        Ok(receipt)
                    }
                    StartIndependentOutcome::Reused { task_id, phase } => {
                        let pins = crate::ledger::decision::pin_task(&self.data, &task_id, &decision_scope)?;
                        let mut receipt = self.reused_create_receipt(&task_id, phase);
                        receipt["decision_refs"] = serde_json::json!(pins.iter().map(|pin| format!("{}@v{}", pin.id, pin.revision)).collect::<Vec<_>>());
                        Ok(receipt)
                    }
                }
            }
            crate::agent::tools::task::TaskToolRequest::Continue {
                task_id,
                text,
                from,
            } => {
                let note = self.continue_task(&from, &task_id, &text)?;
                Ok(serde_json::json!({
                    "task_id": task_id,
                    "phase": "continue",
                    "status": "running",
                    "note": note
                }))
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
            crate::agent::tools::task::TaskToolRequest::Update {
                task_id,
                priority,
                resources,
                depends_on,
                from,
            } => {
                self.update_task(&from, &task_id, priority, resources, depends_on)?;
                Ok(serde_json::json!({
                    "task_id": task_id,
                    "phase": "update",
                    "note": "任务调度信息已更新"
                }))
            }
            crate::agent::tools::task::TaskToolRequest::Defer {
                task_id,
                deferred,
                from,
            } => {
                let cleared = deferred.is_none();
                let rec = self.defer_task(&from, &task_id, deferred)?;
                Ok(serde_json::json!({
                    "task_id": rec.id,
                    "phase": if cleared { "deferred_cleared" } else { "deferred" },
                    "status": rec.status.as_str(),
                    "deferred": rec.deferred,
                    "note": if cleared {
                        "已清除异步复查信息"
                    } else {
                        "已登记异步复查；到期由调度续跑同一张卡，不占着执行位等"
                    }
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
        }
    }

    pub(in crate::hub) fn defer_task(
        &mut self,
        who: &str,
        id: &str,
        deferred: Option<crate::ledger::task::DeferredFollowUpInput>,
    ) -> Result<crate::ledger::task::TaskRecord, String> {
        let canonical = crate::task_ops::resolve_task_id(&self.data, id).ok_or("任务不存在")?;
        let record = crate::ledger::task::load(&self.data, &canonical)
            .ok_or("任务记录不存在")?;
        if !record.source.from.trim().is_empty()
            && !crate::ledger::control::same_requester_identity(&record.source.from, who)
            && !self.acts_for_owner(who, &record.source.from)
        {
            return Err(format!(
                "只能由原任务提出人或代主人执行的 rumi 登记复查（当前「{who}」，提出人「{}」）",
                record.source.from
            ));
        }
        let cleared = deferred.is_none();
        let rec = crate::ledger::task::set_deferred(&self.data, &canonical, deferred)?;
        crate::ledger::task::append_log(
            &self.data,
            &canonical,
            if cleared { "defer:clear" } else { "defer:set" },
            None,
            "",
            who,
        );
        self.schedule();
        self.publish_tasks();
        Ok(rec)
    }

    fn task_read_local(
        &self,
        access: &crate::agent::tools::task_read::Access,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let scope = rumi_core::protocol::Scope::Room;
        super::task_queries::execute_rpc_with(&self.data, access, args, |channel| {
            Ok(crate::hub::session_route::visible_executor_tasks(
                self,
                scope,
                access.asker(),
                channel.as_deref(),
            ))
        })
    }

    pub(in crate::hub) fn note_tool_local(
        &mut self,
        request: crate::agent::tools::note::NoteToolRequest,
    ) -> Result<serde_json::Value, String> {
        let action = request.args.get("action").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
        let mut out = crate::agent::tools::note::execute_request_in(&self.data, request)?;
        if matches!(action.as_str(), "decision_confirm" | "decision_retract") {
            let decision_id = out.pointer("/decision/id").and_then(serde_json::Value::as_str).unwrap_or("");
            let ids: Vec<String> = out["affected_crons"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|row| row.get("id").and_then(serde_json::Value::as_str).map(str::to_string))
                .collect();
            let reason = if action == "decision_confirm" {
                format!("口径 {decision_id} 已替代旧版，待核对更新")
            } else {
                format!("口径 {decision_id} 已撤销，待核对更新")
            };
            let mut paused = Vec::new();
            for id in ids {
                if self.pause_cron_for_decision(&id, &reason)? {
                    paused.push(id);
                }
            }
            if !paused.is_empty() {
                out["paused_crons"] = serde_json::json!(paused);
            }
        }
        Ok(out)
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
        // 缺省自动路由：按能力与在线状态挑执行位置，用户不需要知道执行器。
        self.resolve_runner_for_resources((!runner.is_empty()).then_some(runner), resources)
    }

    /// 静默连接（任务执行中的 rumi_task 工具）建任务；回执统一走 CREATE_RECEIPT_PREFIX。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_task_from_silent(
        &mut self,
        text: String,
        runner: String,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        dispatch: Option<rumi_core::protocol::TaskDispatchSpec>,
        agent_driver: Option<rumi_core::protocol::AgentDriverSpec>,
        origin: crate::ledger::task::TaskOrigin,
        decision_scope: String,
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
        let resources = normalize_resources(resources)?;
        let runner = self.resolve_delegated_runner(&runner, &resources)?;
        if let Some(message) = self.identity_runner_rejection(&runner, &text) {
            return Err(message);
        }
        match self.start_independent(
            name,
            &who,
            text,
            runner,
            false,
            priority,
            resources,
            depends_on,
            None,
            false,
            Some(dispatch),
            agent_driver,
            origin,
        )? {
            StartIndependentOutcome::Created { task_id, .. } => {
                crate::ledger::decision::pin_task(&self.data, &task_id, &decision_scope)?;
                Ok(())
            }
            StartIndependentOutcome::Reused { task_id, phase } => {
                crate::ledger::decision::pin_task(&self.data, &task_id, &decision_scope)?;
                self.send_silent_create_receipt(name, self.reused_create_receipt(&task_id, phase));
                Ok(())
            }
        }
    }

    /// `connected` is the authenticated room identity; only silent RPC uses `from`.
    pub(super) fn handle_workspace_request(
        &mut self,
        name: &str,
        connected: Option<&str>,
        msg: ClientMsg,
    ) -> bool {
        let silent = connected.is_none();
        let mut refresh_on_error = false;
        let reply = match msg {
            ClientMsg::RoomResult { id, offset } => {
                let result = crate::hub::room_result::read(&self.data, &id, offset);
                Ok(Some(ServerMsg::RoomResult { id, result }))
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
            ClientMsg::TaskToolRead { id, args } => {
                let (result, error) =
                    match super::task_queries::execute_read(&self.data, &args) {
                        Ok(value) => (Some(value), None),
                        Err(message) => (None, Some(message)),
                    };
                Ok(Some(ServerMsg::TaskToolReadResult { id, result, error }))
            }
            ClientMsg::TaskRead {
                id,
                action: _,
                args,
                asker,
                room,
            } => {
                let (result, error) = match crate::agent::tools::task_read::Access::for_rpc(
                    &asker, room,
                )
                .and_then(|access| self.task_read_local(&access, &args)) {
                    Ok(value) => (Some(value), None),
                    Err(message) => (None, Some(message)),
                };
                Ok(Some(ServerMsg::TaskReadResult { id, result, error }))
            }
            ClientMsg::TaskUpdate {
                id,
                priority,
                resources,
                depends_on,
                from,
            } => request_actor(connected, from.as_deref())
                .and_then(|who| self.update_task(who, &id, priority, resources, depends_on))
                .map(|()| {
                    silent.then(|| sys_reply(format!("任务 {id} 调度信息已更新")))
                }),
            ClientMsg::TaskDefer {
                id,
                deferred,
                clear,
                from,
            } => {
                let parsed = if clear {
                    if deferred.is_some() {
                        Err("TaskDefer 的 clear 不能和 deferred 同传".to_string())
                    } else {
                        Ok(None)
                    }
                } else {
                    match deferred {
                        Some(value) => serde_json::from_value::<
                            crate::ledger::task::DeferredFollowUpInput,
                        >(value)
                        .map(Some)
                        .map_err(|error| format!("复查信息无效：{error}")),
                        None => Err("TaskDefer 缺少 deferred".into()),
                    }
                };
                request_actor(connected, from.as_deref())
                    .and_then(|who| {
                        let input = parsed?;
                        self.defer_task(who, &id, input)
                    })
                    .map(|rec| {
                        silent.then(|| {
                            sys_reply(if rec.deferred.is_some() {
                                format!("任务 {id} 已登记异步复查")
                            } else {
                                format!("任务 {id} 的异步复查已清除")
                            })
                        })
                    })
            }
            ClientMsg::JobCancel { id, from } => request_actor(connected, from.as_deref())
                // 静默调用方的确认只回到那条连接，不进对话，不算对话里已有停止确认。
                .and_then(|who| self.cancel_job(who, &id, !silent))
                // 重复点停止不重复回执；静默调用方仍需一条确认。
                .map(|stopped| {
                    let reply = (silent || stopped).then(|| sys_reply(format!("job {id} 已停止")));
                    if let (false, true, Some(msg)) = (silent, stopped, reply.as_ref()) {
                        self.record_stop_ack(&id, msg);
                    }
                    reply
                }),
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
            ClientMsg::TaskLink {
                id,
                kind,
                reference,
                open,
                label,
                from,
            } => {
                refresh_on_error = !silent;
                // 链接是卡面注解，沿用本地挂链接的口径：不另设提出人门禁。
                request_actor(connected, from.as_deref())
                    .and_then(|_| {
                        crate::task_ops::link_task(&self.data, &id, &kind, &reference, open, label)
                            .map(|_| ())
                    })
                    .map(|()| {
                        silent.then(|| sys_reply(format!("任务 {id} 已挂链接 {kind}:{reference}")))
                    })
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
            ClientMsg::CronRead { id, action, args } => {
                let (result, error) = match crate::agent::tools::cron::read_local(
                    &self.data,
                    &action,
                    &args,
                ) {
                    Ok(value) => (Some(value), None),
                    Err(message) => (None, Some(message)),
                };
                Ok(Some(ServerMsg::CronReadResult { id, result, error }))
            }
            ClientMsg::CronPatch {
                id,
                cron_id,
                patch,
                from,
            } => {
                let (result, error) = match self.cron_tool_local(
                    crate::agent::tools::cron::CronToolRequest::Patch {
                        id: cron_id,
                        patch,
                        from,
                    },
                ) {
                    Ok(value) => (Some(value), None),
                    Err(message) => (None, Some(message)),
                };
                Ok(Some(ServerMsg::CronPatchResult { id, result, error }))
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
}
