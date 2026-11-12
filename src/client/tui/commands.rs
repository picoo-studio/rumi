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
            "task" | "chat" => tasks::send(ui, net_tx, arg, cmd == "chat"),
            "fix" => tasks::fix(ui, net_tx, arg),
            "audit" => tasks::audit(ui, net_tx, arg),
            "workflow" => workflow_ui::route(ui, arg),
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
                    "/agent 列出  /agent 名字 [--cwd 目录] [--context 文件] 挂上  /agent -名字 卸下  /task 提交任务  /fix 一句话生成修复卡草稿并确认提交  /audit 审核并校准任务  /reload 重启 hub 和 TUI  /stop 停下  /clear 清空  /compact 压缩上下文".into()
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
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    #[test]
    fn reload_completes_and_requests_hub_restart_without_sending_chat() {
        let mut ui = sample();
        ui.input = "/rel".into();
        ui.cursor = 4;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/reload");
        let (tx, mut rx) = mpsc::channel(2);
        assert!(!handle_cmd(&mut ui, "/reload", Some(&tx), &mut None));
        assert!(ui.want_reload);
        assert!(!ui.want_restart);
        assert!(rx.try_recv().is_err());

        assert!(handle_cmd(&mut ui, "/restart", Some(&tx), &mut None));
        assert!(ui.want_restart);
        assert!(CMDS.iter().any(|(name, _, _)| *name == "reload"));
    }

    #[test]
    fn workflow_route_opens_local_review_and_does_not_send_to_hub() {
        let mut ui = sample();
        let (tx, mut rx) = mpsc::channel(1);

        assert!(!handle_cmd(
            &mut ui,
            "/workflow approve 1",
            Some(&tx),
            &mut None
        ));
        assert!(ui.toast.contains("先选择本地 workflow"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn rename_and_naming_are_one_command() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| (h.show, h.hint)).collect();
        assert!(
            shows.iter().any(|(s, h)| s == "/name" && h == "命名"),
            "{shows:?}"
        );
        assert!(!shows.iter().any(|(s, _)| s == "/名称"), "{shows:?}");

        ui.name.clear();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(shows.iter().any(|s| s == "/name"), "{shows:?}");
        assert!(!shows.iter().any(|s| s == "/名称"), "{shows:?}");

        let (tx, mut rx) = mpsc::channel(1);
        ui.name = "alice".into();
        let mut inflight = None;
        handle_cmd(&mut ui, "/名称 ada", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Rename { name } => assert_eq!(name, "ada"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn room_command_is_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(!shows.iter().any(|s| s == "/room"), "{shows:?}");

        ui.view = View::Dm("bob".into());
        let mut inflight = None;
        handle_cmd(&mut ui, "/room", None, &mut inflight);
        assert!(matches!(ui.view, View::Dm(_)));
        assert_eq!(ui.toast, "未知命令 /room");
    }

    #[test]
    fn grant_and_revoke_commands_are_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(
            !shows.iter().any(|s| s == "/grant" || s == "/revoke"),
            "{shows:?}"
        );

        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/grant bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /grant");
        handle_cmd(&mut ui, "/revoke bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /revoke");
    }

    #[test]
    fn msg_and_open_commands_are_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(
            !shows.iter().any(|s| s == "/msg" || s == "/open"),
            "{shows:?}"
        );

        ui.input = "/msg ".into();
        ui.cursor = 5;
        let name_shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(name_shows.is_empty(), "{name_shows:?}");

        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/msg bob 看一下", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /msg");
        assert!(matches!(ui.view, View::Room));
        handle_cmd(&mut ui, "/open bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /open");
        assert!(matches!(ui.view, View::Room));
    }

    #[test]
    fn compact_routes_current_column_without_clearing_bubbles() {
        let mut ui = sample();
        let before = ui.bubbles.len();
        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/compact", Some(&tx), &mut inflight);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Compact { to: None }
        ));
        ui.view = View::Dm("bob".into());
        handle_cmd(&mut ui, "/compact", Some(&tx), &mut inflight);
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Compact { to: Some(peer) } if peer == "bob")
        );
        handle_cmd(&mut ui, "/compact all", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "用法 /compact");
        apply_server(&mut ui, ServerMsg::Compacted { chars: 120 });
        assert!(ui.toast.contains("120"));
        assert_eq!(ui.bubbles.len(), before);
        handle_cmd(&mut ui, "/compact", None, &mut inflight);
        assert!(ui.toast.contains("还没连上"));
    }

    #[test]
    fn fix_command_previews_and_confirms_task_to_rumi_dev() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut ui = sample();
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/fix TUI 没有 /fix 一句话派修复卡",
            Some(&tx),
            &mut inflight
        ));
        assert!(rx.try_recv().is_err());
        assert!(ui
            .bubbles
            .last()
            .is_some_and(|bubble| bubble.text.contains("【/fix 草稿预览｜未提交】")));
        assert!(!handle_cmd(
            &mut ui,
            "/fix confirm",
            Some(&tx),
            &mut inflight
        ));
        let ClientMsg::Task {
            text,
            runner,
            priority,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("must send task");
        };
        assert!(text.contains("【修复卡】"));
        assert!(text.contains("现象："));
        assert!(text.contains("规则："));
        assert!(text.contains("定向测试："));
        assert!(text.contains("预计改动文件："));
        assert_eq!(
            runner,
            crate::protocol::device_agent_target("*", "rumi-dev", RUMI)
        );
        assert_eq!(
            priority,
            crate::jobs::task::PriorityTier::P1.scheduler_value()
        );
        assert_eq!(ui.toast, "已提交 /fix 修复卡任务请求");
    }

    #[test]
    fn audit_command_previews_and_confirms_audit_run() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut ui = sample();
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/audit fiction-task",
            Some(&tx),
            &mut inflight
        ));
        assert!(rx.try_recv().is_err());
        assert!(ui
            .bubbles
            .last()
            .is_some_and(|bubble| bubble.text.contains("【/audit 草稿预览｜未提交】")
                && bubble.text.contains("fiction-task")));
        assert!(!handle_cmd(
            &mut ui,
            "/audit confirm",
            Some(&tx),
            &mut inflight
        ));
        let ClientMsg::AuditRun { dry, task_id, from } = rx.try_recv().unwrap() else {
            panic!("must send audit run");
        };
        assert!(!dry);
        assert_eq!(task_id, "fiction-task");
        assert!(from.is_none());
        assert_eq!(ui.toast, "已提交 /audit 审核请求");
        assert!(!handle_cmd(&mut ui, "/audit dry", Some(&tx), &mut inflight));
        assert!(!handle_cmd(
            &mut ui,
            "/audit confirm",
            Some(&tx),
            &mut inflight
        ));
        let ClientMsg::AuditRun { dry, task_id, .. } = rx.try_recv().unwrap() else {
            panic!("must send dry audit");
        };
        assert!(dry);
        assert!(task_id.is_empty());
        assert!(!handle_cmd(&mut ui, "/audit", Some(&tx), &mut inflight));
        assert!(!handle_cmd(
            &mut ui,
            "/audit cancel",
            Some(&tx),
            &mut inflight
        ));
        assert_eq!(ui.toast, "已取消 /audit 草稿");
    }

    #[test]
    fn slash_audit_confirm_without_draft_shows_hint() {
        let mut ui = sample();
        let mut inflight = None;
        handle_cmd(&mut ui, "/audit confirm", None, &mut inflight);
        assert_eq!(ui.toast, "没有待确认的 /audit 草稿");
    }

    #[test]
    fn clear_opens_a_fresh_column() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut ui = sample();
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Dm,
            peer: Some("bob".into()),
            kind: Kind::Human,
            from: "alice".into(),
            text: "悄悄".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 2,
        });
        let mut inflight = None;
        handle_cmd(&mut ui, "/clear", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Clear { to } => assert!(to.is_none()),
            other => panic!("{other:?}"),
        }
        let (cancel, seen) = watch::channel(false);
        let mut running = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut dm = job("dm");
        dm.scope = Scope::Dm;
        dm.asker = "bob".into();
        dm.to = Some("alice".into());
        let mut queue = VecDeque::from([dm]);
        let mut backgrounds = HashMap::new();
        let mut voices = HashMap::new();
        drop_cleared_work(
            &mut running,
            &mut None,
            &mut backgrounds,
            &mut queue,
            &mut voices,
            Scope::Room,
            "",
            "",
            &ui.name,
        );
        apply_server(
            &mut ui,
            ServerMsg::Cleared {
                scope: Scope::Room,
                a: String::new(),
                b: String::new(),
            },
        );
        assert!(running.is_none());
        assert!(*seen.borrow());
        assert_eq!(queue.len(), 1);
        assert!(ui.bubbles.iter().all(|b| b.scope != Scope::Room));
        assert!(ui.bubbles.iter().any(|b| b.text == "悄悄"));
        assert_eq!(ui.toast, "已清空");
        let (lines, _, _, _) = transcript::lines(&ui, 40);
        let shown: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.clone()))
            .collect();
        assert!(shown.contains("还没有话"), "{shown}");

        ui.view = View::Dm("bob".into());
        handle_cmd(&mut ui, "/clear", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Clear { to } => assert_eq!(to.as_deref(), Some("bob")),
            other => panic!("{other:?}"),
        }
    }

    /// The data dir is process-wide; give the name a duty so tests do not depend on order.

    #[test]
    fn enter_sends_bare_room_text_to_rumi() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut ui = sample();
        ui.input = "你好".into();
        ui.cursor = 2;
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "你好");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.input.is_empty());
    }

    #[test]
    fn enter_rejected_message_restores_draft_with_toast() {
        for (text, unnamed, busy) in [
            ("连接中未发出的消息", true, true),
            ("@unavailable-agent 未发出的消息", false, false),
        ] {
            let mut ui = sample();
            ui.input = text.into();
            ui.cursor = ui.input.chars().count();
            if unnamed {
                ui.name.clear();
            }
            ui.busy = busy;
            let original = ui.input.clone();
            let mut history = Vec::new();
            let mut hist_pos = None;
            let mut inflight = None;
            let (tx, mut rx) = mpsc::channel(2);

            super::input::room_key(
                &mut ui,
                enter(),
                &mut history,
                &mut hist_pos,
                Some(&tx),
                &mut inflight,
            );

            assert_eq!(ui.input, original, "{text}");
            assert_eq!(ui.cursor, original.chars().count(), "{text}");
            assert!(!ui.toast.is_empty(), "{text}");
            assert_eq!(history, vec![text], "{text}");
            assert!(rx.try_recv().is_err(), "{text}");
        }
    }

    #[test]
    fn enter_offline_keeps_input_and_history() {
        let mut ui = sample();
        ui.input = "你好".into();
        ui.cursor = 2;
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(&mut ui, enter(), &mut hist, &mut pos, None, &mut inflight);
        assert_eq!(ui.input, "你好");
        assert!(hist.is_empty());
        assert!(ui.toast.contains("没连上"));
    }

    #[test]
    fn enter_closed_channel_keeps_input() {
        let (tx, rx) = mpsc::channel::<ClientMsg>(2);
        drop(rx);
        let mut ui = sample();
        ui.input = "你好".into();
        ui.cursor = 2;
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        assert_eq!(ui.input, "你好");
        assert!(hist.is_empty());
        assert!(ui.toast.contains("没连上"));
    }

    #[test]
    fn full_channel_restores_input_with_toast() {
        let (tx, _rx) = mpsc::channel::<ClientMsg>(1);
        tx.try_send(ClientMsg::Clear { to: None }).unwrap();
        let mut ui = sample();
        ui.input = "你好".into();
        ui.cursor = 2;
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        assert_eq!(ui.input, "你好");
        assert!(ui.toast.contains("没发出去"));
    }

    #[test]
    fn hub_err_restores_pending_send_into_empty_input() {
        let mut ui = sample();
        ui.pending_send.push_back(PendingSend {
            id: "1".into(),
            text: "被 hub 拒收的话".into(),
        });
        ui.input.clear();
        ui.cursor = 0;
        apply_server(
            &mut ui,
            ServerMsg::Err {
                message: "对方不在线".into(),
            },
        );
        assert_eq!(ui.input, "被 hub 拒收的话");
        assert_eq!(ui.cursor, ui.input.chars().count());
        assert!(ui.pending_send.is_empty());
        assert!(ui.toast.contains("不在线"));
    }

    #[test]
    fn hub_err_does_not_clobber_typed_input() {
        let mut ui = sample();
        ui.pending_send.push_back(PendingSend {
            id: "1".into(),
            text: "旧消息".into(),
        });
        ui.input = "正在改".into();
        ui.cursor = ui.input.chars().count();
        apply_server(
            &mut ui,
            ServerMsg::Err {
                message: "对方不在线".into(),
            },
        );
        assert_eq!(ui.input, "正在改");
        assert!(ui.pending_send.is_empty());
    }

    #[test]
    fn own_msg_ack_clears_pending_send() {
        let mut ui = sample();
        ui.name = "用户".into();
        ui.pending_send.push_back(PendingSend {
            id: "1".into(),
            text: "已发出".into(),
        });
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "1".into(),
                scope: Scope::Room,
                from: "用户".into(),
                to: None,
                text: "已发出".into(),
                ts: 1,
            },
        );
        assert!(ui.pending_send.is_empty());
        assert!(ui.input.is_empty());
    }

    #[test]
    fn local_send_ok_records_pending_send() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut ui = sample();
        ui.input.clear();
        handle_cmd(&mut ui, "房间默认问 rumi", Some(&tx), &mut None);
        assert_eq!(
            ui.pending_send.front().map(|p| p.text.as_str()),
            Some("房间默认问 rumi")
        );
        assert!(ui.input.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::Say { ask: true, .. })
        ));
    }
}
