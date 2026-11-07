//! net apply responsibility extracted from the event loop.

use super::*;

pub(super) fn apply_cleared(ui: &mut UiState, scope: Scope, a: &str, b: &str) {
    let other = dm_other(&ui.name, a, b);
    ui.bubbles
        .retain(|bubble| !bubble_in_clear(bubble, scope, other.as_deref()));
    if let Some(peer) = other.as_deref() {
        ui.unread.remove(peer);
    }
    let viewing = match scope {
        Scope::Room => matches!(ui.view, View::Room),
        Scope::Dm => other
            .as_deref()
            .is_some_and(|peer| matches!(&ui.view, View::Dm(p) if p == peer)),
    };
    if viewing {
        ui.follow = true;
        ui.scroll = 0;
        ui.toast = "已清空".into();
    }
}

pub(super) fn bubble_in_clear(bubble: &Bubble, scope: Scope, other: Option<&str>) -> bool {
    match scope {
        Scope::Room => bubble.scope == Scope::Room,
        Scope::Dm => {
            bubble.scope == Scope::Dm
                && other.is_some_and(|peer| bubble.peer.as_deref() == Some(peer))
        }
    }
}

pub(super) fn seen_hist(ui: &UiState, item: &Hist) -> bool {
    match item {
        Hist::Msg { id, .. } => ui.bubbles.iter().any(|b| b.job_id.as_deref() == Some(id)),
        Hist::Sys { text, ts } => ui
            .bubbles
            .iter()
            .any(|b| b.kind == Kind::Sys && b.ts == *ts && b.text == *text),
        Hist::Prog {
            job_id,
            phase,
            text,
            ts,
            ..
        } => ui.bubbles.iter().any(|b| {
            b.job_id.as_deref() == Some(job_id.as_str())
                && b.phase == *phase
                && b.ts == *ts
                && b.text == *text
        }),
    }
}

pub(super) fn apply_server(ui: &mut UiState, msg: ServerMsg) {
    match msg {
        ServerMsg::TaskAnswerWithdrawReceipt {
            answer,
            accepted,
            error,
        } => {
            if ui.tasks.withdraw_receipt(&answer, accepted) {
                ui.toast = if accepted {
                    "上一次回复已撤回，旧链接已失效".into()
                } else {
                    error.unwrap_or_else(|| "撤回被拒绝，请刷新任务".into())
                };
            }
        }
        ServerMsg::TaskAnswerReceipt {
            task_id,
            question_id,
            submission_id,
            accepted,
            error,
            ..
        } => {
            ui.tasks
                .answer_receipt(task_id, question_id, submission_id, accepted, error);
        }
        ServerMsg::Tasks {
            tasks: records,
            pool,
        } => {
            ui.task_pool = pool;
            super::activity::sync_submission(ui);
            ui.tasks.sync(records);
            super::progress::sync(ui);
            term_links::sync(ui);
        }
        ServerMsg::Crons { crons } => {
            ui.tasks.sync_crons(crons);
        }
        ServerMsg::Plan {
            job_id,
            scope,
            asker,
            runner,
            to,
            items,
        } => {
            let peer = dm_peer(&ui.name, scope, &asker, to.as_deref());
            ui.tasks.plan(job_id, scope, peer, runner, items);
        }
        ServerMsg::Cancel { .. } => {}
        ServerMsg::Ok {
            name,
            peers,
            agents,
            room,
            dm,
            owned,
            devices,
            backends,
            ..
        } => {
            ui.task_pool = None;
            ui.name = name;
            ui.peers = peers;
            ui.devices = devices;
            ui.agents = agents;
            ui.mounts = owned;
            ui.backends = backends;
            sync_places(ui);
            for item in room {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
            for item in dm {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
        }
        ServerMsg::Err { message } => {
            ui.toast = message;
            // 本地 try_send 已清空输入；hub 拒收时必须回填，否则表现为「吃消息」。
            restore_pending_send(ui);
        }
        ServerMsg::Presence {
            peers,
            agents,
            devices,
            backends,
        } => {
            ui.peers = peers;
            ui.agents = agents;
            ui.devices = devices;
            ui.backends = backends;
            sync_places(ui);
        }
        ServerMsg::Name { name } => {
            let old = std::mem::replace(&mut ui.name, name.clone());
            if !old.is_empty() {
                for b in &mut ui.bubbles {
                    if b.from == old {
                        b.from = name.clone();
                    }
                }
            }
            ui.login = name.clone();
            save_name(&name);
            ui.toast = format!("已改名为 {name}");
        }
        ServerMsg::Sys { text, ts } => park_above_live(
            ui,
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Sys,
                from: RUMI.into(),
                text,
                status: String::new(),
                phase: Phase::Done,
                ts,
            },
        ),
        ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => {
            if from == ui.name {
                if let Some(i) = ui.pending_send.iter().position(|pending| pending.id == id) {
                    ui.pending_send.remove(i);
                    if let Some(bubble) = ui.bubbles.iter_mut().find(|bubble| {
                        bubble.kind == Kind::Human && bubble.job_id.as_deref() == Some(&id)
                    }) {
                        bubble.text = text.clone();
                        bubble.ts = ts;
                        bubble.scope = scope;
                        bubble.peer = dm_peer(&ui.name, scope, &from, to.as_deref());
                    }
                    super::activity::acknowledged(ui, &id, scope);
                    super::activity::sync_submission(ui);
                }
            }
            if ui.bubbles.iter().any(|bubble| {
                bubble.kind == Kind::Human && bubble.job_id.as_deref() == Some(id.as_str())
            }) {
                return;
            }
            let peer = dm_peer(&ui.name, scope, &from, to.as_deref());
            note_unread(ui, scope, peer.as_deref());
            park_above_live(
                ui,
                Bubble {
                    job_id: Some(id),
                    scope,
                    peer,
                    kind: Kind::Human,
                    from,
                    text,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                },
            );
        }
        ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } => {
            if asker == ui.name {
                super::activity::settle_submission(ui, &job_id, phase);
            }
            let peer = match scope {
                Scope::Room => None,
                Scope::Dm => Some(if ui.name == runner {
                    asker.clone()
                } else {
                    runner.clone()
                }),
            };
            let _ = to;
            if phase == Phase::Accepted && !text.trim().is_empty() {
                ui.bubbles.retain(|bubble| {
                    bubble.kind == Kind::Human || bubble.job_id.as_deref() != Some(job_id.as_str())
                });
                note_unread(ui, scope, peer.as_deref());
                park_above_live(
                    ui,
                    Bubble {
                        job_id: Some(job_id),
                        scope,
                        peer,
                        kind: Kind::Sys,
                        from: RUMI.into(),
                        text,
                        status: String::new(),
                        phase,
                        ts,
                    },
                );
                return;
            }
            if phase == Phase::Blocked {
                ui.bubbles.retain(|bubble| {
                    bubble.kind != Kind::Copilot
                        || bubble.job_id.as_deref() != Some(job_id.as_str())
                });
                return;
            }
            if matches!(
                phase,
                Phase::Other
                    | Phase::Pulse
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue
            ) {
                return;
            }
            // 内部断线终态仍收尾运行，但不覆盖正文或产生聊天通知。
            if phase == Phase::Error && text == "断线取消" {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Copilot
                        && b.job_id.as_deref() == Some(job_id.as_str())
                        && matches!(b.phase, Phase::Thinking | Phase::Streaming)
                }) {
                    let mut bubble = ui.bubbles.remove(i);
                    if !bubble.text.trim().is_empty() {
                        bubble.phase = Phase::Done;
                        bubble.status.clear();
                        bubble.ts = ts;
                        park_above_live(ui, bubble);
                    }
                }
                return;
            }
            let quiet_progress = matches!(
                phase,
                Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace
            ) && ui.tasks.records().iter().any(|task| task.job_id == job_id);
            if !quiet_progress {
                note_unread(ui, scope, peer.as_deref());
            }
            if let Some(i) = ui.bubbles.iter().rposition(|b| {
                b.kind == Kind::Copilot && b.job_id.as_deref() == Some(job_id.as_str())
            }) {
                let mut settled = false;
                let b = &mut ui.bubbles[i];
                match phase {
                    Phase::Thinking | Phase::Note
                        if matches!(b.phase, Phase::Thinking | Phase::Streaming) =>
                    {
                        b.phase = Phase::Thinking;
                        b.status = work_status(&b.status, &text);
                    }
                    Phase::Streaming => {
                        b.phase = Phase::Streaming;
                        b.text.push_str(&text);
                    }
                    Phase::Replace => {
                        b.phase = Phase::Streaming;
                        b.text = text;
                    }
                    Phase::Done => {
                        b.phase = Phase::Done;
                        if !text.is_empty() {
                            b.text = text;
                        }
                        b.status.clear();
                        b.ts = ts;
                        settled = true;
                    }
                    Phase::Error => {
                        b.phase = Phase::Error;
                        b.text = text;
                        b.status.clear();
                        b.ts = ts;
                        settled = true;
                    }
                    Phase::Thinking
                    | Phase::Note
                    | Phase::Pulse
                    | Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                }
                if settled {
                    let bubble = ui.bubbles.remove(i);
                    park_above_live(ui, bubble);
                }
            } else {
                let bubble = Bubble {
                    job_id: Some(job_id),
                    scope,
                    peer,
                    kind: Kind::Copilot,
                    from: runner,
                    text: if matches!(phase, Phase::Thinking | Phase::Note) {
                        String::new()
                    } else {
                        text.clone()
                    },
                    status: if matches!(phase, Phase::Thinking | Phase::Note) {
                        work_status("", &text)
                    } else {
                        String::new()
                    },
                    phase: if phase == Phase::Note {
                        Phase::Thinking
                    } else {
                        phase
                    },
                    ts,
                };
                if phase == Phase::Done {
                    park_above_live(ui, bubble);
                } else {
                    ui.bubbles.push(bubble);
                }
            }
        }
        ServerMsg::Job { .. } | ServerMsg::Compact { .. } => {}
        ServerMsg::Compacted { chars } => {
            ui.toast = format!("上下文已压缩为 {chars} 字；聊天和任务记录保留");
        }
        ServerMsg::Cleared { scope, a, b } => apply_cleared(ui, scope, &a, &b),
    }
}

pub(super) fn work_status(previous: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return previous.to_string();
    }
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    let current = lines.next().unwrap_or("");
    let current = if current.starts_with("接下来：") {
        previous.lines().next().unwrap_or("准备执行")
    } else {
        current
    };
    let current = normalize_step_progress_text(current);
    let mut result = format!("当前：{}", crate::agent::prompt::clip_head(&current, 96));
    let next: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("接下来："))
        .collect();
    let next = if next.is_empty() {
        previous
            .lines()
            .filter(|s| s.starts_with("接下来："))
            .collect::<Vec<_>>()
    } else {
        next
    };
    for step in next.into_iter().take(3) {
        if !step.trim_start_matches("接下来：").trim().is_empty() {
            result.push('\n');
            result.push_str(&crate::agent::prompt::clip_head(step, 96));
        }
    }
    result
}

pub(super) fn normalize_step_progress_text(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("当前：").unwrap_or(text).trim();
    if text.is_empty() {
        return String::new();
    }
    let mut words = text.split_whitespace();
    let action = words.next().unwrap_or("");
    let mut rest: Vec<&str> = words.collect();
    let render = |verb: &str, rest: Vec<&str>| {
        if rest.is_empty() {
            verb.to_string()
        } else {
            format!("{verb} {}", rest.join(" "))
        }
    };
    let render_with_target = |verb: &str, fallback: &str, rest: Vec<&str>| {
        if rest.is_empty() {
            format!("{verb} {fallback}")
        } else if rest.len() == 1 && (rest[0] == verb || rest[0] == fallback) {
            format!("{verb} {fallback}")
        } else {
            format!("{verb} {}", rest.join(" "))
        }
    };
    if matches!(
        action,
        "读取文件" | "读文" | "读取" | "修改文件" | "改文" | "修改" | "执行命令" | "命令"
            | "执行" | "调用工具" | "调用" | "检查/测试" | "检测测试" | "测试" | "检索"
            | "搜索"
    ) && rest
        .first()
        .is_some_and(|first| matches!(*first, "文件" | "命令" | "关键词" | "工具"))
    {
        rest.remove(0);
    }
    if matches!(action, "读取文件" | "读文" | "读取") {
        return render("读取", rest);
    }
    if matches!(action, "修改文件" | "改文" | "修改") {
        return render("修改", rest);
    }
    if matches!(action, "执行命令" | "命令" | "执行") {
        return render_with_target("执行", "命令", rest);
    }
    if matches!(action, "调用工具" | "调用") {
        return render_with_target("调用", "工具", rest);
    }
    if matches!(action, "检索" | "搜索") {
        return render_with_target("检索", "关键词", rest);
    }
    if matches!(action, "检查/测试" | "检测测试" | "测试") {
        return render("测试", rest);
    }
    text.to_string()
}

pub(super) fn park_above_live(ui: &mut UiState, bubble: Bubble) {
    if let Some(i) = transcript::insert_at_before_live(&ui.bubbles, bubble.scope) {
        ui.bubbles.insert(i, bubble);
    } else {
        ui.bubbles.push(bubble);
    }
}

pub(super) fn apply_hist(ui: &mut UiState, item: Hist) {
    match item {
        Hist::Sys { text, ts } => apply_server(ui, ServerMsg::Sys { text, ts }),
        Hist::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::Msg {
                id,
                scope,
                from,
                to,
                text,
                ts,
            },
        ),
        Hist::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::Prog {
                job_id,
                scope,
                asker,
                runner,
                to,
                phase,
                text,
                ts,
            },
        ),
    }
}

pub(super) fn dm_peer(me: &str, scope: Scope, from: &str, to: Option<&str>) -> Option<String> {
    if scope != Scope::Dm {
        return None;
    }
    Some(if from == me {
        to.unwrap_or("").to_string()
    } else {
        from.to_string()
    })
}

pub(super) fn note_unread(ui: &mut UiState, scope: Scope, peer: Option<&str>) {
    if scope != Scope::Dm {
        return;
    }
    let Some(peer) = peer else { return };
    if peer.is_empty() {
        return;
    }
    let viewing = matches!(&ui.view, View::Dm(p) if p == peer);
    if !viewing {
        ui.unread.insert(peer.to_string());
        ui.toast = format!("私信 · {peer}");
    }
}

pub(super) fn visible(b: &Bubble, ui: &UiState) -> bool {
    match &ui.view {
        View::Room => b.scope == Scope::Room,
        View::Dm(peer) => b.scope == Scope::Dm && b.peer.as_deref() == Some(peer.as_str()),
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::client::tui::tests::*;

    fn disconnect_progress(scope: Scope, phase: Phase, text: &str) -> ServerMsg {
        ServerMsg::Prog {
            job_id: "disconnect-fiction".into(),
            scope,
            asker: "alice".into(),
            runner: "worker".into(),
            to: Some("worker".into()),
            phase,
            text: text.into(),
            ts: 2,
        }
    }

    fn apply_disconnect_progress(ui: &mut UiState, msg: ServerMsg, history: bool) {
        if history {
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
                panic!("expected progress");
            };
            apply_hist(
                ui,
                Hist::Prog {
                    job_id,
                    scope,
                    asker,
                    runner,
                    to,
                    phase,
                    text,
                    ts,
                },
            );
        } else {
            apply_server(ui, msg);
        }
    }

    #[test]
    fn completed_notice_replaces_only_its_job_live_and_replayed() {
        for history in [false, true] {
            for scope in [Scope::Room, Scope::Dm] {
                for initial in [None, Some(Phase::Thinking), Some(Phase::Streaming)] {
                    let mut ui = sample();
                    ui.bubbles.clear();
                    apply_server(
                        &mut ui,
                        ServerMsg::Msg {
                            id: "request-fiction".into(),
                            scope,
                            from: "alice".into(),
                            to: Some("worker".into()),
                            text: "保留用户请求".into(),
                            ts: 1,
                        },
                    );
                    if let Some(phase) = initial {
                        apply_disconnect_progress(
                            &mut ui,
                            disconnect_progress(scope, phase, "详细执行结果"),
                            history,
                        );
                    }
                    apply_disconnect_progress(
                        &mut ui,
                        disconnect_progress(scope, Phase::Done, ""),
                        history,
                    );
                    let completion = disconnect_progress(scope, Phase::Accepted, "修复登录 已完成");
                    for _ in 0..2 {
                        apply_disconnect_progress(&mut ui, completion.clone(), history);
                    }
                    assert_eq!(ui.bubbles.len(), 2);
                    assert!(ui.bubbles[0].kind == Kind::Human);
                    let notice = &ui.bubbles[1];
                    assert!(notice.kind == Kind::Sys);
                    assert_eq!(notice.phase, Phase::Accepted);
                    assert_eq!(notice.text, "修复登录 已完成");
                    assert_eq!(notice.scope, scope);
                    assert_eq!(
                        notice.peer.as_deref(),
                        (scope == Scope::Dm).then_some("worker")
                    );
                    assert!(seen_hist(
                        &ui,
                        &Hist::Prog {
                            job_id: "disconnect-fiction".into(),
                            scope,
                            asker: "alice".into(),
                            runner: "worker".into(),
                            to: Some("worker".into()),
                            phase: Phase::Accepted,
                            text: "修复登录 已完成".into(),
                            ts: 2,
                        }
                    ));
                }
            }
        }
    }

    #[test]
    fn ordinary_answer_and_empty_acceptance_keep_dialogue() {
        for history in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            for (phase, text) in [
                (Phase::Streaming, "普通回答"),
                (Phase::Done, ""),
                (Phase::Accepted, ""),
            ] {
                apply_disconnect_progress(
                    &mut ui,
                    disconnect_progress(Scope::Room, phase, text),
                    history,
                );
            }
            assert_eq!(ui.bubbles.len(), 1);
            assert!(ui.bubbles[0].kind == Kind::Copilot);
            assert_eq!(ui.bubbles[0].text, "普通回答");
            assert_eq!(ui.bubbles[0].phase, Phase::Done);
        }
    }

    #[test]
    fn disconnect_terminal_is_silent_for_live_and_history() {
        for history in [false, true] {
            for scope in [Scope::Room, Scope::Dm] {
                for initial in [None, Some(Phase::Thinking), Some(Phase::Streaming)] {
                    let mut ui = sample();
                    ui.bubbles.clear();
                    apply_server(
                        &mut ui,
                        ServerMsg::Msg {
                            id: "request-fiction".into(),
                            scope,
                            from: "alice".into(),
                            to: Some("worker".into()),
                            text: "fictional request".into(),
                            ts: 1,
                        },
                    );
                    if let Some(phase) = initial {
                        apply_disconnect_progress(
                            &mut ui,
                            disconnect_progress(scope, phase, "fictional partial"),
                            history,
                        );
                    }
                    ui.unread.clear();
                    ui.toast = "unchanged".into();
                    for _ in 0..2 {
                        apply_disconnect_progress(
                            &mut ui,
                            disconnect_progress(scope, Phase::Error, "断线取消"),
                            history,
                        );
                        assert_eq!(ui.toast, "unchanged");
                        assert!(ui.unread.is_empty());
                        assert!(!ui.want_restart && !ui.want_reload);
                        assert_eq!(
                            ui.bubbles.iter().filter(|b| b.kind == Kind::Human).count(),
                            1
                        );
                        assert!(ui.bubbles.iter().all(|b| b.phase == Phase::Done));
                        assert!(ui.bubbles.iter().all(|b| b.status.is_empty()));
                        let output = ui
                            .bubbles
                            .iter()
                            .filter(|b| b.kind == Kind::Copilot)
                            .collect::<Vec<_>>();
                        if initial == Some(Phase::Streaming) {
                            assert_eq!(output.len(), 1);
                            assert_eq!(output[0].text, "fictional partial");
                        } else {
                            assert!(output.is_empty());
                        }
                        ui.view = match scope {
                            Scope::Room => View::Room,
                            Scope::Dm => View::Dm("worker".into()),
                        };
                        let rendered = transcript::lines(&ui, 100);
                        assert!(rendered.0.iter().all(|line| {
                            !transcript::SPIN
                                .iter()
                                .any(|spin| line.to_string().contains(spin))
                        }));
                        assert!(!rendered
                            .0
                            .iter()
                            .any(|line| line.to_string().contains("断线取消")));
                        ui.view = View::Room;
                    }
                }
            }
        }
    }

    #[test]
    fn disconnect_preserves_settled_output_and_other_errors() {
        for history in [false, true] {
            for scope in [Scope::Room, Scope::Dm] {
                for (phase, text) in [
                    (Phase::Done, "fictional final"),
                    (Phase::Error, "fictional error"),
                    (Phase::Error, "已停止"),
                    (Phase::Error, "断线取消：其他错误"),
                    (Phase::Done, "断线取消"),
                ] {
                    let mut ui = sample();
                    ui.bubbles.clear();
                    apply_disconnect_progress(
                        &mut ui,
                        disconnect_progress(scope, phase, text),
                        history,
                    );
                    assert_eq!(ui.bubbles.len(), 1);
                    assert_eq!(ui.bubbles[0].phase, phase);
                    assert_eq!(ui.bubbles[0].text, text);
                    assert_eq!(ui.unread.contains("worker"), scope == Scope::Dm);
                    ui.unread.clear();
                    ui.toast = "unchanged".into();
                    apply_disconnect_progress(
                        &mut ui,
                        disconnect_progress(scope, Phase::Error, "断线取消"),
                        history,
                    );
                    assert_eq!(ui.bubbles.len(), 1);
                    assert_eq!(ui.bubbles[0].phase, phase);
                    assert_eq!(ui.bubbles[0].text, text);
                    assert!(ui.unread.is_empty());
                    assert_eq!(ui.toast, "unchanged");
                }
            }
        }
    }

    #[test]
    fn task_completion_and_failure_never_request_restart() {
        let mut ui = sample();
        for scope in [Scope::Room, Scope::Dm] {
            for phase in [Phase::Thinking, Phase::Done, Phase::Error] {
                apply_server(
                    &mut ui,
                    ServerMsg::Prog {
                        job_id: "no-auto-restart".into(),
                        scope,
                        asker: "alice".into(),
                        runner: "worker".into(),
                        to: Some("worker".into()),
                        phase,
                        text: "result mentions /reload /restart /update".into(),
                        ts: 1,
                    },
                );
                assert!(!ui.want_restart);
                assert!(!ui.want_reload);
            }
        }
    }

    #[test]
    fn receipt_status_replaces_one_row_and_duplicate_notice_keeps_user_text() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.name = "sender-fiction".into();
        let receipt = |id: &str| ServerMsg::Msg {
            id: id.into(),
            scope: Scope::Room,
            from: "sender-fiction".into(),
            to: None,
            text: "fictional request".into(),
            ts: 1,
        };
        let progress = |id: &str, phase, text: &str| ServerMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: "sender-fiction".into(),
            runner: "runner-fiction".into(),
            to: None,
            phase,
            text: text.into(),
            ts: 2,
        };
        apply_server(&mut ui, receipt("request-fiction"));
        for (text, expected) in [
            ("runner-fiction 正在处理（排队中）", "runner-fiction 正在处理（排队中）"),
            ("冷启动中：加载 MCP 与索引", "冷启动中：加载 MCP 与索引"),
            ("正在运行中", "正在运行中"),
            ("读取文件 fictional.rs", "读取 fictional.rs"),
            ("修改文件 src/main.rs", "修改 src/main.rs"),
            ("执行命令 cargo test", "执行 cargo test"),
            ("执行", "执行 命令"),
            ("执行 执行", "执行 命令"),
            ("调用", "调用 工具"),
            ("调用 调用", "调用 工具"),
            ("调用工具", "调用 工具"),
            ("检测测试 cargo test", "测试 cargo test"),
            ("检索", "检索 关键词"),
            ("检索 检索", "检索 关键词"),
        ] {
            apply_server(&mut ui, progress("job-fiction", Phase::Thinking, text));
            assert_eq!(ui.bubbles.len(), 2);
            assert_eq!(ui.bubbles[1].status, format!("当前：{expected}"));
        }
        apply_server(
            &mut ui,
            progress("job-fiction", Phase::Note, "核对虚构计划"),
        );
        assert_eq!(ui.bubbles.len(), 2);
        assert!(ui.bubbles[1].status.contains("核对虚构计划"));
        apply_server(&mut ui, receipt("duplicate-fiction"));
        apply_server(
            &mut ui,
            progress(
                "duplicate-fiction",
                Phase::Done,
                "runner-fiction 已有相同任务在处理（本句未派发）",
            ),
        );
        apply_server(&mut ui, receipt("duplicate-fiction"));
        assert_eq!(
            ui.bubbles.iter().filter(|b| b.kind == Kind::Human).count(),
            2
        );
        assert!(ui
            .bubbles
            .iter()
            .any(|b| b.text.contains("已有相同任务在处理")));
        apply_server(
            &mut ui,
            progress("job-fiction", Phase::Done, "fictional result"),
        );
        let job = ui
            .bubbles
            .iter()
            .filter(|b| b.kind == Kind::Copilot && b.job_id.as_deref() == Some("job-fiction"))
            .collect::<Vec<_>>();
        assert_eq!(job.len(), 1);
        assert_eq!(job[0].text, "fictional result");
        assert!(job[0].status.is_empty());
        apply_server(
            &mut ui,
            progress("failed-fiction", Phase::Thinking, "正在处理"),
        );
        apply_server(
            &mut ui,
            progress("failed-fiction", Phase::Error, "fictional error"),
        );
        assert_eq!(
            ui.bubbles
                .iter()
                .filter(|b| b.job_id.as_deref() == Some("failed-fiction"))
                .count(),
            1
        );
        assert!(ui
            .bubbles
            .iter()
            .any(|b| b.phase == Phase::Error && b.text == "fictional error"));
    }

    #[tokio::test]
    async fn receipt_tcp_is_rendered_under_one_second_before_first_backend_event() {
        use rumi_core::client::{Client, Join};
        let data = std::env::temp_dir().join(format!("rumi-receipt-{}", crate::protocol::nid()));
        let host = std::net::Ipv4Addr::LOCALHOST.to_string();
        let hub = crate::hub::start_hub(&host, 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Client::connect(&host, hub.addr.port()).await.unwrap();
        worker
            .join(Join {
                agent: true,
                ..Join::chat("runner-fiction", "")
            })
            .await
            .unwrap();
        while !matches!(worker.recv().await.unwrap().unwrap(), ServerMsg::Ok { .. }) {}
        let mut room = Client::connect_chat(&host, hub.addr.port(), "sender-fiction", "")
            .await
            .unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        ui.name = "sender-fiction".into();
        while !matches!(room.recv().await.unwrap().unwrap(), ServerMsg::Ok { .. }) {}
        room.send(ClientMsg::Tasks).await.unwrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 30)).unwrap();
        for (request, text, expected) in [
            ("first-fiction", "fictional work", "正在处理"),
            ("parallel-fiction", "unrelated chore", "正在处理"),
            ("duplicate-fiction", "fictional work", "已有相同任务在处理"),
        ] {
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                room.send(ClientMsg::Say {
                    text: text.into(),
                    ask: true,
                    runner: Some("runner-fiction".into()),
                    id: request.into(),
                })
                .await
                .unwrap();
                loop {
                    apply_server(&mut ui, room.recv().await.unwrap().unwrap());
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let rendered = frame_text(&terminal);
                    if rendered.contains(text) && rendered.contains(expected) {
                        assert!(
                            !ui.progress.hits.is_empty(),
                            "receipt needs a clickable task status"
                        );
                        assert_static_transcript(&ui);
                        break;
                    }
                }
            })
            .await
            .expect("receipt/status not rendered within one second");
            let log = std::fs::read_to_string(data.join("log/chat")).unwrap();
            assert!(log.contains(text));
        }
        // The worker has sent no progress at all: all visible feedback originated at acceptance.
        let id = loop {
            if let ServerMsg::Job { job_id, .. } = worker.recv().await.unwrap().unwrap() {
                break job_id;
            }
        };
        let progress = |phase, text: &str| ClientMsg::Prog {
            job_id: id.clone(),
            scope: Scope::Room,
            asker: "sender-fiction".into(),
            to: None,
            phase,
            text: text.into(),
        };
        worker
            .send(progress(Phase::Thinking, "读取文件 fictional.rs"))
            .await
            .unwrap();
        worker
            .send(progress(Phase::Done, "fictional final result"))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                apply_server(&mut ui, room.recv().await.unwrap().unwrap());
                if ui
                    .bubbles
                    .iter()
                    .any(|b| b.text == "fictional final result")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            ui.bubbles
                .iter()
                .filter(|b| b.kind == Kind::Copilot && b.job_id.as_deref() == Some(id.as_str()))
                .count(),
            1
        );
        hub.shutdown().await;
        drop(room);
        drop(worker);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn work_status_limits_the_plan_and_can_clear_it() {
        let plan = work_status(
            "",
            "当前：监听\n接下来：甲\n接下来：乙\n接下来：丙\n接下来：丁",
        );
        assert_eq!(plan.lines().count(), 4);
        assert!(!plan.contains('丁'));
        assert_eq!(work_status(&plan, "当前：完成\n接下来："), "当前：完成");
        assert_eq!(work_status(&plan, ""), plan);
    }

    #[test]
    fn replay_keeps_the_error_bubble() {
        let mut ui = sample();
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: "连接断了: reset · ~/x".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 9,
        });
        let seen = Hist::Sys {
            text: "bob 进入".into(),
            ts: 1,
        };
        assert!(!seen_hist(&ui, &seen));
        apply_hist(&mut ui, seen.clone());
        assert!(seen_hist(&ui, &seen));
        assert!(ui.bubbles.iter().any(|b| b.text.starts_with("连接断了")));
    }

    #[test]
    fn note_and_pulse_do_not_become_chat_rows() {
        let mut ui = sample();
        let before = ui.bubbles.len();
        for phase in [Phase::Note, Phase::Pulse] {
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: "j".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "bob".into(),
                    to: None,
                    phase,
                    text: "先看输入框".into(),
                    ts: 2,
                },
            );
        }
        assert_eq!(ui.bubbles.len(), before);
        assert!(ui.bubbles.iter().all(|b| b.text != "先看输入框"));
        assert!(ui.bubbles.iter().any(|b| b.phase == Phase::Thinking));
    }

    #[test]
    fn live_stays_under_system_message() {
        let mut ui = sample();
        apply_server(
            &mut ui,
            ServerMsg::Sys {
                text: "收到".into(),
                ts: 3,
            },
        );
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "later".into(),
                scope: Scope::Room,
                from: "carol".into(),
                to: None,
                text: "后来的话".into(),
                ts: 4,
            },
        );
        let sys = ui.bubbles.iter().position(|b| b.text == "收到").unwrap();
        let msg = ui
            .bubbles
            .iter()
            .position(|b| b.text == "后来的话")
            .unwrap();
        let live = ui
            .bubbles
            .iter()
            .position(|b| b.phase == Phase::Thinking)
            .unwrap();
        assert!(sys < live, "system message should precede the live turn");
        assert!(msg < live, "history should precede the live turn");
        assert!(sys < msg);
        super::super::tests::assert_static_transcript(&ui);
    }

    #[test]
    fn done_backfill_follows_result_time_order() {
        let mut ui = sample();
        ui.bubbles.clear();
        let mut send = |job_id: &str, phase: Phase, text: &str, ts| {
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: job_id.into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "bob".into(),
                    to: None,
                    phase,
                    text: text.into(),
                    ts,
                },
            );
        };
        send("older", Phase::Thinking, "旧问题进行中", 10);
        send("newer", Phase::Thinking, "新问题进行中", 20);
        send("newer", Phase::Done, "新问题终稿", 30);
        send("older", Phase::Done, "旧问题终稿", 40);

        let finals: Vec<_> = ui
            .bubbles
            .iter()
            .filter(|b| b.kind == Kind::Copilot && b.phase == Phase::Done)
            .map(|b| (b.text.as_str(), b.ts))
            .collect();
        assert_eq!(finals, vec![("新问题终稿", 30), ("旧问题终稿", 40)]);
    }
}
