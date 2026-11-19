//! Task progress stays outside the transcript; snapshots remain the source of truth.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use crate::protocol::{now_ms, Phase, Scope, Task};

use super::{paint, tasks, Bubble, Kind, UiState, View};

const PROGRESS_PANEL_ENABLED: bool = false;

#[derive(Default)]
pub(super) struct State {
    pub(super) submission: Option<super::activity::Submission>,
    jobs: std::collections::HashSet<String>,
    pub(super) hits: Vec<(Rect, String)>,
    pending_hit: Option<Rect>,
    selected: Option<String>,
    scroll: usize,
    max_scroll: usize,
}

impl State {
    pub(super) fn clear_frame_marks(&mut self) {
        self.hits.clear();
        self.pending_hit = None;
    }
}

fn visible(task: &Task, ui: &UiState) -> bool {
    match &ui.view {
        View::Room => task.scope == Scope::Room,
        View::Dm(peer) => task.scope == Scope::Dm && task.peer.as_ref() == Some(peer),
    }
}

pub(super) fn managed(ui: &UiState, bubble: &Bubble) -> bool {
    bubble.kind == Kind::Copilot
        && bubble
            .job_id
            .as_deref()
            .is_some_and(|id| managed_job(ui, id))
}

pub(super) fn managed_job(ui: &UiState, id: &str) -> bool {
    ui.progress.jobs.contains(id) || ui.tasks.records().iter().any(|task| task.job_id == id)
}

pub(super) fn sync(ui: &mut UiState) {
    ui.progress
        .jobs
        .extend(ui.tasks.records().iter().map(|task| task.job_id.clone()));
}

pub(super) fn quiet(ui: &UiState, bubble: &Bubble) -> bool {
    managed(ui, bubble)
        && matches!(
            bubble.phase,
            Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace
        )
}

fn current<'a>(ui: &'a UiState, task: &Task) -> Option<&'a Bubble> {
    ui.bubbles.iter().rev().find(|bubble| {
        bubble.kind == Kind::Copilot
            && bubble.job_id.as_deref() == Some(task.job_id.as_str())
            && bubble.scope == task.scope
            && bubble.peer == task.peer
    })
}

fn label(ui: &UiState, task: &Task) -> String {
    match task.status.as_str() {
        "done" | "accepted" => "完成".into(),
        "blocked" => "待决".into(),
        "paused" => "暂停".into(),
        "queued" | "planned" => "排队中".into(),
        "error" | "failed" => "异常".into(),
        _ => {
            let bubble = current(ui, task);
            let status = bubble
                .and_then(|b| b.status.lines().next())
                .unwrap_or("执行中")
                .trim_start_matches("当前：");
            let elapsed = now_ms().saturating_sub(bubble.map_or(task.updated_ms, |b| b.ts)) / 1000;
            format!("{} {elapsed}s", paint::fit(status, 24))
        }
    }
}

pub(super) fn enabled(ui: &UiState) -> bool {
    ui.tasks.page == tasks::Page::Current && ui.tasks.records().iter().any(|task| visible(task, ui))
}

fn status_task(ui: &UiState) -> Option<&Task> {
    let active = super::activity::pool_bubble(ui);
    ui.tasks
        .records()
        .iter()
        .enumerate()
        .filter(|(_, task)| visible(task, ui))
        .max_by_key(|(index, task)| {
            let bubble = current(ui, task);
            (
                active.is_some_and(|bubble| bubble.job_id.as_deref() == Some(task.job_id.as_str())),
                bubble.is_some(),
                bubble.map_or(task.updated_ms, |bubble| bubble.ts),
                std::cmp::Reverse(*index),
            )
        })
        .map(|(_, task)| task)
}

pub(super) fn draw_status(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    ui.progress.clear_frame_marks();
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (line, hits, pending_hit) = status(ui, area);
    ui.progress.hits = hits;
    ui.progress.pending_hit = pending_hit;
    frame.render_widget(Paragraph::new(line), area);
}

fn status(ui: &UiState, area: Rect) -> (Line<'static>, Vec<(Rect, String)>, Option<Rect>) {
    let line = super::activity::pool_line(ui, area.width);
    let mut hits = Vec::new();
    if PROGRESS_PANEL_ENABLED {
        let task = status_task(ui);
        if let Some(task) = task {
            hits.push((
                Rect::new(area.x, area.y, line.width() as u16, 1),
                task.id.clone(),
            ));
        }
    }
    (line, hits, None)
}

pub(super) fn draw_hint(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    if !PROGRESS_PANEL_ENABLED {
        ui.progress.pending_hit = None;
        return;
    }
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line = super::status::hint(ui, area.width as usize);
    if ui.tasks.page == tasks::Page::Current {
        let mut x = area.x;
        for (index, span) in line.spans.iter().enumerate() {
            let width = span.width() as u16;
            let hit_width = line.spans[index..]
                .iter()
                .take(3)
                .map(|span| span.width() as u16)
                .sum();
            match span.content.as_ref() {
                "g" => ui.progress.pending_hit = Some(Rect::new(x, area.y, hit_width, 1)),
                text if text.starts_with("待决 ") && ui.progress.pending_hit.is_none() => {
                    ui.progress.pending_hit = Some(Rect::new(x, area.y, width, 1));
                }
                _ => {}
            }
            x += width;
        }
    }
    frame.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
pub(super) fn status_text(ui: &UiState) -> String {
    status(ui, Rect::new(0, 0, 500, 1)).0.to_string()
}

pub(super) fn open(ui: &UiState) -> bool {
    PROGRESS_PANEL_ENABLED && ui.progress.selected.is_some()
}

pub(super) fn click(ui: &mut UiState, x: u16, y: u16) -> bool {
    if !PROGRESS_PANEL_ENABLED {
        return false;
    }
    if open(ui) {
        return true;
    }
    if ui
        .progress
        .pending_hit
        .is_some_and(|rect| rect.contains((x, y).into()))
    {
        super::term_links::open_pending(ui);
        return true;
    }
    let Some((_, id)) = ui.progress.hits.iter().find(|(rect, id)| {
        rect.contains((x, y).into())
            && ui
                .tasks
                .records()
                .iter()
                .any(|task| task.id == *id && visible(task, ui))
    }) else {
        return false;
    };
    ui.progress.selected = Some(id.clone());
    ui.progress.scroll = 0;
    true
}

#[cfg(test)]
mod tests {
    use super::super::{
        apply_hist, apply_server, frame,
        tests::{frame_text, sample},
    };
    use super::*;
    use crate::protocol::{Hist, ServerMsg};
    use ratatui::{backend::TestBackend, Terminal};

    fn task(id: &str, scope: Scope) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": id, "job_id": id, "scope": scope, "peer": if scope == Scope::Dm { Some("bob") } else { None },
            "from": "alice", "runner": "bob", "title": format!("任务-{id}"),
            "status": "inflight", "result": "", "updated_ms": now_ms()
        })).unwrap()
    }

    fn progress(ui: &mut UiState, id: &str, scope: Scope, phase: Phase, text: &str, history: bool) {
        let event = ServerMsg::Prog {
            job_id: id.into(),
            scope,
            asker: "alice".into(),
            runner: "bob".into(),
            to: Some("bob".into()),
            phase,
            text: text.into(),
            ts: now_ms(),
        };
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
            } = event
            else {
                unreachable!()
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
            apply_server(ui, event);
        }
    }

    fn transcript(ui: &UiState) -> String {
        super::super::transcript::lines(ui, 120)
            .0
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn progress_panel_toggle_keeps_status_line_but_disables_drawer_and_interaction() {
        let mut ui = sample();
        ui.tasks.sync(vec![task("room", Scope::Room)]);
        progress(
            &mut ui,
            "room",
            Scope::Room,
            Phase::Thinking,
            "当前：编译中",
            false,
        );
        super::super::tests::running_pool(&mut ui);
        assert!(enabled(&ui));
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(status_text(&ui).contains("编译中"), "{}", status_text(&ui));
        assert!(ui.progress.hits.is_empty());
        ui.progress.selected = Some("room".into());
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("进展：任务-room"));
        assert!(!open(&ui));
        assert!(!click(&mut ui, 0, 0));
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ));
    }

    #[test]
    fn task_progress_updates_in_place_without_transcript_or_unread_notifications() {
        for history in [false, true] {
            let mut ui = sample();
            ui.bubbles.truncate(1);
            ui.tasks
                .sync(vec![task("room", Scope::Room), task("private", Scope::Dm)]);
            let before = transcript(&ui);
            for scope in [Scope::Room, Scope::Dm] {
                let id = if scope == Scope::Room {
                    "room"
                } else {
                    "private"
                };
                for n in 0..50 {
                    for phase in [
                        Phase::Thinking,
                        Phase::Note,
                        Phase::Streaming,
                        Phase::Replace,
                    ] {
                        progress(
                            &mut ui,
                            id,
                            scope,
                            phase,
                            &format!("当前：测试中 {n}"),
                            history,
                        );
                        assert_eq!(transcript(&ui), before);
                        assert!(ui.unread.is_empty());
                        assert!(ui.toast.is_empty());
                    }
                }
            }
            assert_eq!(ui.bubbles.len(), 3, "one internal buffer per job");
            super::super::tests::running_pool(&mut ui);
            let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
            terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
            let shown = frame_text(&terminal);
            assert!(shown.contains("测试中 49"), "{shown}");
            assert!(!shown.contains("任务-private"), "{shown}");
            assert_eq!(transcript(&ui), before);
        }
    }

    #[test]
    fn pending_questions_keep_notices_while_progress_stays_in_footer() {
        use super::super::{handle_key, term_links, InputHist};
        use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};

        let mut ui = sample();
        ui.bubbles.truncate(1);
        let mut records = vec![task("old", Scope::Room), task("latest", Scope::Room)];
        ui.tasks.sync(records.clone());
        for (id, status, ts) in [("old", "旧过程", 1), ("latest", "最新过程", 2)] {
            progress(&mut ui, id, Scope::Room, Phase::Thinking, status, false);
            ui.bubbles.last_mut().unwrap().ts = ts;
        }
        super::super::tests::running_pool(&mut ui);
        ui.input = "保留草稿".into();
        let before = transcript(&ui);
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        let mut row = None;
        for count in [0, 5, 12] {
            records.truncate(2);
            records.extend((0..count).map(|i| {
                term_links::sample_task(
                    &format!("pending-{i}"),
                    "alice",
                    term_links::sample_question(),
                )
            }));
            let pool = ui.task_pool.clone();
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: records.clone(),
                    pool,
                },
            );
            let with_questions = transcript(&ui);
            assert!(with_questions.starts_with(&before));
            assert_eq!(with_questions.matches("? 选择改造范围").count(), count);
            terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
            let shown = frame_text(&terminal);
            let y = ui.transcript_origin.1 + ui.transcript_size.1 + 1;
            assert_eq!(*row.get_or_insert(y), y);
            let line = shown.lines().nth(y as usize).unwrap();
            assert!(line.contains("●/○") && line.contains("最新过程"), "{shown}");
            assert!(!line.contains("g 待决"), "{shown}");
            assert!(
                if count == 0 {
                    !shown.lines().last().unwrap().contains("g 待决")
                } else {
                    shown
                        .lines()
                        .last()
                        .unwrap()
                        .contains(&format!("待决 {count}"))
                },
                "{shown}"
            );
            assert_eq!(
                shown
                    .matches(super::super::transcript::SPIN[ui.spin])
                    .count(),
                1
            );
            for absent in ["当前待决", "要你选", "拆分模块", "旧过程"] {
                assert!(!shown.contains(absent), "{shown}");
            }
            assert!(ui
                .progress
                .hits
                .iter()
                .all(|(rect, _)| rect.y == y || rect.y == 24));
            assert!(ui.progress.hits.is_empty());
            assert!(ui.progress.pending_hit.is_none());
            assert_eq!(transcript(&ui), with_questions);
        }

        ui.input.clear();
        assert!(!term_links::key(
            &mut ui,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            None,
        ));
        ui.input = "保留草稿".into();
        let mut hist = InputHist::default();
        handle_key(
            &mut ui,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: 24,
                modifiers: KeyModifiers::NONE,
            }),
            &mut hist,
            None,
            &mut None,
        );
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("待决清单"));
        assert_eq!(ui.input, "保留草稿");
        term_links::open_pending(&mut ui);
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(frame_text(&terminal).contains("待决清单"));
        term_links::key(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
        );
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(!click(&mut ui, 0, row.unwrap()));
        assert!(ui.progress.selected.is_none());
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("进展：任务-latest"));
        key(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        ui.input.clear();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ));
        assert!(!open(&ui));
    }

    #[test]
    fn status_click_stays_inert_while_live_status_updates() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks
            .sync(vec![task("a", Scope::Room), task("b", Scope::Room)]);
        progress(
            &mut ui,
            "a",
            Scope::Room,
            Phase::Thinking,
            "当前：编译中",
            false,
        );
        super::super::tests::running_pool(&mut ui);
        let mut terminal = Terminal::new(TestBackend::new(120, 27)).unwrap();
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        let y = ui.transcript_origin.1 + ui.transcript_size.1 + 1;
        assert!(ui.progress.hits.is_empty());
        assert!(!click(&mut ui, 119, y));
        assert!(!open(&ui));
        assert!(!click(&mut ui, 0, y));
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        let shown = frame_text(&terminal);
        assert!(!shown.contains("进展：任务-a"), "{shown}");
        assert!(shown.contains("编译中"), "{shown}");
        let before = transcript(&ui);
        progress(
            &mut ui,
            "a",
            Scope::Room,
            Phase::Note,
            "当前：测试中",
            false,
        );
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(frame_text(&terminal).contains("测试中"));
        assert_eq!(transcript(&ui), before);
        key(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!open(&ui));
    }

    #[test]
    fn disabled_drawer_does_not_consume_navigation_or_change_composer() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks.sync(vec![
            task("a", Scope::Room),
            task("b", Scope::Room),
            task("private", Scope::Dm),
        ]);
        ui.input = "p is ordinary input".into();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ));
        ui.input.clear();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ));
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(ui.progress.hits.is_empty());
        assert!(!click(&mut ui, 0, 0));
        ui.progress.selected = Some("b".into());
        ui.input = "保留输入".into();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
        ));
        assert_eq!(ui.progress.selected.as_deref(), Some("b"));
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ));
        assert_eq!(ui.input, "保留输入");
        key(&mut ui, KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(ui.progress.selected.as_deref(), Some("b"));
        key(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!open(&ui));
        assert_eq!(ui.input, "保留输入");
    }

    #[test]
    fn disabled_drawer_stays_hidden_after_task_removal_or_scope_change() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks
            .sync(vec![task("room", Scope::Room), task("private", Scope::Dm)]);
        progress(
            &mut ui,
            "room",
            Scope::Room,
            Phase::Replace,
            &"内部细节\n".repeat(40),
            false,
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(ui.progress.hits.is_empty());
        ui.progress.selected = Some("room".into());
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert_eq!(ui.progress.max_scroll, 0);
        for _ in 0..100 {
            assert!(!key(
                &mut ui,
                KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)
            ));
        }
        assert_eq!(ui.progress.scroll, ui.progress.max_scroll);
        ui.view = View::Dm("bob".into());
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        let shown = frame_text(&terminal);
        assert!(!shown.contains("内部细节"), "{shown}");
        assert!(!shown.contains("任务已不可见"));
        key(&mut ui, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(ui.progress.selected.as_deref(), Some("room"));
        ui.tasks.sync(Vec::new());
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("任务已不可见"));
        key(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!open(&ui));
    }

    #[test]
    fn final_delivery_errors_and_ordinary_answers_remain_in_chat() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks.sync(vec![task("managed", Scope::Room)]);
        for (id, phase, text) in [
            ("managed", Phase::Thinking, "当前：内部过程"),
            ("ordinary", Phase::Streaming, "普通问答"),
            ("ordinary", Phase::Done, ""),
            ("managed", Phase::Done, "最终交付"),
        ] {
            progress(&mut ui, id, Scope::Room, phase, text, false);
        }
        let shown = transcript(&ui);
        assert!(
            shown.contains("普通问答") && shown.contains("最终交付"),
            "{shown}"
        );
        assert!(!shown.contains("内部过程"), "{shown}");
        progress(
            &mut ui,
            "managed",
            Scope::Room,
            Phase::Error,
            "异常说明",
            false,
        );
        assert!(transcript(&ui).contains("异常说明"));
    }

    #[test]
    fn status_geometry_and_hits_stay_stable_and_clamped_on_narrow_screens() {
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks.sync(vec![
            task("中文标题", Scope::Room),
            task("second", Scope::Room),
        ]);
        for (width, height) in [(120, 25), (30, 12), (8, 8), (1, 1), (0, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut geometry = None;
            for status in ["当前：测试中", "当前：较长工具名称 12345s"] {
                progress(
                    &mut ui,
                    "中文标题",
                    Scope::Room,
                    Phase::Thinking,
                    status,
                    false,
                );
                terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
                let rects: Vec<_> = ui.progress.hits.iter().map(|(rect, _)| *rect).collect();
                for rect in &rects {
                    assert!(rect.x + rect.width <= width);
                    assert!(rect.y < height);
                }
                assert_eq!(geometry.get_or_insert(rects.clone()), &rects);
            }
            if let Some(rect) = ui.progress.hits.first().map(|(rect, _)| *rect) {
                assert!(click(&mut ui, rect.x, rect.y));
                terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
                key(&mut ui, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
        }
    }

    #[test]
    fn snapshot_replacement_and_removal_do_not_resurrect_old_task_progress() {
        let mut ui = sample();
        ui.bubbles.clear();
        let mut record = task("chain", Scope::Room);
        for job in ["first", "next"] {
            record.job_id = job.into();
            apply_server(
                &mut ui,
                ServerMsg::Tasks {
                    tasks: vec![record.clone()],
                    pool: None,
                },
            );
            progress(
                &mut ui,
                job,
                Scope::Room,
                Phase::Thinking,
                "当前：内部过程",
                false,
            );
            assert!(!transcript(&ui).contains("内部过程"));
        }
        apply_server(
            &mut ui,
            ServerMsg::Tasks {
                tasks: Vec::new(),
                pool: None,
            },
        );
        assert!(!transcript(&ui).contains("内部过程"));
    }

    #[test]
    fn disabled_drawer_does_not_capture_mouse_paste_or_enter() {
        use super::super::{handle_key, input, InputHist};
        use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
        let mut ui = sample();
        ui.bubbles.clear();
        ui.tasks.sync(vec![task("managed", Scope::Room)]);
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
        assert!(ui.progress.hits.is_empty());
        ui.progress.selected = Some("managed".into());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut hist = InputHist::default();
        handle_key(
            &mut ui,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(!open(&ui));
        ui.input = "保留输入".into();
        ui.cursor = ui.input.chars().count();
        handle_key(
            &mut ui,
            Event::Paste("粘贴".into()),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        input::apply_paste(
            &mut ui,
            Ok(super::super::clipboard::Content::Text("剪贴板".into())),
        );
        assert_eq!(ui.input, "保留输入粘贴剪贴板");
        handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            crate::protocol::ClientMsg::Say { text, .. } if text == "保留输入粘贴剪贴板"
        ));
        assert!(ui.input.is_empty());
        handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(!open(&ui));
    }
}

pub(super) fn key(ui: &mut UiState, key: KeyEvent) -> bool {
    if !PROGRESS_PANEL_ENABLED {
        return false;
    }
    if open(ui) {
        match key.code {
            KeyCode::Esc => ui.progress.selected = None,
            KeyCode::Up => ui.progress.scroll = ui.progress.scroll.saturating_sub(1),
            KeyCode::Down => {
                ui.progress.scroll = (ui.progress.scroll + 1).min(ui.progress.max_scroll)
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                let ids: Vec<_> = ui
                    .tasks
                    .records()
                    .iter()
                    .filter(|task| visible(task, ui))
                    .map(|task| task.id.clone())
                    .collect();
                if !ids.is_empty() {
                    let at = ids
                        .iter()
                        .position(|id| Some(id) == ui.progress.selected.as_ref())
                        .unwrap_or(0);
                    let back = matches!(key.code, KeyCode::BackTab | KeyCode::Left)
                        || key.modifiers.contains(KeyModifiers::SHIFT);
                    let at = if back {
                        (at + ids.len() - 1) % ids.len()
                    } else {
                        (at + 1) % ids.len()
                    };
                    ui.progress.selected = Some(ids[at].clone());
                    ui.progress.scroll = 0;
                }
            }
            _ => {}
        }
        return true;
    }
    false
}

pub(super) fn draw_drawer(frame: &mut Frame, ui: &mut UiState) {
    if !PROGRESS_PANEL_ENABLED {
        return;
    }
    let Some(id) = ui.progress.selected.as_deref() else {
        return;
    };
    let task = ui
        .tasks
        .records()
        .iter()
        .find(|task| task.id == id && visible(task, ui));
    let mut rows = Vec::new();
    let area = frame.area();
    let height = (area.height / 3).max(1).min(area.height);
    let drawer = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        area.width,
        height,
    );
    let title = task.map_or_else(
        || "任务已不可见".into(),
        |task| format!("{} · {}", task.title, label(ui, task)),
    );
    let header = Line::from(Span::styled(
        paint::fit(&format!("进展：{title}"), area.width as usize),
        Style::default()
            .fg(ui.palette.accent)
            .add_modifier(Modifier::BOLD),
    ));
    if let Some(task) = task {
        let mut contents = Vec::new();
        if let Some(bubble) = current(ui, task) {
            if !bubble.status.is_empty()
                && !task
                    .steps
                    .iter()
                    .any(|step| step.status == crate::protocol::StepStatus::Running)
            {
                contents.push((bubble.status.clone(), ui.palette.summary, false));
            }
            if !bubble.text.is_empty() {
                contents.push((bubble.text.clone(), ui.palette.self_corner, false));
            }
        }
        for step in &task.steps {
            contents.push((
                format!(
                    "{}. {}{}",
                    step.n,
                    step.title,
                    crate::jobs::step_summary::outcome(step.status)
                ),
                ui.palette.dim,
                true,
            ));
            let summary = crate::jobs::step_summary::with_progress(
                &step.summary,
                current(ui, task)
                    .filter(|_| step.status == crate::protocol::StepStatus::Running)
                    .map(|bubble| bubble.status.as_str()),
                step.status,
            );
            for line in summary.lines() {
                if matches!(line.trim(), "过" | "失败") {
                    continue;
                }
                let action = crate::jobs::step_summary::is_action(line);
                contents.push((
                    line.to_string(),
                    if action {
                        ui.palette.dim
                    } else {
                        ui.palette.summary
                    },
                    action,
                ));
            }
        }
        if !task.result.is_empty() && !contents.iter().any(|(text, _, _)| text == &task.result) {
            contents.push((task.result.clone(), ui.palette.self_corner, false));
        }
        for (text, color, single_line) in contents {
            for line in text.lines() {
                let line = if single_line {
                    crate::jobs::step_summary::elide(line, area.width as usize)
                } else {
                    line.to_string()
                };
                rows.extend(
                    paint::wrap_spans(
                        vec![Span::styled(line, Style::default().fg(color))],
                        area.width as usize,
                    )
                    .into_iter()
                    .map(Line::from),
                );
            }
        }
    }
    let body_height = height.saturating_sub(2) as usize;
    ui.progress.max_scroll = rows.len().saturating_sub(body_height);
    ui.progress.scroll = ui.progress.scroll.min(ui.progress.max_scroll);
    frame.render_widget(Clear, drawer);
    let mut lines = vec![header];
    lines.extend(rows.into_iter().skip(ui.progress.scroll).take(body_height));
    frame.render_widget(Paragraph::new(lines), drawer);
    if height >= 2 {
        frame.render_widget(
            Paragraph::new(super::status::shortcuts(
                ui,
                area.width as usize,
                &[],
                &[("tab", "切换"), ("↑↓", "滚动"), ("esc", "关闭")],
            )),
            Rect::new(drawer.x, drawer.bottom() - 1, drawer.width, 1),
        );
    }
}
