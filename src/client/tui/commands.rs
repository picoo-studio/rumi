//! commands responsibility extracted from the event loop.

use super::*;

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
            "tasks" => tasks::toggle(ui),
            "cron" => cron::command(ui, net_tx, arg),
            "task" | "chat" => tasks::send(ui, net_tx, arg),
            "quit" | "q" => return true,
            "update" => ui.want_update = true,
            "restart" => {
                ui.want_restart = true;
                return true;
            }
            "reload" => ui.want_reload = true,
            "stop" => {
                stop_job(inflight);
                ui.stop_queued = true;
                ui.toast = "/stop 已停".into();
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
            "agent" => mount_agent(ui, net_tx, arg),
            "help" => {
                ui.toast = if ui.name.is_empty() {
                    "/name 起名，Tab 补本机名".into()
                } else {
                    "/agent 列出  /agent 名字 [--cwd 目录] [--context 文件] 挂上  /agent -名字 卸下  /task 提交任务（/chat 兼容同义）  /reload 空闲后重载旧版本 hub 和 TUI  /stop 停下  /clear 清空  /compact 压缩上下文".into()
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

    #[test]
    fn chat_command_submits_managed_task() {
        let mut ui = super::super::tests::sample();
        let (tx, mut rx) = mpsc::channel(4);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/chat @rumi-bot fictional",
            Some(&tx),
            &mut inflight
        ));
        let msg = rx.try_recv().expect("chat command should submit task");
        assert!(matches!(msg, ClientMsg::Task { .. }));
        assert_eq!(ui.toast, "已提交任务请求");
    }

    #[test]
    fn update_command_keeps_tui_flag_behavior() {
        let mut ui = crate::client::tui::tests::sample();
        let mut inflight = None;
        let quit = super::handle_cmd(&mut ui, "/update", None, &mut inflight);
        assert!(!quit);
        assert!(ui.want_update);
    }
}
