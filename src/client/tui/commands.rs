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
            text: None,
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
    if let Some(rest) = text
        .strip_prefix('/')
        .filter(|_| !attachments::starts_with_image(text))
    {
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
            "reconnect" => ui.want_reconnect = true,
            "hub" => super::hub::command(ui, arg),
            "name" | "名称" => set_name(ui, net_tx, arg),
            "help" => {
                ui.toast = if ui.name.is_empty() {
                    "/name 起名，Tab 补本机名".into()
                } else {
                    "/hub 列候选或切 hub  /reload 空闲后重载旧版本 hub 和 TUI  /stop 停下  /clear 清空"
                        .into()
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
    let wire = note_chat_payload(ui, text);
    let id = super::activity::message_id();
    let ok = if room {
        send_ask(net_tx, &wire, runner, &id)
    } else {
        send_current(ui, net_tx, &wire, false, &id)
    };
    if ok {
        tasks::note_chat_sent(ui, net_tx);
    }
    sent(ui, text, ok, room, id);
}

const NOTE_CONTEXT_MAX_CHARS: usize = 6000;

fn note_chat_payload(ui: &UiState, text: &str) -> String {
    let Some((note, content)) = super::notes::selected_note_content(ui) else {
        return text.to_string();
    };
    compose_note_chat_payload(text, &note, &content)
}

fn compose_note_chat_payload(text: &str, note: &str, content: &str) -> String {
    let content = content.trim();
    if note.trim().is_empty() || content.is_empty() {
        return text.to_string();
    }
    let clipped = crate::clip_head(content, NOTE_CONTEXT_MAX_CHARS);
    let truncated = clipped.chars().count() < content.chars().count();
    let mut out = String::new();
    out.push_str("【当前笔记】");
    out.push_str(note.trim());
    out.push('\n');
    out.push_str(&clipped);
    if truncated {
        out.push_str("\n（笔记内容已截断）");
    }
    out.push_str("\n\n【用户消息】\n");
    out.push_str(text);
    out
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

    #[test]
    fn compose_note_chat_payload_wraps_note_context() {
        let payload = compose_note_chat_payload("请总结", "P-demo", "正文第一行\n第二行");
        assert!(payload.starts_with("【当前笔记】P-demo\n正文第一行\n第二行\n\n【用户消息】\n请总结"));
    }

    #[test]
    fn compose_note_chat_payload_skips_empty_context() {
        assert_eq!(compose_note_chat_payload("hello", "P-demo", "   "), "hello");
        assert_eq!(compose_note_chat_payload("hello", "   ", "note"), "hello");
    }

    #[test]
    fn compose_note_chat_payload_marks_truncation() {
        let long = "a".repeat(NOTE_CONTEXT_MAX_CHARS + 10);
        let payload = compose_note_chat_payload("hello", "P-demo", &long);
        assert!(payload.contains("（笔记内容已截断）"));
    }
}
