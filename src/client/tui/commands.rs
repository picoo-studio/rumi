//! commands responsibility extracted from the event loop.

use super::*;

pub(super) enum StopSource {
    Esc,
    CtrlC,
    Command,
}

enum StopTarget {
    Job(String),
    Task(String),
}

pub(super) enum StopResult {
    Stopped,
    NoTarget,
    Failed,
}

fn visible_task(ui: &UiState, task: &rumi_core::protocol::Task) -> bool {
    match &ui.view {
        View::Room => task.scope == Scope::Room,
        View::Dm(peer) => task.scope == Scope::Dm && task.peer.as_ref() == Some(peer),
    }
}

fn task_running(task: &rumi_core::protocol::Task) -> bool {
    super::task_view::group(super::task_view::list_status(task))
        == super::task_view::group("running")
}

fn selected_stoppable_task(ui: &UiState) -> Option<String> {
    let selected = ui.tasks.selected_id()?;
    ui.tasks
        .records()
        .iter()
        .find(|task| {
            task.id == selected
                && visible_task(ui, task)
                && (task_running(task) || task.status == "queued")
        })
        .map(|task| task.id.clone())
}

fn explicit_stop_target(ui: &UiState, id: &str) -> StopTarget {
    let task_hit =
        ui.tasks.records().iter().any(|task| {
            task.id == id || task.job_id == id || task.jobs.iter().any(|job| job == id)
        });
    if task_hit {
        StopTarget::Task(id.into())
    } else {
        StopTarget::Job(id.into())
    }
}

fn current_stop_target(ui: &UiState) -> Option<StopTarget> {
    super::activity::submission_job(ui)
        .map(|id| StopTarget::Job(id.into()))
        .or_else(|| {
            (ui.progress.submission.is_none() && ui.tasks.page == tasks::Page::Tasks)
                .then_some(())
                .and_then(|_| selected_stoppable_task(ui).map(StopTarget::Task))
        })
}

fn send_stop(
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    target: StopTarget,
) -> Result<(), &'static str> {
    let Some(tx) = net_tx else {
        return Err("还没连上，无法中断当前运行");
    };
    let msg = match target {
        StopTarget::Job(id) => ClientMsg::JobCancel { id, from: None },
        StopTarget::Task(id) => ClientMsg::TaskControl {
            id,
            action: rumi_core::protocol::TaskAction::Stop,
            from: None,
        },
    };
    tx.try_send(msg).map_err(|_| "中断请求没发出去")
}

fn request_task_pages(net_tx: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(tx) = net_tx else {
        return false;
    };
    let tasks_ok = tx.try_send(ClientMsg::Tasks).is_ok();
    let crons_ok = tx.try_send(ClientMsg::Crons).is_ok();
    tasks_ok || crons_ok
}

pub(super) fn request_stop(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
    target: Option<&str>,
    source: StopSource,
) -> StopResult {
    let implicit = target.is_none();
    let target = target
        .map(|id| explicit_stop_target(ui, id))
        .or_else(|| current_stop_target(ui));
    match target {
        Some(target) => match send_stop(net_tx, target) {
            Ok(()) => {
                if implicit && super::activity::pending_stop(ui) {
                    super::activity::submission_stop_sent(ui);
                }
                ui.toast = match source {
                    StopSource::Esc => "Esc 已发送停止排队或会话请求".into(),
                    StopSource::CtrlC => "Ctrl-C 已发送停止排队或会话请求".into(),
                    StopSource::Command => "/stop 已发送停止排队或会话请求".into(),
                };
                StopResult::Stopped
            }
            Err(reason) => {
                ui.toast = reason.into();
                StopResult::Failed
            }
        },
        None => {
            if implicit && ui.progress.submission.is_some() {
                if net_tx.is_none() {
                    ui.toast = "还没连上，无法停止排队或会话".into();
                    return StopResult::Failed;
                }
                super::activity::request_submission_stop(ui);
                ui.toast = "等待提交分配后停止排队或会话".into();
                StopResult::Stopped
            } else if inflight.is_some() {
                stop_job(inflight);
                ui.toast = match source {
                    StopSource::Esc => "Esc 已停本地运行".into(),
                    StopSource::CtrlC => "Ctrl-C 已停本地运行".into(),
                    StopSource::Command => "/stop 已停本地运行".into(),
                };
                StopResult::Stopped
            } else {
                StopResult::NoTarget
            }
        }
    }
}

pub(super) fn send_pending_stop(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>) {
    if !super::activity::pending_stop(ui) {
        return;
    }
    let Some(id) = super::activity::submission_job(ui).map(str::to_owned) else {
        return;
    };
    match send_stop(net_tx, StopTarget::Job(id)) {
        Ok(()) => {
            super::activity::submission_stop_sent(ui);
            ui.toast = "已发送停止排队或会话请求".into();
        }
        Err(reason) => ui.toast = reason.into(),
    }
}

pub(super) fn handle_cmd(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    let plain = text.trim();
    if !plain.is_empty() && !plain.starts_with('/') {
        if let Some(task_id) = ui.manual_continue_task_id.take() {
            let msg = crate::cli::task::continue_message(&task_id, "", plain);
            ui.toast = match net_tx {
                Some(tx) if tx.try_send(msg).is_ok() => {
                    format!("已向任务 {task_id} 追加续跑指令")
                }
                _ => {
                    ui.manual_continue_task_id = Some(task_id);
                    restore_draft(ui, plain);
                    "续跑消息没发出去，请检查连接".into()
                }
            };
            return false;
        }
    }
    if let Some(rest) = text
        .strip_prefix('/')
        .filter(|_| !attachments::starts_with_image(text))
    {
        ui.manual_continue_task_id = None;
        let mut parts = rest.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim();
        match cmd {
            "tasks" => {
                tasks::toggle(ui);
                if !request_task_pages(net_tx) {
                    ui.toast = "页面已切换，但任务/定时数据请求没发出去".into();
                }
            }
            "cron" => {
                let _ = request_task_pages(net_tx);
                cron::command(ui, net_tx, arg);
            }
            "task" | "chat" => {
                ui.manual_continue_task_id = None;
                if arg.is_empty() {
                    ui.toast = "聊天里直接说需求即可；脚本/排查请用 `rumi task`".into();
                } else {
                    ui.input = arg.to_string();
                    ui.cursor = ui.input.chars().count();
                    ui.toast = "已去掉斜杠命令；正文已回填为普通草稿".into();
                }
            }
            "quit" | "q" => return true,
            "update" => ui.want_update = true,
            "restart" => {
                ui.want_restart = true;
                return true;
            }
            "reload" => ui.want_reload = true,
            "stop" => {
                let mut ids = arg.split_whitespace();
                let first = ids.next();
                if ids.next().is_some() {
                    ui.toast = "用法 /stop [任务或会话id]".into();
                } else if matches!(
                    request_stop(ui, net_tx, inflight, first, StopSource::Command),
                    StopResult::NoTarget
                ) {
                    ui.toast = "当前没有可中断的运行".into();
                }
            }
            "clear" => match net_tx {
                Some(tx) if !ui.name.is_empty() => {
                    let to = match &ui.view {
                        View::Room => None,
                        View::Dm(peer) => Some(peer.clone()),
                    };
                    if tx.try_send(ClientMsg::Clear { to }).is_err() {
                        ui.toast = "清空没发出去".into();
                    }
                }
                _ => {
                    ui.toast = if ui.name.is_empty() {
                        "先起名，再清空".into()
                    } else {
                        "还没连上，清不了".into()
                    };
                }
            },
            "compact" => {
                if !arg.is_empty() {
                    ui.toast = "用法 /compact".into();
                } else if ui.name.is_empty() {
                    ui.toast = "先起名，再压缩".into();
                } else if let Some(tx) = net_tx {
                    let to = match &ui.view {
                        View::Room => None,
                        View::Dm(peer) => Some(peer.clone()),
                    };
                    ui.toast = if tx.try_send(ClientMsg::Compact { to }).is_ok() {
                        "正在请求压缩上下文".into()
                    } else {
                        "压缩请求没发出去".into()
                    };
                } else {
                    ui.toast = "还没连上，压缩不了".into();
                }
            }
            "reconnect" => ui.want_reconnect = true,
            "name" | "名称" => set_name(ui, net_tx, arg),
            "agent" => ui.toast = "/agent 已移除；请用 @bot 直接发起".into(),
            "help" => {
                ui.toast = if ui.name.is_empty() {
                    "/name 起名，Tab 补本机名".into()
                } else {
                    "/reload 空闲后重载旧版本 hub 和 TUI  /stop 停下  /clear 清空  /compact 压缩上下文".into()
                };
            }
            _ => {
                if ui.name.is_empty() && !ui.busy && arg.is_empty() && valid_name(cmd) {
                    ui.want_join = Some(cmd.to_string());
                } else {
                    ui.toast = format!("未知命令 /{cmd}");
                }
            }
        }
        return false;
    }
    if ui.name.is_empty() {
        ui.toast = if ui.busy {
            "还在连接，发不出去".into()
        } else if ui.login.is_empty() {
            "先 /name 起名".into()
        } else {
            "还没连上，发不出去".into()
        };
        restore_draft(ui, text);
        return false;
    }
    if let Some(route) = agent_route(ui, text) {
        match route {
            AgentRoute::Bad(msg) => {
                ui.toast = msg;
                restore_draft(ui, text);
            }
            AgentRoute::Mine => send_chat(ui, text, net_tx, None, true),
            AgentRoute::Peer(to) => send_chat(ui, text, net_tx, Some(&to), true),
            AgentRoute::Rumi => send_chat(ui, text, net_tx, Some(RUMI), true),
        }
        return false;
    }
    // 房间里没写 @ 的话，当作 @rumi。斜杠命令和已有 @ 走上面。私信仍发给对方。
    if matches!(ui.view, View::Room) {
        send_chat(ui, text, net_tx, Some(RUMI), true);
        return false;
    }
    send_chat(ui, text, net_tx, None, false);
    false
}

pub(super) fn restore_draft(ui: &mut UiState, text: &str) {
    if ui.input.is_empty() {
        ui.input = text.to_string();
        ui.cursor = ui.input.chars().count();
    }
}

/// hub 拒收或断线时：把尚未确认的原文放回输入框。
pub(super) fn restore_pending_send(ui: &mut UiState) {
    if let Some(pending) = ui.pending_send.pop_front() {
        ui.bubbles.retain(|bubble| {
            bubble.kind != Kind::Human || bubble.job_id.as_deref() != Some(&pending.id)
        });
        super::activity::forget_submission(ui, &pending.id);
        restore_draft(ui, &pending.text);
    }
}

pub(super) fn restore_pending_sends(ui: &mut UiState) {
    ui.progress.submission = None;
    let drafts = ui
        .pending_send
        .iter()
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    while let Some(pending) = ui.pending_send.pop_front() {
        ui.bubbles.retain(|bubble| {
            bubble.kind != Kind::Human || bubble.job_id.as_deref() != Some(&pending.id)
        });
        super::activity::forget_submission(ui, &pending.id);
    }
    if !drafts.is_empty() {
        restore_draft(ui, &drafts);
    }
}

fn send_chat(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    runner: Option<&str>,
    room: bool,
) {
    let id = super::activity::message_id();
    let ok = if room {
        send_ask(net_tx, text, runner, &id)
    } else {
        send_current(ui, net_tx, text, false, &id)
    };
    sent(ui, text, ok, room, id);
}

/// 发送失败不静默：提示并把原文放回输入框。
/// 本地入队成功则记下 pending，等 Msg 回音或 Err/断线再处理。
fn sent(ui: &mut UiState, text: &str, ok: bool, room: bool, id: String) {
    if ok {
        super::activity::sending(ui, text, room, &id);
        ui.pending_send.push_back(PendingSend {
            id,
            text: text.into(),
        });
    } else {
        ui.toast = "没发出去（还没连上或队列满），消息留在输入框".into();
        restore_draft(ui, text);
    }
}

pub(super) fn set_name(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    let raw = arg.trim();
    let name = if raw.is_empty() {
        if !ui.name.is_empty() {
            ui.toast = "用法 /name 名字".into();
            return;
        }
        ui.host_name.clone()
    } else {
        raw.to_string()
    };
    if name == RUMI || !valid_name(&name) {
        ui.toast = if raw.is_empty() {
            "本机名不能用".into()
        } else if name == RUMI {
            "rumi 是系统角色".into()
        } else {
            "名字 1-24，不能有空格或 /".into()
        };
        return;
    }
    if ui.busy {
        ui.toast = "还在连接，先别改名".into();
        return;
    }
    if !ui.name.is_empty() {
        if let Some(tx) = net_tx {
            let _ = tx.try_send(ClientMsg::Rename { name });
            return;
        }
    }
    ui.want_join = Some(name);
}

/// 普通聊天不看 inflight。任务在后台跑，完成再由 Prog 汇合。
pub(super) fn send_current(
    ui: &UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    text: &str,
    ask: bool,
    id: &str,
) -> bool {
    let Some(tx) = net_tx else {
        return false;
    };
    let msg = match &ui.view {
        View::Room => ClientMsg::Say {
            text: text.into(),
            ask,
            runner: None,
            id: id.into(),
        },
        View::Dm(peer) => ClientMsg::Dm {
            to: peer.clone(),
            text: text.into(),
            ask,
            id: id.into(),
        },
    };
    tx.try_send(msg).is_ok()
}

pub(super) fn hand_error(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    col: u16,
    row: u16,
) -> bool {
    let Some(text) = ui
        .ask_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.text.clone())
    else {
        return false;
    };
    if net_tx.is_none() {
        ui.toast = "还没连上，丢不出去".into();
        return true;
    }
    ui.toast = if send_ask(net_tx, &text, Some(RUMI), "") {
        "已丢给 rumi"
    } else {
        "没丢出去，稍后再试"
    }
    .into();
    ui.follow = true;
    ui.scroll = 0;
    true
}

pub(super) fn send_ask(
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    text: &str,
    runner: Option<&str>,
    id: &str,
) -> bool {
    let Some(tx) = net_tx else {
        return false;
    };
    tx.try_send(ClientMsg::Say {
        text: text.into(),
        ask: true,
        runner: runner.map(str::to_string),
        id: id.into(),
    })
    .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::Task;
    use tokio::sync::mpsc::error::TryRecvError;

    fn task(id: &str, job_id: &str, status: &str) -> Task {
        Task {
            id: id.into(),
            job_id: job_id.into(),
            jobs: vec![job_id.into()],
            scope: Scope::Room,
            peer: None,
            from: "fiction-owner".into(),
            runner: "fiction-runner".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: "fiction-task".into(),
            status: status.into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 2,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: String::new(),
            source: String::new(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        }
    }

    fn mark_running_submission(ui: &mut UiState, job_id: &str) {
        super::super::activity::sending(ui, "fictional", true, "local-submission");
        super::super::activity::acknowledged(ui, "local-submission", Scope::Room);
        super::super::activity::settle_submission(ui, job_id, Scope::Room, None, Phase::Thinking);
    }

    #[test]
    fn chat_command_no_longer_submits_managed_task() {
        let mut ui = super::super::tests::sample();
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/chat @rumi fictional",
            Some(&tx),
            &mut inflight
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.input, "@rumi fictional");
        assert_eq!(ui.toast, "已去掉斜杠命令；正文已回填为普通草稿");
        ui.input.clear();
        ui.cursor = 0;
        assert!(!handle_cmd(&mut ui, "/task", Some(&tx), &mut inflight));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "聊天里直接说需求即可；脚本/排查请用 `rumi task`");
    }

    #[test]
    fn agent_command_is_removed() {
        let mut ui = crate::client::tui::tests::sample();
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/agent test", None, &mut inflight));
        assert_eq!(ui.toast, "/agent 已移除；请用 @bot 直接发起");
    }

    #[test]
    fn update_command_keeps_tui_flag_behavior() {
        let mut ui = crate::client::tui::tests::sample();
        let mut inflight = None;
        let quit = super::handle_cmd(&mut ui, "/update", None, &mut inflight);
        assert!(!quit);
        assert!(ui.want_update);
    }

    #[test]
    fn tasks_command_requests_tasks_and_crons() {
        let mut ui = crate::client::tui::tests::sample();
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/tasks", Some(&tx), &mut inflight));
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::Tasks));
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::Crons));
    }

    #[test]
    fn stop_without_id_stops_current_chat_submission() {
        let mut ui = crate::client::tui::tests::sample();
        ui.tasks.sync(vec![task(
            "fiction-task-bg",
            "fiction-task-bg-job",
            "running",
        )]);
        mark_running_submission(&mut ui, "j");
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/stop", Some(&tx), &mut inflight));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::JobCancel { id, from: None } if id == "j"
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn stop_without_id_stops_selected_running_task_session() {
        let mut ui = crate::client::tui::tests::sample();
        ui.tasks
            .sync(vec![task("fiction-task-1", "fiction-job-1", "running")]);
        ui.tasks.page = tasks::Page::Tasks;
        tasks::open_task(&mut ui, "fiction-task-1");
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/stop", Some(&tx), &mut inflight));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::TaskControl { id, action: rumi_core::protocol::TaskAction::Stop, from: None }
            if id == "fiction-task-1"
        ));
    }

    #[test]
    fn stop_with_id_supports_task_and_chat_job() {
        let mut ui = crate::client::tui::tests::sample();
        ui.tasks
            .sync(vec![task("fiction-task-2", "fiction-job-2", "running")]);
        let (tx, mut rx) = mpsc::channel(8);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/stop fiction-task-2",
            Some(&tx),
            &mut inflight
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::TaskControl { id, action: rumi_core::protocol::TaskAction::Stop, from: None }
            if id == "fiction-task-2"
        ));
        assert!(!handle_cmd(
            &mut ui,
            "/stop fiction-chat-job",
            Some(&tx),
            &mut inflight
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::JobCancel { id, from: None } if id == "fiction-chat-job"
        ));
    }

    #[test]
    fn stop_without_id_on_current_page_does_not_stop_background_task() {
        let mut ui = crate::client::tui::tests::sample();
        ui.tasks.sync(vec![task(
            "fiction-task-bg",
            "fiction-task-bg-job",
            "running",
        )]);
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/stop", Some(&tx), &mut inflight));
        assert_eq!(ui.toast, "当前没有可中断的运行");
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn stop_preserves_send_failure_reason() {
        let mut ui = crate::client::tui::tests::sample();
        mark_running_submission(&mut ui, "j");
        let mut inflight = None;
        assert!(!handle_cmd(&mut ui, "/stop", None, &mut inflight));
        assert_eq!(ui.toast, "还没连上，无法中断当前运行");
    }
}
