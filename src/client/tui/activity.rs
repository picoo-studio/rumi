use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::protocol::{Phase, BACKGROUND_SLOTS};

use super::{paint, visible, Bubble, Kind, UiState};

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
    use crate::client::tui::tests::{frame_text, sample};
    use crate::client::tui::{apply_server, frame, View};
    use crate::protocol::{now_ms, ExecutionState, LiveTurn, Scope, ServerMsg, TaskPool};
    use ratatui::{backend::TestBackend, Terminal};
    use unicode_width::UnicodeWidthStr;

    fn snapshot(ui: &mut UiState, ids: &[(&str, &str)]) {
        apply_server(
            ui,
            ServerMsg::Tasks {
                tasks: Vec::new(),
                pool: Some(TaskPool {
                    slots: [Some(ExecutionState::Running), None, None],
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

    #[test]
    fn latest_dialogue_hides_old_process_but_keeps_history_and_late_results() {
        let mut ui = sample();
        ui.bubbles[0].job_id = Some("old-request".into());
        ui.bubbles[1].status = "旧任务过程".into();
        snapshot(&mut ui, &[("j", "old-request"), ("new-job", "new-request")]);
        assert!(text(&ui).contains("旧任务过程"));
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
            shown.contains("最新过程") && shown.contains("最新问题"),
            "{shown}"
        );
        assert!(
            shown.contains("登录态用什么存"),
            "normal history disappeared"
        );
        assert!(!shown.contains("旧任务过程"), "{shown}");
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
        private.peer = Some("bob".into());
        private.ts += 100;
        ui.bubbles.push(private);
        assert!(text(&ui).contains("正在思考中"));
        ui.view = View::Dm("bob".into());
        assert!(!text(&ui).contains("正在思考中"));
        ui.view = View::Room;
        // An older request arriving later must not take over the current process.
        let mut older = ui.bubbles[0].clone();
        older.job_id = Some("older".into());
        older.ts -= 100;
        ui.bubbles.push(older);
        assert!(text(&ui).contains("正在思考中"));
        snapshot(&mut ui, &[("continued", "older")]);
        assert!(!text(&ui).contains("正在思考中"));
    }

    #[test]
    fn pool_circles_keep_fixed_width_for_unknown_idle_execution_wait_and_queue() {
        let mut ui = sample();
        assert_eq!(pool_line(&ui, 80).to_string(), " ○/○/○");
        snapshot(&mut ui, &[]);
        let pool = ui.task_pool.as_mut().unwrap();
        pool.slots = [
            Some(ExecutionState::Running),
            Some(ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: now_ms().saturating_sub(12_000),
            }),
            None,
        ];
        pool.queued = 7;
        let line = pool_line(&ui, 80).to_string();
        assert_eq!(line, " ●/●/○");
        assert!(!line.contains("后台"), "{line}");
        for width in 0..30 {
            let row = pool_line(&ui, width);
            assert_eq!(row.alignment, Some(ratatui::layout::Alignment::Left));
            let line = row.to_string();
            assert!(UnicodeWidthStr::width(line.as_str()) <= width as usize);
            assert!(!line.contains("后台"), "{line}");
            if width >= 6 {
                assert!(
                    line.starts_with(" ●/●/○"),
                    "lost slots at width {width}: {line}"
                );
            }
        }
        ui.task_pool.as_mut().unwrap().slots = [None, None, None];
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
                    pool.slots = [first.clone(), second.clone(), third.clone()];
                    pool.queued = usize::MAX;
                    let line = pool_line(&ui, 80).to_string();
                    assert_eq!(line.width(), 6, "{line}");
                    assert_eq!(line.chars().count(), 6, "{line}");
                    assert!(line.chars().all(|c| matches!(c, ' ' | '/' | '○' | '●')));
                }
            }
        }
        let pool = ui.task_pool.as_mut().unwrap();
        pool.slots = [Some(ExecutionState::Running), None, None];
        let running = pool_line(&ui, 80);
        ui.task_pool.as_mut().unwrap().slots[0] = Some(ExecutionState::ToolWait {
            tool: "view".into(),
            started_ms: 0,
        });
        assert_eq!(
            pool_line(&ui, 80),
            running,
            "waiting must not animate the circle"
        );
    }

    #[test]
    fn progress_stays_with_live_bubble_while_pool_geometry_is_constant() {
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
                    pool.slots = [state, None, None];
                    pool.queued = spin * 100;
                    term.draw(|f| frame::draw(f, &mut ui)).unwrap();
                    let output = frame_text(&term);
                    let rows: Vec<_> = output.lines().collect();
                    let symbol = pool_line(&ui, width).to_string();
                    let y = rows
                        .iter()
                        .position(|row| row.starts_with(&symbol))
                        .unwrap();
                    assert_eq!(rows[y].trim_end(), symbol);
                    assert_eq!(y + 1, ui.transcript_origin.1 as usize);
                    let current = (1, y, symbol.width(), 1);
                    assert_eq!(*geometry.get_or_insert(current), current);
                    let progress_y = rows.iter().position(|row| row.contains(status)).unwrap();
                    assert!(progress_y > y, "{output}");
                    assert!(
                        rows[progress_y].contains(super::super::transcript::SPIN[spin]),
                        "{output}"
                    );
                    assert_eq!(output.matches(status).count(), 1, "{output}");
                }
            }
        }
    }

    #[test]
    fn pool_aligns_with_names_and_only_its_row_changes_with_execution_state() {
        let mut ui = sample();
        ui.bubbles.truncate(1);
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        term.draw(|f| frame::draw(f, &mut ui)).unwrap();
        let baseline = term.backend().buffer().clone();
        let y = ui.transcript_origin.1 - 1;
        let name_x = ui
            .name_marks
            .iter()
            .find(|mark| mark.name == "bob")
            .unwrap()
            .x;
        assert_eq!(y, 2, "circle must stay at the top below the page tabs");
        assert_eq!(baseline[(name_x, y)].symbol(), "○");
        let geometry = (ui.transcript_origin, ui.transcript_size);
        for state in [
            None,
            Some(ExecutionState::Running),
            Some(ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: 0,
            }),
        ] {
            ui.task_pool = Some(TaskPool {
                slots: [state.clone(), None, None],
                queued: 123,
                turns: Vec::new(),
            });
            for spin in 0..super::super::transcript::SPIN.len() {
                ui.spin = spin;
                term.draw(|f| frame::draw(f, &mut ui)).unwrap();
                let buffer = term.backend().buffer();
                assert_eq!((ui.transcript_origin, ui.transcript_size), geometry);
                assert_eq!(
                    buffer[(name_x, y)].symbol(),
                    if state.is_some() { "●" } else { "○" }
                );
                assert!(!super::super::frame::in_transcript(&ui, name_x, y));
                for row in 0..18 {
                    if row != y {
                        for col in 0..72 {
                            assert_eq!(buffer[(col, row)], baseline[(col, row)]);
                        }
                    }
                }
            }
        }
        for input in ["@", "多行\n输入\n保持顶部位置", ""] {
            ui.input = input.into();
            ui.cursor = input.len();
            term.draw(|f| frame::draw(f, &mut ui)).unwrap();
            assert_eq!(term.backend().buffer()[(name_x, y)].symbol(), "●");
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
        .expect("chat/pool snapshot did not converge");
    }

    #[tokio::test]
    async fn tcp_dialogue_switch_keeps_old_job_running_and_releases_slots_on_completion() {
        use crate::protocol::ClientMsg;
        use rumi_core::client::{Client, Join};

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
        for (client, runner, request, status) in [
            (&mut a, "worker-a", "request-a", "旧任务过程"),
            (&mut b, "worker-b", "request-b", "最新任务过程"),
        ] {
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
            pump(&mut room, &mut ui, |ui| text(ui).contains(status)).await;
            jobs.push(id);
        }
        let pool = ui.task_pool.as_ref().unwrap();
        assert_eq!(pool.slots.iter().flatten().count(), 2);
        assert!(pool.turns.iter().any(|turn| turn.job_id == jobs[0]));
        assert!(!text(&ui).contains("旧任务过程"));
        a.send(progress(&jobs[0], Phase::Thinking, "旧任务仍在跑"))
            .await
            .unwrap();
        b.send(progress(&jobs[1], Phase::Thinking, "最新任务继续"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| text(ui).contains("最新任务继续")).await;
        assert!(!text(&ui).contains("旧任务仍在跑"));
        a.send(progress(&jobs[0], Phase::Done, "旧任务终稿"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| {
            text(ui).contains("旧任务终稿")
                && ui
                    .task_pool
                    .as_ref()
                    .unwrap()
                    .slots
                    .iter()
                    .flatten()
                    .count()
                    == 1
        })
        .await;
        b.send(progress(&jobs[1], Phase::Done, "最新任务终稿"))
            .await
            .unwrap();
        pump(&mut room, &mut ui, |ui| {
            text(ui).contains("最新任务终稿")
                && ui
                    .task_pool
                    .as_ref()
                    .unwrap()
                    .slots
                    .iter()
                    .all(Option::is_none)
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
        ui.task_pool.as_mut().unwrap().slots = [
            Some(ExecutionState::Running),
            Some(ExecutionState::Running),
            None,
        ];
        let mut history = ui.bubbles[0].clone();
        history.ts -= 1;
        history.text = "正常历史\n".repeat(40);
        ui.bubbles.push(history);
        for (width, height) in [(80, 18), (20, 9), (8, 8), (3, 6), (0, 0)] {
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|f| frame::draw(f, &mut ui)).unwrap();
            if width >= 8 {
                let output = frame_text(&term);
                assert!(output.contains("●/●/○"), "{width}x{height}: {output}");
                let circle_y = output
                    .lines()
                    .position(|row| row.contains("●/●/○"))
                    .unwrap();
                assert_eq!(circle_y + 1, ui.transcript_origin.1 as usize);
                let buffer = term.backend().buffer();
                let right = ui.transcript_origin.0 + ui.transcript_size.0;
                let row = (ui.transcript_origin.0..right)
                    .map(|x| buffer[(x, circle_y as u16)].symbol())
                    .collect::<String>();
                assert!(
                    row.starts_with(" ●/●/○"),
                    "pool is not left aligned: {row:?}"
                );
                assert!(row.trim_end().width() <= ui.transcript_size.0 as usize);
                assert!(buffer[(right, circle_y as u16)].symbol().trim().is_empty());
                assert!(!row.contains("后台"));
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

pub(super) fn pool_line(ui: &UiState, width: u16) -> Line<'static> {
    let cols = width as usize;
    let indent = unicode_width::UnicodeWidthStr::width(super::paint::PROMPT).saturating_sub(1);
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    for i in 0..BACKGROUND_SLOTS {
        if i > 0 {
            spans.push(Span::styled("/", Style::default().fg(ui.palette.dim)));
        }
        let (symbol, color) = if ui
            .task_pool
            .as_ref()
            .is_some_and(|pool| pool.slots[i].is_some())
        {
            ("●", ui.palette.accent)
        } else {
            ("○", ui.palette.dim)
        };
        spans.push(Span::styled(symbol, Style::default().fg(color)));
    }
    Line::from(paint::clip_spans(spans, cols)).left_aligned()
}
