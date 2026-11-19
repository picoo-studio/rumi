use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;

use crate::protocol::{Phase, Scope, TaskPoolSlot};

use super::{paint, visible, Bubble, Kind, UiState};

pub(super) struct Submission {
    scope: Scope,
    peer: Option<String>,
    local_id: String,
    id: Option<String>,
    settled_jobs: Vec<String>,
}

pub(super) fn message_id() -> String {
    let id = crate::protocol::nid();
    let random = std::collections::hash_map::RandomState::new().hash_one(&id);
    format!("{id}-{random:x}")
}

pub(super) fn sending(ui: &mut UiState, text: &str, room: bool, id: &str) {
    let peer = if room {
        None
    } else {
        match &ui.view {
            super::View::Room => None,
            super::View::Dm(peer) => Some(peer.clone()),
        }
    };
    let scope = if peer.is_some() {
        Scope::Dm
    } else {
        Scope::Room
    };
    super::park_above_live(
        ui,
        Bubble {
            job_id: Some(id.into()),
            scope,
            peer: peer.clone(),
            kind: Kind::Human,
            from: ui.name.clone(),
            text: text.into(),
            status: String::new(),
            phase: Phase::Done,
            ts: crate::protocol::now_ms(),
        },
    );
    ui.progress.submission = Some(Submission {
        scope,
        peer,
        local_id: id.into(),
        id: None,
        settled_jobs: Vec::new(),
    });
}

pub(super) fn acknowledged(ui: &mut UiState, id: &str, scope: Scope) {
    if let Some(submission) = &mut ui.progress.submission {
        if submission.local_id == id && submission.scope == scope {
            submission.id = Some(id.into());
            // 普通私信没有启动执行者；回音只确认发送，不伪造任务。
            if scope == Scope::Dm {
                ui.progress.submission = None;
            }
        }
    }
}

pub(super) fn forget_submission(ui: &mut UiState, id: &str) {
    if ui
        .progress
        .submission
        .as_ref()
        .is_some_and(|s| s.local_id == id)
    {
        ui.progress.submission = None;
    }
}

pub(super) fn sync_submission(ui: &mut UiState) {
    let settled = ui.progress.submission.as_ref().is_some_and(|submission| {
        ui.task_pool.as_ref().is_some_and(|pool| {
            pool.turns.iter().any(|turn| {
                turn.submission_id == submission.local_id
                    && submission.settled_jobs.contains(&turn.job_id)
            })
        })
    });
    if settled
        || submission_bubble(ui).is_some_and(|bubble| {
            matches!(
                bubble.phase,
                Phase::Done | Phase::Error | Phase::Accepted | Phase::Blocked
            )
        })
    {
        ui.progress.submission = None;
    }
}

pub(super) fn settle_submission(ui: &mut UiState, id: &str, phase: Phase) {
    if !matches!(
        phase,
        Phase::Done | Phase::Error | Phase::Accepted | Phase::Blocked
    ) {
        return;
    }
    if let Some(submission) = &mut ui.progress.submission {
        if submission.local_id == id {
            ui.progress.submission = None;
            return;
        }
        if !submission.settled_jobs.iter().any(|job| job == id) {
            submission.settled_jobs.push(id.into());
        }
    }
    sync_submission(ui);
}

fn submission_bubble(ui: &UiState) -> Option<&Bubble> {
    let submission = ui.progress.submission.as_ref()?;
    ui.bubbles
        .iter()
        .enumerate()
        .filter(|(_, bubble)| {
            bubble.kind != Kind::Human
                && bubble.scope == submission.scope
                && bubble.peer == submission.peer
                && ui.task_pool.as_ref().is_some_and(|pool| {
                    pool.turns.iter().any(|turn| {
                        bubble.job_id.as_deref() == Some(turn.job_id.as_str())
                            && turn.submission_id == submission.local_id
                    })
                })
        })
        .max_by_key(|(index, bubble)| (bubble.ts, *index))
        .map(|(_, bubble)| bubble)
}

fn submission_status(ui: &UiState) -> Option<&str> {
    ui.progress.submission.as_ref().and_then(|submission| {
        let visible = match &ui.view {
            super::View::Room => submission.scope == Scope::Room,
            super::View::Dm(peer) => submission.peer.as_ref() == Some(peer),
        };
        if !visible {
            return None;
        }
        if let Some(bubble) = submission_bubble(ui) {
            if bubble.status.is_empty() {
                Some("处理中")
            } else {
                Some(bubble.status.as_str())
            }
        } else if submission.id.is_some() {
            None
        } else {
            Some("发送中")
        }
    })
}

pub(super) fn latest_dialogue(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .enumerate()
        .filter(|(_, b)| b.kind == Kind::Human && visible(b, ui))
        .max_by_key(|(i, b)| (b.ts, *i))
        .map(|(_, b)| b)
        .or_else(|| {
            ui.bubbles
                .iter()
                .enumerate()
                .filter(|(_, b)| b.kind == Kind::Copilot && visible(b, ui))
                .max_by_key(|(i, b)| (b.ts, *i))
                .map(|(_, b)| b)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::tests::{assert_static_transcript, frame_text, sample};
    use crate::client::tui::{apply_server, frame, View};
    use crate::protocol::{
        now_ms, ClientKind, Device, ExecutionState, LiveTurn, Scope, ServerMsg, TaskPool,
        TaskPoolDevice, TaskPoolSlot,
    };
    use ratatui::{backend::TestBackend, Terminal};
    use unicode_width::UnicodeWidthStr;

    fn snapshot(ui: &mut UiState, ids: &[(&str, &str)]) {
        apply_server(
            ui,
            ServerMsg::Tasks {
                tasks: Vec::new(),
                pool: Some(TaskPool {
                    slots: vec![Some(ExecutionState::Running), None, None],
                    devices: Vec::new(),
                    queued: 0,
                    turns: ids
                        .iter()
                        .map(|(job, submission)| LiveTurn {
                            job_id: (*job).into(),
                            submission_id: (*submission).into(),
                        })
                        .collect(),
                }),
            },
        );
    }

    fn text(ui: &UiState) -> String {
        super::super::transcript::lines(ui, 100)
            .0
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn process_shown(ui: &UiState, status: &str) -> bool {
        let latest = latest_dialogue(ui);
        assert_static_transcript(ui);
        ui.bubbles
            .iter()
            .any(|b| b.status.contains(status) && visible(b, ui) && show_process(ui, b, latest))
    }

    #[test]
    fn local_human_bubble_survives_echo_reply_and_terminal_phases() {
        for phase in [Phase::Done, Phase::Accepted] {
            let mut ui = sample();
            ui.bubbles.clear();
            ui.input = "hey".into();
            ui.cursor = 3;
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            super::super::input::room_key(
                &mut ui,
                super::super::tests::enter(),
                &mut Vec::new(),
                &mut None,
                Some(&tx),
                &mut None,
            );
            let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
                panic!("expected Say");
            };
            assert!(ui.input.is_empty());
            assert!(text(&ui).contains("hey"));
            assert_static_transcript(&ui);
            let receipt = || ServerMsg::Msg {
                id: id.clone(),
                scope: Scope::Room,
                from: "alice".into(),
                to: None,
                text: "hey".into(),
                ts: now_ms(),
            };
            apply_server(&mut ui, receipt());
            apply_server(&mut ui, receipt());
            assert_eq!(
                ui.bubbles
                    .iter()
                    .filter(|b| b.kind == Kind::Human && b.text == "hey")
                    .count(),
                1
            );
            assert!(ui.pending_send.is_empty());
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: "reply-job".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "rumi".into(),
                    to: None,
                    phase: Phase::Done,
                    text: "在。".into(),
                    ts: now_ms(),
                },
            );
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "rumi".into(),
                    to: None,
                    phase,
                    text: "已处理".into(),
                    ts: now_ms(),
                },
            );
            assert!(text(&ui).contains("hey"));
            assert!(text(&ui).contains("在。"));
            assert_eq!(
                ui.bubbles
                    .iter()
                    .filter(|b| b.kind == Kind::Human && b.text == "hey")
                    .count(),
                1
            );
            assert_static_transcript(&ui);
        }
    }

    #[test]
    fn pending_bubbles_restore_without_touching_confirmed_or_other_sends() {
        for disconnect in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            super::super::commands::handle_cmd(&mut ui, "已确认", Some(&tx), &mut None);
            let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
                panic!("expected Say");
            };
            apply_server(
                &mut ui,
                ServerMsg::Msg {
                    id,
                    scope: Scope::Room,
                    from: "alice".into(),
                    to: None,
                    text: "已确认".into(),
                    ts: now_ms(),
                },
            );
            super::super::commands::handle_cmd(&mut ui, "未确认", Some(&tx), &mut None);
            rx.try_recv().unwrap();
            assert!(text(&ui).contains("未确认"));
            if disconnect {
                super::super::commands::restore_pending_sends(&mut ui);
            } else {
                apply_server(
                    &mut ui,
                    ServerMsg::Err {
                        message: "拒收".into(),
                    },
                );
            }
            assert_eq!(ui.input, "未确认");
            assert!(!text(&ui).contains("未确认"));
            assert!(text(&ui).contains("已确认"));
        }
    }

    #[test]
    fn overlapping_sends_match_by_id_and_disconnect_restores_all_unconfirmed() {
        let mut ui = sample();
        ui.bubbles.clear();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        for _ in 0..3 {
            super::super::commands::handle_cmd(&mut ui, "相同", Some(&tx), &mut None);
        }
        let ids = (0..3)
            .map(|_| match rx.try_recv().unwrap() {
                crate::protocol::ClientMsg::Say { id, .. } => id,
                _ => panic!("expected Say"),
            })
            .collect::<Vec<_>>();
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: ids[1].clone(),
                scope: Scope::Room,
                from: "alice".into(),
                to: None,
                text: "相同".into(),
                ts: now_ms(),
            },
        );
        assert_eq!(ui.pending_send.len(), 2);
        super::super::commands::restore_pending_sends(&mut ui);
        assert_eq!(ui.input, "相同\n相同");
        assert_eq!(
            ui.bubbles
                .iter()
                .filter(|b| b.kind == Kind::Human && b.text == "相同")
                .count(),
            1
        );
        assert_eq!(ui.bubbles[0].job_id.as_deref(), Some(ids[1].as_str()));
    }

    #[test]
    fn rejection_removes_only_the_oldest_unconfirmed_send() {
        let mut ui = sample();
        ui.bubbles.clear();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        for message in ["第一条", "第二条"] {
            super::super::commands::handle_cmd(&mut ui, message, Some(&tx), &mut None);
            rx.try_recv().unwrap();
        }
        apply_server(
            &mut ui,
            ServerMsg::Err {
                message: "拒收".into(),
            },
        );
        assert_eq!(ui.input, "第一条");
        assert!(!text(&ui).contains("第一条"));
        assert!(text(&ui).contains("第二条"));
        assert!(pool_line(&ui, 100).to_string().contains("发送中"));
        assert_eq!(ui.pending_send.len(), 1);
    }

    #[test]
    fn image_and_dm_sends_use_the_same_local_bubble_and_echo_id() {
        for image in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            ui.view = View::Dm("bob".into());
            ui.input = "看一下".into();
            ui.cursor = ui.input.chars().count();
            if image {
                ui.images.push(super::super::tests::image());
            }
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            super::super::input::room_key(
                &mut ui,
                super::super::tests::enter(),
                &mut Vec::new(),
                &mut None,
                Some(&tx),
                &mut None,
            );
            let id = match rx.try_recv().unwrap() {
                crate::protocol::ClientMsg::Dm { id, .. }
                | crate::protocol::ClientMsg::Ask { id, .. } => id,
                _ => panic!("expected DM or image request"),
            };
            assert!(text(&ui).contains("看一下"));
            apply_server(
                &mut ui,
                ServerMsg::Msg {
                    id,
                    scope: Scope::Dm,
                    from: "alice".into(),
                    to: Some("bob".into()),
                    text: if image {
                        "看一下 [图片]"
                    } else {
                        "看一下"
                    }
                    .into(),
                    ts: now_ms(),
                },
            );
            assert_eq!(
                ui.bubbles.iter().filter(|b| b.kind == Kind::Human).count(),
                1
            );
            assert!(ui.pending_send.is_empty());
            assert!(ui.progress.submission.is_none());
            assert!(text(&ui).contains("看一下"));
        }
    }

    #[test]
    fn sending_feedback_bridges_ack_to_its_execution_without_claiming_a_slot() {
        let mut ui = sample();
        ui.bubbles.clear();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::super::commands::handle_cmd(&mut ui, "新问题", Some(&tx), &mut None);
        let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
            panic!("expected Say");
        };
        let line = pool_line(&ui, 100).to_string();
        assert!(
            !line.contains('○') && !line.contains('●') && line.contains("发送中"),
            "{line}"
        );
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: id.clone(),
                scope: Scope::Room,
                from: "alice".into(),
                to: None,
                text: "新问题".into(),
                ts: now_ms(),
            },
        );
        assert_eq!(pool_line(&ui, 100).to_string(), " ");
        assert!(ui.progress.submission.is_some());
        snapshot(&mut ui, &[("old", "old-request")]);
        assert!(!pool_line(&ui, 100).to_string().contains("等待处理"));
        assert!(ui.progress.submission.is_some());
        ui.view = View::Dm("bob".into());
        assert!(!pool_line(&ui, 100).to_string().contains("等待处理"));
        ui.view = View::Room;
        snapshot(&mut ui, &[("job", &id)]);
        apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: "job".into(),
                scope: Scope::Room,
                asker: "alice".into(),
                runner: "rumi-bot".into(),
                to: None,
                phase: Phase::Thinking,
                text: "当前：核对输入".into(),
                ts: now_ms(),
            },
        );
        let line = pool_line(&ui, 100).to_string();
        assert!(ui.progress.submission.is_some());
        assert!(
            line.contains("核对输入") && !line.contains("rumi-bot"),
            "{line}"
        );
    }

    #[test]
    fn submission_feedback_survives_foreground_snapshots_until_wip_progress() {
        for progress_first in [false, true] {
            let mut ui = sample();
            ui.bubbles.clear();
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            super::super::commands::handle_cmd(&mut ui, "新问题", Some(&tx), &mut None);
            let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
                panic!("expected Say");
            };
            apply_server(
                &mut ui,
                ServerMsg::Msg {
                    id: id.clone(),
                    scope: Scope::Room,
                    from: "alice".into(),
                    to: None,
                    text: "新问题".into(),
                    ts: now_ms(),
                },
            );
            let progress = ServerMsg::Prog {
                job_id: "foreground".into(),
                scope: Scope::Room,
                asker: "alice".into(),
                runner: "rumi-bot".into(),
                to: None,
                phase: Phase::Thinking,
                text: "当前：核对输入".into(),
                ts: now_ms(),
            };
            if progress_first {
                apply_server(&mut ui, progress.clone());
            }
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: Vec::new(),
                    pool: Some(TaskPool {
                        slots: vec![None, None, None],
                        devices: Vec::new(),
                        queued: 0,
                        turns: vec![LiveTurn {
                            job_id: "foreground".into(),
                            submission_id: id.clone(),
                        }],
                    }),
                },
            );
            let line = pool_line(&ui, 100).to_string();
            assert!(line.starts_with(" ○/○/○"), "{line}");
            if progress_first {
                assert!(line.contains("核对输入"), "{line}");
            } else {
                assert_eq!(line, " ○/○/○");
                assert!(ui.progress.submission.is_some());
            }
            if !progress_first {
                apply_server(&mut ui, progress);
            }
            assert!(pool_line(&ui, 100).to_string().contains("核对输入"));
            ui.view = View::Dm("bob".into());
            assert_eq!(pool_line(&ui, 100).to_string(), " ○/○/○");
            ui.view = View::Room;
            let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
            term.draw(|f| frame::draw(f, &mut ui)).unwrap();
            assert!(frame_text(&term).contains("核对输入"));

            let draft = serde_json::from_value(serde_json::json!({
                "id": "background", "job_id": "background", "scope": "room",
                "from": "alice", "runner": "rumi-bot", "title": "[WIP] draft goal",
                "status": "inflight", "result": "", "updated_ms": now_ms()
            }))
            .unwrap();
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![draft],
                    pool: Some(TaskPool {
                        slots: vec![Some(ExecutionState::Running), None, None],
                        devices: Vec::new(),
                        queued: 0,
                        turns: vec![
                            LiveTurn {
                                job_id: "foreground".into(),
                                submission_id: id.clone(),
                            },
                            LiveTurn {
                                job_id: "background".into(),
                                submission_id: id,
                            },
                        ],
                    }),
                },
            );
            assert!(pool_line(&ui, 100).to_string().contains("核对输入"));
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: "background".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "rumi-bot".into(),
                    to: None,
                    phase: Phase::Thinking,
                    text: "当前：实施计划".into(),
                    ts: now_ms(),
                },
            );
            let line = pool_line(&ui, 100).to_string();
            assert!(
                line.starts_with(" ●/○/○") && line.contains("实施计划"),
                "{line}"
            );
            assert_eq!(ui.tasks.records()[0].status, "inflight");
            let mut formal = ui.tasks.records()[0].clone();
            formal.title = "正式任务".into();
            let pool = ui.task_pool.clone();
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![formal],
                    pool,
                },
            );
            assert!(pool_line(&ui, 100).to_string().contains("实施计划"));
            assert_eq!(
                ui.bubbles.iter().filter(|b| b.kind == Kind::Human).count(),
                1
            );
            assert!(!text(&ui).contains("实施计划"));
            assert_static_transcript(&ui);
        }
    }

    #[test]
    fn submission_feedback_clears_on_correlated_reply_or_task_creation_error() {
        for phase in [Phase::Done, Phase::Error, Phase::Blocked, Phase::Accepted] {
            for terminal_first in [false, true] {
                if phase == Phase::Blocked && terminal_first {
                    continue;
                }
                let mut ui = sample();
                ui.bubbles.clear();
                let (tx, mut rx) = tokio::sync::mpsc::channel(4);
                super::super::commands::handle_cmd(&mut ui, "新问题", Some(&tx), &mut None);
                let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
                    panic!("expected Say");
                };
                apply_server(
                    &mut ui,
                    ServerMsg::Msg {
                        id: id.clone(),
                        scope: Scope::Room,
                        from: "alice".into(),
                        to: None,
                        text: "新问题".into(),
                        ts: now_ms(),
                    },
                );
                let terminal = ServerMsg::Prog {
                    job_id: "foreground".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "rumi-bot".into(),
                    to: None,
                    phase,
                    text: "响应或任务创建失败".into(),
                    ts: now_ms(),
                };
                if terminal_first {
                    apply_server(&mut ui, terminal.clone());
                }
                apply_server(
                    &mut ui,
                    ServerMsg::Tasks {
                        tasks: Vec::new(),
                        pool: Some(TaskPool {
                            slots: vec![None, None, None],
                            devices: Vec::new(),
                            queued: 0,
                            turns: vec![LiveTurn {
                                job_id: "foreground".into(),
                                submission_id: id,
                            }],
                        }),
                    },
                );
                if !terminal_first {
                    apply_server(&mut ui, terminal);
                }
                assert!(ui.progress.submission.is_none(), "{phase:?}");
                assert_eq!(pool_line(&ui, 100).to_string(), " ○/○/○");
                if phase == Phase::Error {
                    assert!(text(&ui).contains("任务创建失败"));
                }
                assert_static_transcript(&ui);
            }
        }
    }

    #[test]
    fn submission_feedback_disconnect_clears_acknowledged_wait_without_restoring_it() {
        let mut ui = sample();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        super::super::commands::handle_cmd(&mut ui, "已确认", Some(&tx), &mut None);
        let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
            panic!("expected Say");
        };
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id,
                scope: Scope::Room,
                from: "alice".into(),
                to: None,
                text: "已确认".into(),
                ts: now_ms(),
            },
        );
        assert_eq!(pool_line(&ui, 100).to_string(), " ");
        assert!(ui.progress.submission.is_some());
        ui.task_pool = None;
        super::super::commands::restore_pending_sends(&mut ui);
        assert!(ui.progress.submission.is_none());
        assert!(ui.input.is_empty());
        assert!(text(&ui).contains("已确认"));
        assert_eq!(pool_line(&ui, 100).to_string(), " ");
    }

    #[test]
    fn sending_feedback_clears_on_rejection_disconnect_and_duplicate_receipt() {
        let mut ui = sample();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        for disconnect in [false, true] {
            ui.input.clear();
            super::super::commands::handle_cmd(&mut ui, "保留消息", Some(&tx), &mut None);
            rx.try_recv().unwrap();
            if disconnect {
                super::super::commands::restore_pending_sends(&mut ui);
            } else {
                apply_server(
                    &mut ui,
                    ServerMsg::Err {
                        message: "拒收".into(),
                    },
                );
            }
            assert!(ui.progress.submission.is_none());
            assert_eq!(ui.input, "保留消息");
            assert!(!pool_line(&ui, 100).to_string().contains("发送中"));
        }
        ui.input.clear();
        super::super::commands::handle_cmd(&mut ui, "重复消息", Some(&tx), &mut None);
        let crate::protocol::ClientMsg::Say { id, .. } = rx.try_recv().unwrap() else {
            panic!("expected Say");
        };
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: id.clone(),
                scope: Scope::Room,
                from: "alice".into(),
                to: None,
                text: "重复消息".into(),
                ts: now_ms(),
            },
        );
        apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: id,
                scope: Scope::Room,
                asker: "alice".into(),
                runner: "rumi-bot".into(),
                to: None,
                phase: Phase::Done,
                text: "已有相同任务在处理（本句未派发）".into(),
                ts: now_ms(),
            },
        );
        assert!(ui.progress.submission.is_none());
        drop(rx);
        super::super::commands::handle_cmd(&mut ui, "未发送", Some(&tx), &mut None);
        assert!(ui.progress.submission.is_none());
        assert_eq!(ui.input, "未发送");
    }

    #[test]
    fn latest_dialogue_hides_old_process_but_keeps_history_and_late_results() {
        let mut ui = sample();
        ui.bubbles[0].job_id = Some("old-request".into());
        ui.bubbles[1].status = "旧任务过程".into();
        snapshot(&mut ui, &[("j", "old-request"), ("new-job", "new-request")]);
        assert!(process_shown(&ui, "旧任务过程"));
        let mut latest = ui.bubbles[0].clone();
        latest.job_id = Some("new-request".into());
        latest.text = "最新问题".into();
        latest.ts += 1;
        // Message insertion before live bubbles must not make the older job latest.
        ui.bubbles.insert(1, latest);
        let mut live = ui.bubbles[2].clone();
        live.job_id = Some("new-job".into());
        live.status = "最新过程".into();
        live.ts += 2;
        ui.bubbles.push(live);
        let shown = text(&ui);
        assert!(
            process_shown(&ui, "最新过程") && shown.contains("最新问题"),
            "{shown}"
        );
        assert!(
            shown.contains("登录态用什么存"),
            "normal history disappeared"
        );
        assert!(!process_shown(&ui, "旧任务过程"), "{shown}");
        assert_eq!(
            ui.bubbles[2].phase,
            Phase::Thinking,
            "hidden job was mutated"
        );
        ui.bubbles[2].phase = Phase::Done;
        ui.bubbles[2].text = "旧任务终稿".into();
        assert!(
            text(&ui).contains("旧任务终稿"),
            "late final answer disappeared"
        );
        assert_eq!(ui.bubbles.len(), 4, "filter must not delete stored bubbles");
    }

    #[test]
    fn continuation_uses_submission_not_start_time_and_scopes_do_not_interfere() {
        let mut ui = sample();
        ui.bubbles[0].job_id = Some("room-request".into());
        ui.bubbles[1].job_id = Some("continued".into());
        snapshot(
            &mut ui,
            &[("continued", "room-request"), ("dm-job", "dm-request")],
        );
        let mut private = ui.bubbles[0].clone();
        private.job_id = Some("dm-request".into());
        private.scope = Scope::Dm;
        private.peer = Some(ui.bubbles[1].from.clone());
        private.ts += 100;
        ui.bubbles.push(private);
        let status = ui.bubbles[1].status.clone();
        assert!(process_shown(&ui, &status));
        ui.view = View::Dm(ui.bubbles[1].from.clone());
        assert!(!process_shown(&ui, &status));
        ui.view = View::Room;
        // An older request arriving later must not take over the current process.
        let mut older = ui.bubbles[0].clone();
        older.job_id = Some("older".into());
        older.ts -= 100;
        ui.bubbles.push(older);
        assert!(process_shown(&ui, &status));
        snapshot(&mut ui, &[("continued", "older")]);
        assert!(!process_shown(&ui, &status));
    }

    #[test]
    fn pool_circles_keep_fixed_width_for_unknown_idle_execution_wait_and_queue() {
        let mut ui = sample();
        assert_eq!(pool_line(&ui, 80).to_string(), " ");
        snapshot(&mut ui, &[]);
        let pool = ui.task_pool.as_mut().unwrap();
        pool.slots = vec![
            Some(ExecutionState::Running),
            Some(ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: now_ms().saturating_sub(12_000),
            }),
            Some(ExecutionState::Running),
        ];
        pool.queued = 7;
        let line = pool_line(&ui, 80).to_string();
        assert!(line.starts_with(" ●/●/●"));
        assert!(line.contains(super::super::transcript::SPIN[ui.spin]));
        assert!(!line.contains("后台"), "{line}");
        for width in 0..30 {
            let row = pool_line(&ui, width);
            assert_eq!(row.alignment, Some(ratatui::layout::Alignment::Left));
            let line = row.to_string();
            assert!(UnicodeWidthStr::width(line.as_str()) <= width as usize);
            assert!(!line.contains("后台"), "{line}");
            if width >= 6 {
                assert!(
                    line.starts_with(" ●/●/●"),
                    "lost slots at width {width}: {line}"
                );
            }
        }
        ui.task_pool.as_mut().unwrap().slots = vec![None, None, None];
        let line = pool_line(&ui, 80).to_string();
        assert_eq!(line, " ○/○/○");
        assert!(!line.contains("后台"), "{line}");
        let states = [
            None,
            Some(ExecutionState::Running),
            Some(ExecutionState::ToolWait {
                tool: "a_very_long_tool_name".repeat(10),
                started_ms: 0,
            }),
        ];
        for first in &states {
            for second in &states {
                for third in &states {
                    let pool = ui.task_pool.as_mut().unwrap();
                    pool.slots = vec![first.clone(), second.clone(), third.clone()];
                    pool.queued = usize::MAX;
                    let line: String = pool_spans(&ui).iter().map(|s| s.content.as_ref()).collect();
                    let line = format!(" {line}");
                    assert_eq!(line.width(), 6, "{line}");
                    assert_eq!(line.chars().count(), 6, "{line}");
                    assert!(line.chars().all(|c| matches!(c, ' ' | '/' | '○' | '●')));
                }
            }
        }
        let pool = ui.task_pool.as_mut().unwrap();
        pool.slots = vec![Some(ExecutionState::Running), None, None];
        let running = pool_line(&ui, 80);
        ui.task_pool.as_mut().unwrap().slots[0] = Some(ExecutionState::ToolWait {
            tool: "view".into(),
            started_ms: 0,
        });
        assert_eq!(
            pool_line(&ui, 80),
            running,
            "waiting must not change the circle"
        );
    }

    #[test]
    fn idle_or_unknown_pool_never_animates_even_with_stale_progress_or_a_queue() {
        let mut ui = sample();
        for known in [false, true] {
            let mut baseline = None;
            snapshot(&mut ui, &[("j", "latest")]);
            let pool = ui.task_pool.as_mut().unwrap();
            pool.slots = vec![None, None, None];
            pool.queued = usize::MAX;
            if !known {
                ui.task_pool = None;
            }
            for spin in 0..super::super::transcript::SPIN.len() {
                ui.spin = spin;
                let row = pool_line(&ui, 80).to_string();
                if known {
                    assert_eq!(row, " ○/○/○");
                } else {
                    assert!(!row.contains('○') && !row.contains('●'), "{row}");
                }
                assert_eq!(baseline.get_or_insert(row.clone()), &row);
                assert!(super::super::transcript::SPIN
                    .iter()
                    .all(|s| !row.contains(s)));
                assert_static_transcript(&ui);
            }
        }
    }

    #[test]
    fn occupied_pool_animates_without_a_correlated_bubble_and_stops_when_released() {
        let mut ui = sample();
        snapshot(&mut ui, &[]);
        let mut previous = None;
        for spin in 0..super::super::transcript::SPIN.len() {
            ui.spin = spin;
            let row = pool_line(&ui, 80).to_string();
            assert!(row.starts_with(" ●/○/○"));
            assert!(row.contains(super::super::transcript::SPIN[spin]));
            assert!(row.contains("正在思考中"));
            if let Some(previous) = previous.replace(row.clone()) {
                assert_ne!(previous, row);
            }
            assert_static_transcript(&ui);
        }
        ui.task_pool.as_mut().unwrap().slots = vec![None, None, None];
        assert_eq!(pool_line(&ui, 80).to_string(), " ○/○/○");
    }

    #[test]
    fn pool_groups_by_device_and_compacts_on_narrow_width() {
        let mut ui = sample();
        snapshot(&mut ui, &[]);
        ui.task_pool = Some(TaskPool {
            slots: vec![
                Some(ExecutionState::Running),
                Some(ExecutionState::Running),
                None,
                Some(ExecutionState::Running),
                None,
                None,
            ],
            devices: vec![
                TaskPoolDevice {
                    name: "SMC".into(),
                    online: true,
                    capacity: 3,
                    slots: vec![
                        TaskPoolSlot {
                            state: Some(ExecutionState::Running),
                            task_id: Some("a".into()),
                        },
                        TaskPoolSlot {
                            state: Some(ExecutionState::Running),
                            task_id: Some("b".into()),
                        },
                        TaskPoolSlot {
                            state: None,
                            task_id: None,
                        },
                    ],
                },
                TaskPoolDevice {
                    name: "Mac".into(),
                    online: false,
                    capacity: 3,
                    slots: vec![
                        TaskPoolSlot {
                            state: Some(ExecutionState::Running),
                            task_id: Some("c".into()),
                        },
                        TaskPoolSlot {
                            state: None,
                            task_id: None,
                        },
                        TaskPoolSlot {
                            state: None,
                            task_id: None,
                        },
                    ],
                },
            ],
            queued: 0,
            turns: vec![],
        });
        let wide = pool_line(&ui, 80).to_string();
        assert!(wide.contains("SMC ●●○"), "{wide}");
        assert!(wide.contains("Mac ●○○"), "{wide}");
        let narrow = pool_line(&ui, 20).to_string();
        assert!(!narrow.contains("机"), "{narrow}");
    }

    #[test]
    fn pool_groups_duplicate_device_labels_by_tui_name() {
        let mut ui = sample();
        snapshot(&mut ui, &[]);
        ui.devices = vec![
            Device {
                name: "alice".into(),
                device: "SMC20511".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
            Device {
                name: "bob".into(),
                device: "SMC20511".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
        ];
        ui.task_pool = Some(TaskPool {
            slots: vec![
                Some(ExecutionState::Running),
                Some(ExecutionState::Running),
                None,
            ],
            devices: vec![
                TaskPoolDevice {
                    name: "SMC20511".into(),
                    online: true,
                    capacity: 1,
                    slots: vec![TaskPoolSlot {
                        state: Some(ExecutionState::Running),
                        task_id: Some("a".into()),
                    }],
                },
                TaskPoolDevice {
                    name: "SMC20511".into(),
                    online: true,
                    capacity: 1,
                    slots: vec![TaskPoolSlot {
                        state: Some(ExecutionState::Running),
                        task_id: Some("b".into()),
                    }],
                },
            ],
            queued: 0,
            turns: vec![],
        });
        let line = pool_line(&ui, 80).to_string();
        assert!(line.contains("alice ●"), "{line}");
        assert!(line.contains("bob ●"), "{line}");
        assert!(!line.contains("SMC20511"), "{line}");
    }

    #[test]
    fn pool_progress_uses_current_conversation_without_leaking_private_status() {
        let mut ui = sample();
        ui.bubbles[1].status = "房间过程".into();
        snapshot(&mut ui, &[("j", "room"), ("private-job", "private")]);
        let mut private = ui.bubbles[1].clone();
        private.job_id = Some("private-job".into());
        private.scope = Scope::Dm;
        private.peer = Some(private.from.clone());
        private.status = "私信过程".into();
        private.ts += 1;
        ui.bubbles.push(private);
        let line = pool_line(&ui, 80).to_string();
        assert!(line.contains("房间过程") && !line.contains("私信过程"));
        ui.view = View::Dm(ui.bubbles[1].from.clone());
        let line = pool_line(&ui, 80).to_string();
        assert!(line.contains("私信过程") && !line.contains("房间过程"));
    }

    #[test]
    fn progress_stays_in_bottom_pool_while_geometry_is_constant() {
        let mut ui = sample();
        ui.bubbles[0].job_id = Some("latest".into());
        snapshot(&mut ui, &[("j", "latest")]);
        let mut history = ui.bubbles[0].clone();
        history.ts -= 1;
        history.text = "正常历史\n".repeat(40);
        ui.bubbles.push(history);
        for (width, height) in [(100, 25), (40, 12), (20, 9)] {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut geometry = None;
            for follow in [true, false] {
                for (spin, status, state) in [
                    (0, "bash 9s", None),
                    (3, "view 1234s", Some(ExecutionState::Running)),
                    (
                        9,
                        "rg 12345s",
                        Some(ExecutionState::ToolWait {
                            tool: "rg".repeat(100),
                            started_ms: 0,
                        }),
                    ),
                ] {
                    ui.follow = follow;
                    ui.scroll = if follow { 0 } else { 20 };
                    ui.spin = spin;
                    ui.bubbles[1].status = status.into();
                    let pool = ui.task_pool.as_mut().unwrap();
                    let running = state.is_some();
                    pool.slots = vec![state, None, None];
                    pool.queued = spin * 100;
                    term.draw(|f| frame::draw(f, &mut ui)).unwrap();
                    let output = frame_text(&term);
                    let rows: Vec<_> = output.lines().collect();
                    let symbol: String = pool_spans(&ui)
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect();
                    let y = rows.iter().position(|row| row.contains(&symbol)).unwrap();
                    let x = rows[y].find(&symbol).unwrap();
                    let current = (x, y, symbol.width(), 1);
                    assert_eq!(*geometry.get_or_insert(current), current);
                    assert_eq!(
                        y,
                        (ui.transcript_origin.1 + ui.transcript_size.1 + 1) as usize
                    );
                    assert_eq!(
                        y + 2,
                        super::super::tests::cell_y(&term, "❯").unwrap() as usize
                    );
                    let progress_y = rows.iter().position(|row| {
                        row.contains(
                            super::super::transcript::SPIN
                                [spin % super::super::transcript::SPIN.len()],
                        )
                    });
                    if width >= 20 {
                        assert_eq!(progress_y, running.then_some(y), "{output}");
                    }
                    if width >= 40 && running {
                        assert!(output.contains(status), "{output}");
                    }
                    assert!(!output.contains("正在执行 正在"), "{output}");
                    assert_static_transcript(&ui);
                }
            }
        }
    }

    async fn pump(
        room: &mut rumi_core::client::Client,
        ui: &mut UiState,
        ready: impl Fn(&UiState) -> bool,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !ready(ui) {
                let msg = room.recv().await.unwrap().unwrap();
                if let ServerMsg::Err { message } = &msg {
                    panic!("hub rejected test request: {message}");
                }
                apply_server(ui, msg);
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "chat/pool snapshot did not converge: {:?}; {:?}",
                ui.task_pool,
                ui.bubbles
                    .iter()
                    .map(|b| (&b.job_id, b.phase, &b.text, &b.status))
                    .collect::<Vec<_>>()
            )
        });
    }

    #[tokio::test]
    async fn tcp_dialogue_switch_keeps_old_job_running_and_releases_slots_on_completion() {
        use crate::protocol::ClientMsg;
        use rumi_core::client::{Client, Join};

        let occupied = |ui: &UiState| {
            ui.task_pool.as_ref().map_or(0, |pool| {
                pool.devices
                    .iter()
                    .flat_map(|device| &device.slots)
                    .filter(|slot| slot.state.is_some())
                    .count()
            })
        };
        let data = std::env::temp_dir().join(format!("rumi-pool-chat-{}", crate::protocol::nid()));
        let hub = crate::hub::start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut a = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
        let mut b = Client::connect("127.0.0.1", hub.addr.port()).await.unwrap();
        for (client, name) in [(&mut a, "worker-a"), (&mut b, "worker-b")] {
            client
                .join(Join {
                    agent: true,
                    ..Join::chat(name, "")
                })
                .await
                .unwrap();
            while !matches!(client.recv().await.unwrap().unwrap(), ServerMsg::Ok { .. }) {}
        }
        let mut room = Client::connect_chat("127.0.0.1", hub.addr.port(), "alice", "")
            .await
            .unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        while !matches!(room.recv().await.unwrap().unwrap(), ServerMsg::Ok { .. }) {}
        room.send(ClientMsg::Tasks).await.unwrap();
        pump(&mut room, &mut ui, |ui| ui.task_pool.is_some()).await;
        let progress = |id: &str, phase, text: &str| ClientMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase,
            text: text.into(),
        };
        let mut jobs = Vec::new();
        for (index, (client, runner, request, status)) in [
            (&mut a, "worker-a", "request-a", "旧任务过程"),
            (&mut b, "worker-b", "request-b", "最新任务过程"),
        ]
        .into_iter()
        .enumerate()
        {
            room.send(ClientMsg::Say {
                text: format!("{runner} 的问题"),
                ask: true,
                runner: Some(runner.into()),
                id: request.into(),
            })
            .await
            .unwrap();
            pump(&mut room, &mut ui, |ui| {
                ui.task_pool
                    .as_ref()
                    .is_some_and(|pool| pool.turns.iter().any(|turn| turn.submission_id == request))
            })
            .await;
            let id = ui
                .task_pool
                .as_ref()
                .unwrap()
                .turns
                .iter()
                .find(|turn| turn.submission_id == request)
                .unwrap()
                .job_id
                .clone();
            client
                .send(progress(&id, Phase::Thinking, status))
                .await
                .unwrap();
            pump(&mut room, &mut ui, |ui| {
                super::super::progress::status_text(ui).contains(status)
                    && occupied(ui) == index + 1
            })
            .await;
            assert!(
                !text(&ui).contains(status),
                "task progress leaked into chat"
            );
            jobs.push(id);
        }
        let pool = ui.task_pool.as_ref().unwrap();
        assert_eq!(occupied(&ui), 2);
        assert!(pool.turns.iter().any(|turn| turn.job_id == jobs[0]));
        assert!(!process_shown(&ui, "旧任务过程"));
        a.send(progress(&jobs[0], Phase::Thinking, "旧任务仍在跑"))
            .await
            .unwrap();
        b.send(progress(&jobs[1], Phase::Thinking, "最新任务继续"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| {
            ["最新任务继续", "旧任务仍在跑"].iter().all(|status| {
                ui.bubbles
                    .iter()
                    .any(|bubble| bubble.status.contains(status))
            })
        })
        .await;
        assert!(!text(&ui).contains("最新任务继续"));
        assert!(!text(&ui).contains("旧任务仍在跑"));
        assert!(!process_shown(&ui, "旧任务仍在跑"));
        a.send(progress(&jobs[0], Phase::Done, "旧任务终稿"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| {
            text(ui).contains("旧任务终稿") && occupied(ui) == 1
        })
        .await;
        assert!(pool_line(&ui, 100).to_string().contains("最新任务继续"));
        b.send(progress(&jobs[1], Phase::Done, "最新任务终稿"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| {
            text(ui).contains("最新任务终稿") && occupied(ui) == 0
        })
        .await;
        assert!(text(&ui).contains("旧任务终稿"));
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn latest_progress_and_global_pool_stay_pinned_in_narrow_frames() {
        let mut ui = sample();
        ui.bubbles[0].job_id = Some("latest".into());
        snapshot(&mut ui, &[("j", "latest")]);
        ui.task_pool.as_mut().unwrap().slots = vec![Some(ExecutionState::Running); 3];
        let mut history = ui.bubbles[0].clone();
        history.ts -= 1;
        history.text = "正常历史\n".repeat(40);
        ui.bubbles.push(history);
        for (width, height) in [(80, 18), (20, 9), (8, 8), (3, 6), (0, 0)] {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|f| frame::draw(f, &mut ui)).unwrap();
            if width >= 8 {
                let output = frame_text(&term);
                assert!(output.contains("●/●/●"), "{width}x{height}: {output}");
                let circle_y = output
                    .lines()
                    .position(|row| row.contains("●/●/●"))
                    .unwrap();
                assert_eq!(
                    circle_y,
                    (ui.transcript_origin.1 + ui.transcript_size.1 + 1) as usize
                );
                assert_eq!(
                    circle_y + 2,
                    super::super::tests::cell_y(&term, "❯").unwrap() as usize
                );
                let buffer = term.backend().buffer();
                let right = width - 1;
                let row = output.lines().nth(circle_y).unwrap();
                let symbol_x = row.find("●/●/●").unwrap();
                assert!(row.contains("●/●/●"), "pool symbols missing: {row:?}");
                assert_eq!(
                    symbol_x,
                    UnicodeWidthStr::width(super::super::paint::PROMPT).saturating_sub(1)
                );
                if width >= 32 {
                    let progress_y = output
                        .lines()
                        .position(|row| row.contains("正在思考中"))
                        .unwrap();
                    assert_eq!(progress_y, circle_y, "{output}");
                }
                assert!(row.trim_end().width() < width as usize);
                assert!(buffer[(right, circle_y as u16)].symbol().trim().is_empty());
                assert!(!row.contains("后台"));
                assert_static_transcript(&ui);
            }
        }
    }
}

pub(super) fn show_process(ui: &UiState, bubble: &Bubble, latest: Option<&Bubble>) -> bool {
    if bubble.kind != Kind::Copilot || !matches!(bubble.phase, Phase::Thinking | Phase::Streaming) {
        return true;
    }
    let Some(latest) = latest else {
        return false;
    };
    if latest.kind == Kind::Copilot {
        return bubble.job_id == latest.job_id;
    }
    let Some(submission_id) = latest.job_id.as_deref() else {
        return bubble.ts >= latest.ts;
    };
    // Unknown correlation (including old hubs) must not resurrect historical work.
    ui.task_pool.as_ref().is_some_and(|pool| {
        pool.turns.iter().any(|turn| {
            bubble.job_id.as_deref() == Some(turn.job_id.as_str())
                && turn.submission_id == submission_id
        })
    })
}

pub(super) fn pool_bubble(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .filter(|bubble| {
            bubble.kind == Kind::Copilot
                && visible(bubble, ui)
                && matches!(
                    bubble.phase,
                    Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
                )
                && ui.task_pool.as_ref().is_some_and(|pool| {
                    pool_active(pool)
                        && pool
                            .turns
                            .iter()
                            .any(|turn| bubble.job_id.as_deref() == Some(turn.job_id.as_str()))
                })
        })
        .max_by_key(|bubble| bubble.ts)
}

fn pool_active(pool: &crate::protocol::TaskPool) -> bool {
    if pool.devices.is_empty() {
        pool.slots.iter().any(Option::is_some)
    } else {
        pool.devices
            .iter()
            .flat_map(|device| &device.slots)
            .any(|slot| slot.state.is_some())
    }
}

pub(super) fn pool_line(ui: &UiState, width: u16) -> Line<'static> {
    let cols = width as usize;
    let indent = unicode_width::UnicodeWidthStr::width(paint::PROMPT).saturating_sub(1);
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let submission = submission_status(ui);
    let active = ui.task_pool.as_ref().is_some_and(pool_active);
    let reserve = if submission.is_some() || active {
        14
    } else {
        0
    };
    spans.extend(pool_spans_for_width(
        ui,
        cols.saturating_sub(indent + reserve),
    ));
    if submission.is_some() || active {
        let bubble = pool_bubble(ui);
        spans.push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        spans.push(Span::styled(
            super::transcript::working_line(
                ui,
                submission.unwrap_or_else(|| bubble.map(|b| b.status.as_str()).unwrap_or("")),
            ),
            Style::default().fg(ui.palette.self_corner),
        ));
        if let Some(bubble) =
            bubble.filter(|b| submission.is_none() && !crate::protocol::is_rumi(&b.from))
        {
            spans.push(Span::styled(
                format!(" · {}", bubble.from),
                Style::default().fg(ui.palette.self_corner),
            ));
        }
    }
    Line::from(paint::clip_spans(spans, cols)).left_aligned()
}

pub(super) fn pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    if ui
        .task_pool
        .as_ref()
        .is_some_and(|pool| !pool.devices.is_empty())
    {
        return device_pool_spans(ui);
    }
    legacy_pool_spans(ui)
}

fn pool_spans_for_width(ui: &UiState, _max_width: usize) -> Vec<Span<'static>> {
    pool_spans(ui)
}

fn legacy_pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    let Some(pool) = ui.task_pool.as_ref() else {
        return Vec::new();
    };
    if pool.slots.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let slots = pool.slots.as_slice();
    for (i, slot) in slots.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("/", Style::default().fg(ui.palette.dim)));
        }
        let (symbol, color) = if slot.is_some() {
            ("●", ui.palette.accent)
        } else {
            ("○", ui.palette.dim)
        };
        spans.push(Span::styled(symbol, Style::default().fg(color)));
    }
    spans
}

fn device_pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    fn base_device_name(label: &str) -> &str {
        label.split_once(" 超额").map_or(label, |(base, _)| base)
    }

    let mut spans = Vec::new();
    let Some(pool) = &ui.task_pool else {
        return legacy_pool_spans(ui);
    };

    let mut owners_by_device: HashMap<&str, Vec<&str>> = HashMap::new();
    for seat in &ui.devices {
        if seat.name.is_empty() || seat.device.is_empty() {
            continue;
        }
        let owners = owners_by_device.entry(seat.device.as_str()).or_default();
        if !owners.iter().any(|owner| *owner == seat.name.as_str()) {
            owners.push(seat.name.as_str());
        }
    }
    let mut owner_pick: HashMap<&str, usize> = HashMap::new();
    let mut grouped: BTreeMap<String, (bool, Vec<TaskPoolSlot>)> = BTreeMap::new();
    for device in &pool.devices {
        let label = base_device_name(&device.name);
        let name = owners_by_device.get(label).and_then(|owners| {
            if owners.is_empty() {
                return None;
            }
            let index = owner_pick.entry(label).or_insert(0);
            let picked = owners[*index % owners.len()];
            *index += 1;
            Some(picked.to_string())
        });
        let key = name.unwrap_or_else(|| device.name.clone());
        let entry = grouped.entry(key).or_insert_with(|| (false, Vec::new()));
        entry.0 |= device.online;
        entry.1.extend(device.slots.iter().cloned());
    }
    if grouped.values().all(|(_, slots)| slots.is_empty()) {
        return legacy_pool_spans(ui);
    }

    let mut rendered = 0usize;
    for (name, (online, slots)) in grouped {
        if name.is_empty() && slots.is_empty() {
            continue;
        }
        if rendered > 0 {
            spans.push(Span::raw("  "));
        }
        let name_color = if online {
            ui.palette.self_corner
        } else {
            ui.palette.dim
        };
        spans.push(Span::styled(name, Style::default().fg(name_color)));
        spans.push(Span::raw(" "));
        for slot in slots {
            let (symbol, color) = if slot.state.is_some() {
                (
                    "●",
                    if online {
                        ui.palette.accent
                    } else {
                        ui.palette.dim
                    },
                )
            } else {
                ("○", ui.palette.dim)
            };
            spans.push(Span::styled(symbol, Style::default().fg(color)));
        }
        rendered += 1;
    }
    if spans.is_empty() {
        legacy_pool_spans(ui)
    } else {
        spans
    }
}
