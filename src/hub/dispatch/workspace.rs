//! Workspace requests shared by room clients, silent RPC, and local tools.

use crate::hub::{
    jobs::StartIndependentOutcome, scheduler::normalize_resources, types::HUB_CHAT_HOST, Inner,
};
use rumi_core::protocol::{now_ms, valid_source, ClientMsg, ServerMsg};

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

impl Inner {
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

    pub(in crate::hub) fn task_tool_local(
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
                    HUB_CHAT_HOST,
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
                        let mut receipt =
                            self.created_task_receipt(&task_id, dispatch_id.as_deref(), &runner);
                        receipt["note"] = serde_json::json!(
                            "建卡成功；不代表执行器已接单。请引用 task_id，当前状态用 show 核对。"
                        );
                        Ok(receipt)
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

    pub(in crate::hub) fn note_tool_local(
        &mut self,
        request: crate::agent::tools::note::NoteToolRequest,
    ) -> Result<serde_json::Value, String> {
        crate::agent::tools::note::execute_request_in(&self.data, request)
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
            return Err("create 缺 assignee：请显式指定执行器；本次未建卡".into());
        }
        self.resolve_runner_for_resources(Some(runner), resources)
    }

    /// 静默连接（任务执行中的 rumi_task 工具）建任务；回执统一走 CREATE_RECEIPT_PREFIX。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_task_from_silent(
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
}
