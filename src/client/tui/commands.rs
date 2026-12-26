//! commands responsibility extracted from the event loop.

use super::outbound;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Name,
    Hub,
    Reconnect,
    Stop,
    Tools,
    Paste,
    Clear,
    Decision,
    Restart,
    Reload,
    Update,
    Quit,
}

type CommandEntry = (Command, &'static [&'static str], &'static str, bool);

pub(super) const COMMANDS: &[CommandEntry] = &[
    (Command::Name, &["name", "名称"], "起名或改名", true),
    (Command::Hub, &["hub"], "列候选或切 hub", true),
    (
        Command::Stop,
        &["stop"],
        "停止当前运行，或指定任务／会话 ID",
        true,
    ),
    (
        Command::Tools,
        &["tools", "debug"],
        "切换对话里的工具详情与派单过程显示",
        false,
    ),
    (
        Command::Paste,
        &["paste"],
        "把剪贴板里的截图贴进输入框",
        false,
    ),
    (Command::Clear, &["clear"], "清空当前会话", false),
    (
        Command::Decision,
        &["口径", "decision"],
        "项目口径账：/口径、确认、撤销、查看",
        true,
    ),
    (
        Command::Reconnect,
        &["reconnect"],
        "重新连接当前 Hub",
        false,
    ),
    (Command::Restart, &["restart"], "只重启当前 TUI", false),
    (
        Command::Reload,
        &["reload"],
        "空闲后重载旧版本本机 Hub 和当前 TUI，不编译",
        false,
    ),
    (
        Command::Update,
        &["update"],
        "拉取主线并原子安装新版本（默认不重启）",
        false,
    ),
    (Command::Quit, &["quit", "q"], "退出客户端", false),
];

impl Command {
    pub(super) fn parse(name: &str) -> Option<Self> {
        COMMANDS
            .iter()
            .find_map(|(command, names, _, _)| names.contains(&name).then_some(*command))
    }
}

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

fn explicit_stop_target(ui: &UiState, id: &str) -> StopTarget {
    let task_hit =
        ui.task_records.iter().any(|task| {
            task.id == id || task.job_id == id || task.jobs.iter().any(|job| job == id)
        });
    if task_hit {
        StopTarget::Task(id.into())
    } else {
        StopTarget::Job(id.into())
    }
}

fn current_stop_target(ui: &UiState) -> Option<StopTarget> {
    super::activity::submission_job(ui).map(|id| StopTarget::Job(id.into()))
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
    // 开头的文件路径标签（/Users/.../a.pdf）是正文，不当斜杠命令。
    if let Some(rest) = text
        .strip_prefix('/')
        .filter(|_| !attachments::starts_with_tag(text))
    {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim();
        let Some(command) = Command::parse(cmd) else {
            if ui.name.is_empty() && !ui.busy && arg.is_empty() && valid_name(cmd) {
                ui.want_join = Some(cmd.to_string());
            } else {
                ui.toast = format!("未知命令 /{cmd}");
            }
            return false;
        };
        match command {
            Command::Quit => return true,
            Command::Update => ui.want_update = true,
            Command::Restart => {
                ui.want_restart = true;
                return true;
            }
            Command::Reload => ui.want_reload = true,
            Command::Stop => {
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
            Command::Tools => {
                ui.show_tool_details = !ui.show_tool_details;
                ui.toast = if ui.show_tool_details {
                    "已开启工具详情与派单过程显示（/tools 关闭）".into()
                } else {
                    "已隐藏工具详情与派单过程".into()
                };
            }
            Command::Paste => {
                // Apple Terminal 对纯图片剪贴板可能吞掉 Cmd+V；显式命令不依赖键盘钩子。
                super::input::apply_paste(ui, super::clipboard::read());
            }
            Command::Clear => match net_tx {
                Some(tx) if !ui.name.is_empty() => {
                    if tx.try_send(ClientMsg::Clear {}).is_err() {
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
            Command::Reconnect => ui.want_reconnect = true,
            Command::Hub => super::hub::command(ui, arg),
            Command::Decision => super::decisions::command(ui, arg, net_tx),
            Command::Name => set_name(ui, net_tx, arg),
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
            AgentRoute::Executor(to) => send_chat(ui, text, net_tx, Some(&to)),
            AgentRoute::Rumi => send_chat(ui, text, net_tx, Some(RUMI)),
        }
        return false;
    }
    send_chat(ui, text, net_tx, Some(RUMI));
    false
}

pub(super) fn restore_draft(ui: &mut UiState, text: &str) {
    if ui.input.is_empty() {
        ui.input = text.to_string();
        ui.cursor = ui.input.chars().count();
    }
}

pub(super) fn restore_pending_send(ui: &mut UiState, id: &str) {
    if let Some(index) = ui.pending_send.iter().position(|pending| pending.id == id) {
        let pending = ui.pending_send.remove(index).expect("pending index found");
        restore_unsent(ui, pending);
    }
}

fn restore_unsent(ui: &mut UiState, pending: PendingSend) {
    super::activity::forget_submission(ui, &pending.id);
    if ui.input.is_empty() && ui.images.is_empty() {
        ui.bubbles.retain(|bubble| {
            bubble.kind != Kind::Human || bubble.job_id.as_deref() != Some(&pending.id)
        });
        restore_draft(ui, &pending.text);
        if let ClientMsg::Ask { images, .. } = pending.message {
            ui.images = images;
        }
    } else if let Some(bubble) = ui
        .bubbles
        .iter_mut()
        .find(|bubble| bubble.kind == Kind::Human && bubble.job_id.as_deref() == Some(&pending.id))
    {
        bubble.text = format!("（未确认收件）{}", pending.text);
    }
}

pub(super) fn restore_pending_sends(ui: &mut UiState) {
    while let Some(pending) = ui.pending_send.pop_front() {
        restore_unsent(ui, pending);
    }
}

pub(super) fn replay_pending_sends(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let prefix = format!("chat-v1-{}-", ui.chat_epoch);
    let mut skipped = 0;
    let mut provenance_receipt = None;
    for pending in std::mem::take(&mut ui.pending_send) {
        let safe_to_replay = !ui.chat_epoch.is_empty()
            && pending.id.starts_with(&prefix)
            && pending.owner == ui.name
            && pending.queued_at.elapsed() < std::time::Duration::from_secs(30);
        if safe_to_replay {
            if let Err(receipt) = outbound::replay_check(&pending) {
                outbound::notice(ui, &receipt);
                provenance_receipt = Some(receipt);
                restore_unsent(ui, pending);
                continue;
            }
            if net.is_some_and(|net| net.try_send(pending.message.clone()).is_ok()) {
                ui.pending_send.push_back(pending);
                continue;
            }
        }
        skipped += 1;
        restore_unsent(ui, pending);
    }
    if let Some(receipt) = provenance_receipt {
        ui.toast = receipt;
    } else if skipped > 0 {
        ui.toast = format!("{skipped} 条消息未确认收件，未自动重发；请核对历史");
    }
}

fn send_chat(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    runner: Option<&str>,
) {
    let text = super::detail::carry_note(ui, text);
    let intent = outbound::Intent {
        text: &text,
        runner,
        note: None,
        mention: super::mentions::find_mention(ui, &text),
    };
    let payload = outbound::compose_say(&intent);
    queue_chat(ui, &intent, &payload, net_tx);
}

fn queue_chat(
    ui: &mut UiState,
    intent: &outbound::Intent<'_>,
    payload: &outbound::Payload,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    if let Err(receipt) = payload.check(&outbound::say_segments(intent)) {
        outbound::reject(ui, intent.text, &receipt);
        return false;
    }
    let id = super::activity::message_id(ui);
    let message = chat_message(&payload.wire, intent.runner, &id);
    if !ui.name.is_empty() && net.is_some_and(|net| net.try_send(message.clone()).is_ok()) {
        track_chat(
            ui,
            intent.text,
            id,
            message,
            payload.segments.clone(),
            intent.mention.as_ref().map(|hit| (hit.start, hit.end)),
        );
        true
    } else {
        ui.toast = "没发出去（还没连上或队列满），消息留在输入框".into();
        restore_draft(ui, intent.text);
        false
    }
}

pub(super) fn track_chat(
    ui: &mut UiState,
    text: &str,
    id: String,
    message: ClientMsg,
    segments: Vec<outbound::Segment>,
    mention: Option<(usize, usize)>,
) {
    super::activity::sending(ui, text, &id);
    ui.pending_send.push_back(PendingSend {
        id,
        text: text.into(),
        message,
        owner: ui.name.clone(),
        queued_at: Instant::now(),
        segments,
        mention,
    });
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
    tx.try_send(chat_message(text, runner, id)).is_ok()
}

fn chat_message(text: &str, runner: Option<&str>, id: &str) -> ClientMsg {
    ClientMsg::Say {
        text: text.into(),
        ask: true,
        runner: runner.map(str::to_string),
        id: id.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(ui: &mut UiState, text: &str, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
        let intent = outbound::Intent {
            text,
            runner: Some(RUMI),
            note: None,
            mention: super::super::mentions::find_mention(ui, text),
        };
        let payload = outbound::compose_say(&intent);
        queue_chat(ui, &intent, &payload, net)
    }

    #[test]
    fn paste_command_is_registered_as_a_reliable_image_entry() {
        assert!(matches!(Command::parse("paste"), Some(Command::Paste)));
        let entry = COMMANDS
            .iter()
            .find(|(command, _, _, _)| matches!(command, Command::Paste))
            .expect("paste command entry");
        assert_eq!(entry.1, &["paste"]);
        assert!(entry.2.contains("截图"));
        assert!(!entry.3, "不需要参数");
    }

    #[test]
    fn open_note_is_carried_with_chat_and_stopped_after_switch_or_close() {
        let mut ui = super::super::state::bare("smc");
        let (tx, mut rx) = mpsc::channel(8);
        ui.detail.open = Some(super::super::detail::Target::Note("P-决策板".into()));
        send_chat(&mut ui, "请总结", Some(&tx), Some(RUMI));
        let text = match rx.try_recv().expect("问话") {
            ClientMsg::Say { text, .. } => text,
            other => panic!("unexpected {other:?}"),
        };
        assert!(text.contains("#P-决策板"), "{text}");
        assert!(text.contains("请总结"), "{text}");
        assert_eq!(
            ui.pending_send.back().map(|p| p.text.as_str()),
            Some("#P-决策板 请总结")
        );

        ui.detail.open = Some(super::super::detail::Target::Cron("每日巡检".into()));
        send_chat(&mut ui, "再看", Some(&tx), Some(RUMI));
        let text = match rx.try_recv().expect("问话") {
            ClientMsg::Say { text, .. } => text,
            other => panic!("unexpected {other:?}"),
        };
        assert!(!text.contains("#P-决策板"), "{text}");

        ui.detail.close();
        send_chat(&mut ui, "关闭后", Some(&tx), Some(RUMI));
        let text = match rx.try_recv().expect("问话") {
            ClientMsg::Say { text, .. } => text,
            other => panic!("unexpected {other:?}"),
        };
        assert!(!text.contains("#P-决策板"), "{text}");
        assert!(!text.contains("#"), "{text}");
    }

    #[test]
    fn reconnect_replays_only_unacknowledged_frames_at_the_same_hub() {
        let mut ui = super::super::state::bare("smc");
        ui.chat_epoch = "epoch".into();
        let (tx, mut rx) = mpsc::channel(8);
        assert!(queue(&mut ui, "one", Some(&tx)));
        assert!(queue(&mut ui, "two", Some(&tx)));
        let first = ui.pending_send[0].id.clone();
        let second = ui.pending_send[1].id.clone();
        let _ = rx.try_recv().unwrap();
        let original = rx.try_recv().unwrap();
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Ok {
                name: "smc".into(),
                chat_epoch: "epoch".into(),
                active_jobs: None,
                peers: vec![],
                agents: vec![],
                room: vec![Hist::Msg {
                    id: first,
                    scope: Scope::Room,
                    from: "smc".into(),
                    text: "one".into(),
                    ts: 1,
                    tag: String::new(),
                    task_id: String::new(),
                }],
                dm: vec![],
                devices: vec![],
                backends: vec![],
                packed_tasks: false,
            },
        );
        replay_pending_sends(&mut ui, Some(&tx));
        assert_eq!(
            serde_json::to_value(rx.try_recv().unwrap()).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.pending_send[0].id, second);

        ui.chat_epoch = "different".into();
        replay_pending_sends(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        assert!(ui.pending_send.is_empty());
        assert_eq!(ui.input, "two");
    }

    #[test]
    fn rejection_restores_only_the_matching_message() {
        let mut ui = super::super::state::bare("smc");
        ui.chat_epoch = "epoch".into();
        let (tx, _rx) = mpsc::channel(8);
        assert!(queue(&mut ui, "one", Some(&tx)));
        assert!(queue(&mut ui, "two", Some(&tx)));
        let id = ui.pending_send[1].id.clone();
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::Err {
                message: "unrelated".into(),
            },
        );
        assert_eq!(ui.pending_send.len(), 2);
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::ChatRejected {
                id,
                message: "rejected".into(),
            },
        );
        assert_eq!(ui.pending_send.len(), 1);
        assert_eq!(ui.pending_send[0].text, "one");
        assert_eq!(ui.input, "two");
    }

    #[test]
    fn accepted_followup_clears_the_receipt_indicator_for_its_message_only() {
        let mut ui = super::super::state::bare("smc");
        let (tx, _rx) = mpsc::channel(8);
        assert!(queue(&mut ui, "补充", Some(&tx)));
        let id = ui.pending_send[0].id.clone();
        let apply = super::super::net_apply::apply_server;
        apply(
            &mut ui,
            ServerMsg::Msg {
                id: id.clone(),
                scope: Scope::Room,
                from: "smc".into(),
                text: "补充".into(),
                ts: 1,
                tag: String::new(),
                task_id: String::new(),
            },
        );
        let accepted = |job_id| ServerMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "smc".into(),
            runner: RUMI.into(),
            phase: Phase::Accepted,
            text: "已排入当前会话".into(),
            ts: 2,
            details: None,
            tag: String::new(),
            task_id: String::new(),
        };
        apply(&mut ui, accepted("original-job".into()));
        assert!(ui.progress.submission.is_some());
        apply(&mut ui, accepted(id));
        assert!(ui.progress.submission.is_none());
        assert_eq!(ui.bubbles.len(), 1);
    }

    #[test]
    fn tampered_payload_is_rejected_with_a_channel_receipt_and_keeps_the_draft() {
        let mut ui = super::super::state::bare("smc");
        let (tx, mut rx) = mpsc::channel(8);
        let intent = outbound::Intent {
            text: "请总结",
            runner: Some(RUMI),
            note: None,
            mention: None,
        };
        let mut payload = outbound::compose_say(&intent);
        payload.wire.push_str("\n[别的会话]");
        assert!(!queue_chat(&mut ui, &intent, &payload, Some(&tx)));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.input, "请总结");
        assert!(ui
            .bubbles
            .iter()
            .any(|b| b.kind == Kind::Sys && b.text.contains("清单外追加")));
    }

    #[test]
    fn replay_rejects_a_frame_whose_body_left_the_original() {
        let mut ui = super::super::state::bare("smc");
        ui.chat_epoch = "epoch".into();
        let (tx, mut rx) = mpsc::channel(8);
        assert!(queue(&mut ui, "原文", Some(&tx)));
        let _ = rx.try_recv().unwrap();
        // 留存帧被别的会话内容替换：清单自洽，但正文不再出自留存原文。
        ui.pending_send[0].segments[0].content = "别的会话".into();
        if let ClientMsg::Say { text, .. } = &mut ui.pending_send[0].message {
            *text = "别的会话".into();
        }
        replay_pending_sends(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        assert!(ui.pending_send.is_empty());
        assert_eq!(ui.input, "原文");
        assert!(ui
            .bubbles
            .iter()
            .any(|b| b.kind == Kind::Sys && b.text.contains(outbound::CH_INPUT)));
    }
}
