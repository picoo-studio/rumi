//! net apply responsibility extracted from the event loop.

use std::path::PathBuf;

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
        Hist::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => {
            let peer = dm_peer(&ui.name, *scope, asker, to.as_deref());
            ui.bubbles.iter().any(|b| {
                b.kind == Kind::Sys
                    && b.scope == *scope
                    && b.peer == peer
                    && b.ts == *ts
                    && b.text == *text
            })
        }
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
        ServerMsg::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => {
            let peer = dm_peer(&ui.name, scope, &asker, to.as_deref());
            park_above_live(
                ui,
                Bubble {
                    job_id: None,
                    scope,
                    peer,
                    kind: Kind::Sys,
                    from: RUMI.into(),
                    text,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                },
            );
        }

        ServerMsg::DeviceUpdate { .. }
        | ServerMsg::DevicePing { .. }
        | ServerMsg::DeviceReply { .. }
        | ServerMsg::RunnerDrainAck { .. } => {}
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
            ui.tasks.sync(records);
            super::activity::sync_submission(ui);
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
            crate::agent::tools::devices::set_owner(&ui.name);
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
            crate::agent::tools::devices::set_owner(&name);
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
            let peer = match scope {
                Scope::Room => None,
                Scope::Dm => Some(if ui.name == runner {
                    asker.clone()
                } else {
                    runner.clone()
                }),
            };
            let _ = to;
            super::activity::settle_submission(ui, &job_id, phase);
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
            if phase == Phase::Error && text == "断线取消" {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Copilot && b.job_id.as_deref() == Some(job_id.as_str())
                }) {
                    let mut bubble = ui.bubbles.remove(i);
                    if !bubble.text.is_empty() {
                        bubble.phase = Phase::Done;
                        bubble.status.clear();
                        bubble.ts = ts;
                        park_above_live(ui, bubble);
                    }
                }
                return;
            }
            if !super::progress::managed_job(ui, &job_id)
                || !matches!(
                    phase,
                    Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace
                )
            {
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
        ServerMsg::Job { .. } | ServerMsg::Compact { .. } | ServerMsg::McpConfig { .. } => {}
        ServerMsg::Compacted { chars } => {
            ui.toast = format!("上下文已压缩为 {chars} 字；聊天和任务记录保留");
        }
        ServerMsg::Cleared { scope, a, b } => apply_cleared(ui, scope, &a, &b),
    }
}

pub(super) async fn apply_freshness_update(
    net: mpsc::Sender<ClientMsg>,
    data: PathBuf,
    cwd: PathBuf,
    target: String,
) -> Result<(), String> {
    let local = crate::client::device::local_update_snapshot();
    net.send(ClientMsg::DeviceStatus {
        sha: local.sha,
        update_state: "updating".into(),
        update_error: String::new(),
        deployment: None,
    })
    .await
    .map_err(|e| e.to_string())?;
    let (updated, state) = tokio::task::spawn_blocking(move || {
        let mut result = crate::update::run_target(&data, &cwd, Some(&target));
        let state = crate::client::device::primary_repo(&cwd)
            .and_then(|repo| crate::update::update_snapshot(&repo));
        if result.is_ok() {
            if let Err(error) = &state {
                result = Err(error.clone());
            }
        }
        (result, state)
    })
    .await
    .map_err(|e| e.to_string())?;
    net.send(ClientMsg::DeviceStatus {
        sha: crate::client::device::local_update_snapshot().sha,
        update_state: match &updated {
            Ok(_) => state
                .as_ref()
                .map(|state| state.state.as_str())
                .ok()
                .filter(|state| !state.is_empty())
                .unwrap_or("waiting"),
            Err(error) if error.starts_with("ci_red") => "ci_red",
            Err(error) if error.starts_with("ci_pending") => "ci_pending",
            Err(error) if error.starts_with("activation_pending") => "activation_pending",
            Err(_) => "failed",
        }
        .into(),
        update_error: updated.as_ref().err().cloned().unwrap_or_default(),
        deployment: None,
    })
    .await
    .map_err(|e| e.to_string())?;
    updated.map(|_| ())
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
    let current = current.strip_prefix("当前：").unwrap_or(current);
    let normalized_current = normalize_step_progress_text(current);
    let current = if normalized_current.is_empty() {
        current.to_string()
    } else {
        normalized_current
    };
    let mut result = format!("当前：{current}");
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
    if text.trim().trim_start_matches("当前：").trim().is_empty() {
        String::new()
    } else {
        crate::jobs::step_summary::progress_text(text)
    }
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
        Hist::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::TaskMerged {
                scope,
                asker,
                to,
                text,
                ts,
            },
        ),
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

    #[test]
    fn incoming_dm_is_stored_without_replacing_toast_or_entering_room() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.toast = "原提示".into();
        let to = Some(ui.name.clone());
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "private-message".into(),
                scope: Scope::Dm,
                from: "bob".into(),
                to,
                text: "私信正文".into(),
                ts: 42,
            },
        );
        assert_eq!(ui.toast, "原提示");
        assert!(ui.unread.contains("bob"));
        assert_eq!(ui.bubbles.len(), 1);
        assert_eq!(ui.bubbles[0].text, "私信正文");
        assert!(!visible(&ui.bubbles[0], &ui));
        ui.view = View::Dm("bob".into());
        assert!(visible(&ui.bubbles[0], &ui));
    }

    #[test]
    fn disconnect_terminal_is_quiet_live_and_in_history_without_losing_body() {
        for history in [false, true] {
            for scope in [Scope::Room, Scope::Dm] {
                for body in [None, Some(""), Some("已有正文")] {
                    let mut ui = sample();
                    ui.bubbles.clear();
                    let event = |phase, text: &str| Hist::Prog {
                        job_id: "disconnected".into(),
                        scope,
                        asker: "alice".into(),
                        runner: "bob".into(),
                        to: Some("bob".into()),
                        phase,
                        text: text.into(),
                        ts: 42,
                    };
                    let apply = |ui: &mut UiState, phase, text: &str| {
                        let item = event(phase, text);
                        if history {
                            apply_hist(ui, item);
                        } else {
                            let Hist::Prog {
                                job_id,
                                scope,
                                asker,
                                runner,
                                to,
                                phase,
                                text,
                                ts,
                            } = item
                            else {
                                unreachable!()
                            };
                            apply_server(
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
                            );
                        }
                    };
                    if let Some(body) = body {
                        apply(&mut ui, Phase::Thinking, "正在处理");
                        if !body.is_empty() {
                            apply(&mut ui, Phase::Streaming, body);
                        }
                    }
                    ui.unread.clear();
                    ui.toast = "原提示".into();
                    apply(&mut ui, Phase::Error, "断线取消");
                    apply(&mut ui, Phase::Error, "断线取消");
                    assert!(ui.unread.is_empty());
                    assert_eq!(ui.toast, "原提示");
                    if body.is_some_and(|body| !body.is_empty()) {
                        assert_eq!(ui.bubbles.len(), 1);
                        let bubble = &ui.bubbles[0];
                        assert_eq!(bubble.text, body.unwrap());
                        assert_eq!(bubble.phase, Phase::Done);
                        assert!(bubble.status.is_empty());
                        assert_eq!(bubble.ts, 42);
                    } else {
                        assert!(ui.bubbles.is_empty());
                    }
                    ui.view = match scope {
                        Scope::Room => View::Room,
                        Scope::Dm => View::Dm("bob".into()),
                    };
                    let rendered = transcript::lines(&ui, 80)
                        .0
                        .iter()
                        .map(|line| line.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(!rendered.contains("断线取消"));
                    if body == Some("已有正文") {
                        assert!(rendered.contains("已有正文"));
                    }
                }
            }
        }
    }

    #[test]
    fn disconnect_terminal_settles_only_its_submission() {
        for matching in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            super::super::activity::sending(&mut ui, "问题", true, "request");
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: Vec::new(),
                    pool: Some(crate::protocol::TaskPool {
                        slots: vec![None, None, None],
                        devices: Vec::new(),
                        queued: 0,
                        turns: vec![crate::protocol::LiveTurn {
                            job_id: "disconnected".into(),
                            submission_id: if matching { "request" } else { "another" }.into(),
                        }],
                    }),
                },
            );
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: "disconnected".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "bob".into(),
                    to: None,
                    phase: Phase::Error,
                    text: "断线取消".into(),
                    ts: 42,
                },
            );
            assert_eq!(ui.progress.submission.is_none(), matching);
            assert_eq!(ui.bubbles.len(), 1);
            assert!(ui.bubbles[0].kind == Kind::Human);
        }
    }

    #[test]
    fn disconnect_filter_keeps_other_errors_and_manual_stop_visible() {
        for history in [false, true] {
            for text in ["其他错误", crate::protocol::STOPPED, "断线取消：其他错误"] {
                let mut ui = sample();
                ui.bubbles.clear();
                ui.toast = "原提示".into();
                let item = Hist::Prog {
                    job_id: "error".into(),
                    scope: Scope::Dm,
                    asker: "alice".into(),
                    runner: "bob".into(),
                    to: Some("bob".into()),
                    phase: Phase::Error,
                    text: text.into(),
                    ts: 42,
                };
                if history {
                    apply_hist(&mut ui, item);
                } else {
                    apply_server(
                        &mut ui,
                        ServerMsg::Prog {
                            job_id: "error".into(),
                            scope: Scope::Dm,
                            asker: "alice".into(),
                            runner: "bob".into(),
                            to: Some("bob".into()),
                            phase: Phase::Error,
                            text: text.into(),
                            ts: 42,
                        },
                    );
                }
                assert_eq!(ui.bubbles.len(), 1);
                assert_eq!(ui.bubbles[0].phase, Phase::Error);
                assert_eq!(ui.bubbles[0].text, text);
                assert!(ui.unread.contains("bob"));
                assert_eq!(ui.toast, "原提示");
                ui.view = View::Dm("bob".into());
                let rendered = transcript::lines(&ui, 80)
                    .0
                    .iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(rendered.contains(text));
            }
        }
    }

    #[test]
    fn step_progress_normalizes_legacy_labels_without_losing_targets() {
        for (text, expected) in [
            (" 当前：读取文件 文件 src/main.rs ", "读取 main.rs"),
            ("修改文件 src/main.rs", "修改 main.rs"),
            ("执行命令 命令 cargo check", "执行 cargo check"),
            ("调用工具 工具", "调用 工具"),
            ("搜索", "检索 1 个关键词"),
            ("检查/测试 cargo test", "测试 cargo test"),
            ("等待连接", "等待连接"),
            ("当前： ", ""),
        ] {
            assert_eq!(normalize_step_progress_text(text), expected);
        }
    }

    #[test]
    fn message_ack_removes_only_the_matching_pending_send() {
        let mut ui = sample();
        ui.pending_send.clear();
        for id in ["first", "second"] {
            ui.pending_send.push_back(PendingSend {
                id: id.into(),
                text: id.into(),
            });
        }
        let from = ui.name.clone();
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "second".into(),
                scope: Scope::Room,
                from,
                to: None,
                text: "second".into(),
                ts: 1,
            },
        );
        assert_eq!(ui.pending_send.len(), 1);
        assert_eq!(ui.pending_send.front().unwrap().id, "first");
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
        for text in [
            "runner-fiction 正在处理（排队中）",
            "冷启动中：加载 MCP 与索引",
            "正在运行中",
            "读取文件 · fictional.rs",
        ] {
            apply_server(&mut ui, progress("job-fiction", Phase::Thinking, text));
            assert_eq!(ui.bubbles.len(), 2);
            assert_eq!(ui.bubbles[1].status, work_status("", text));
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
        for (request, text, expected) in [
            ("first-fiction", "fictional work", "正在处理"),
            ("second-fiction", "second fictional work", "正在处理"),
            ("third-fiction", "third fictional work", "正在处理"),
            ("queued-fiction", "different fictional work", "排队中"),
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
                    let mut rendered = transcript::lines(&ui, 100)
                        .0
                        .iter()
                        .map(|row| row.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    rendered.push_str(&super::super::activity::pool_line(&ui, 100).to_string());
                    if rendered.contains(text) && rendered.contains(expected) {
                        break;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{request}: receipt/status not rendered within one second"));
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
            .send(progress(Phase::Thinking, "读取文件 · fictional.rs"))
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
    fn task_merge_dm_notice_is_system_information_live_and_after_history_restore() {
        let mut live = sample();
        live.name = "owner".into();
        let hist = Hist::TaskMerged {
            scope: Scope::Dm,
            asker: "owner".into(),
            to: Some("worker".into()),
            text: "已合并 private theme".into(),
            ts: 15,
        };
        apply_server(
            &mut live,
            ServerMsg::TaskMerged {
                scope: Scope::Dm,
                asker: "owner".into(),
                to: Some("worker".into()),
                text: "已合并 private theme".into(),
                ts: 15,
            },
        );
        assert!(seen_hist(&live, &hist));
        let notice = live
            .bubbles
            .iter()
            .find(|b| b.text == "已合并 private theme")
            .unwrap();
        assert!(notice.kind == Kind::Sys);
        assert_eq!(notice.scope, Scope::Dm);
        assert_eq!(notice.peer.as_deref(), Some("worker"));
        let mut restored = sample();
        restored.name = "worker".into();
        apply_hist(&mut restored, hist.clone());
        assert!(seen_hist(&restored, &hist));
        let notice = restored
            .bubbles
            .iter()
            .find(|b| b.text == "已合并 private theme")
            .unwrap();
        assert!(notice.kind == Kind::Sys);
        assert_eq!(notice.scope, Scope::Dm);
        assert_eq!(notice.peer.as_deref(), Some("owner"));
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
        let spin = ui
            .bubbles
            .iter()
            .position(|b| b.phase == Phase::Thinking)
            .unwrap();
        assert!(sys < spin, "system message should sit above the spinner");
        assert!(msg < spin, "history should not land under the spinner");
        assert!(sys < msg);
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
