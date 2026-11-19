//! Shared fixtures for responsibility-owned TUI tests.
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use unicode_width::UnicodeWidthStr;

pub(super) fn isolated_routing_test(name: &str) -> bool {
    if std::env::var("RUMI_TEST_AIDE_ROUTING").as_deref() == Ok(name) {
        return true;
    }
    // DATA is a process-wide OnceLock; the two capability fixtures must not share it.
    let dir = crate::test_util::scratch();
    let path = dir.join("routing.log");
    let output = std::fs::File::create(&path).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("client::tui::aide_tests::{name}"),
            "--nocapture",
        ])
        .env("RUMI_TEST_AIDE_ROUTING", name)
        .stdout(output.try_clone().unwrap())
        .stderr(output)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let report = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
    let status = status.unwrap_or_else(|| panic!("isolated AIDE routing test timed out: {name}"));
    assert!(status.success(), "{name}: {report}");
    false
}

#[test]
fn build_version_title_renders_on_every_page_without_moving_tabs() {
    let commit = env!("RUMI_BUILD_COMMIT");
    assert_eq!(commit.len(), 7);
    assert!(commit.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let expected = format!("Rumi v{}.{}", env!("CARGO_PKG_VERSION"), commit);
    for page in [tasks::Page::Current, tasks::Page::Tasks, tasks::Page::Cron] {
        for width in [24, 80, 120] {
            let mut ui = sample();
            tasks::set_page(&mut ui, page);
            let mut terminal = ratatui::Terminal::new(TestBackend::new(width, 20)).unwrap();
            terminal.draw(|frame| frame::draw(frame, &mut ui)).unwrap();
            let buffer = terminal.backend().buffer();
            let header: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
            assert!(header.starts_with(" Current   Tasks   Cron "), "{header}");
            if width >= 80 {
                assert!(header.ends_with(&expected), "{header}");
            }
        }
    }
    println!("{expected}");
}

#[test]
fn legacy_iteration_blocked_list_space_sends_resume() {
    for total in [None, Some(4)] {
        let progress = crate::protocol::TaskIteration {
            current: 4,
            total,
            budget: 4,
        };
        let task: crate::protocol::Task = serde_json::from_value(serde_json::json!({
            "id": "legacy-blocked", "job_id": "legacy-blocked",
            "scope": "room", "peer": null, "from": "alice", "runner": "worker",
            "title": "原目标", "status": "blocked",
            "result": "已到迭代上限（4），不再自动继续。",
            "updated_ms": 1, "iteration": progress
        }))
        .unwrap();
        let mut ui = sample();
        ui.tasks.sync(vec![task]);
        tasks::set_page(&mut ui, tasks::Page::Tasks);
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal.draw(|frame| frame::draw(frame, &mut ui)).unwrap();
        assert_eq!(
            task_view::actions("blocked"),
            vec![(crate::protocol::TaskAction::Resume, "继续 ␣")]
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut hist = input::InputHist::default();
        handle_key(
            &mut ui,
            crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(matches!(rx.try_recv().unwrap(),
            ClientMsg::TaskControl { id, action: crate::protocol::TaskAction::Resume, from: None }
            if id == "legacy-blocked"));
    }
}

pub(super) fn image() -> Image {
    Image {
        data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
        mime_type: "image/png".into(),
    }
}

pub(in crate::client) fn job(text: &str) -> JobReq {
    JobReq {
        job_id: text.into(),
        runner: "worker".into(),
        scope: Scope::Room,
        asker: "ada".into(),
        to: None,
        text: text.into(),
        mcp_config: None,
        images: Vec::new(),
        transcript: Vec::new(),
        edit: false,
        rumi: false,
        review: false,
        reissue: false,
        voice: String::new(),
        prior: String::new(),
        duty: String::new(),
        chat: false,
        task: false,
        foreground: false,
        context_state: None,
    }
}

pub(super) fn sample() -> UiState {
    UiState {
        name: "alice".into(),
        session: format!("tui-{}-{}", std::process::id(), crate::protocol::nid()),
        peers: vec!["alice".into(), "bob".into()],
        devices: Vec::new(),
        agents: Vec::new(),
        mounts: Vec::new(),
        backends: Vec::new(),
        places: HashMap::new(),
        drop_voice: None,
        rewarm: None,
        view: View::Room,
        bubbles: vec![
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "bob".into(),
                text: "登录态用什么存".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
            Bubble {
                job_id: Some("j".into()),
                scope: Scope::Room,
                peer: None,
                kind: Kind::Copilot,
                from: "bob".into(),
                text: String::new(),
                status: "正在思考中".into(),
                phase: Phase::Thinking,
                ts: 1_700_000_000_000,
            },
        ],
        input: String::new(),
        task_pool: None,
        images: Vec::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        pending_send: VecDeque::new(),
        accept_dm: true,
        allow_tools: false,
        queued: 0,
        spin: 1,
        unread: HashSet::new(),
        login: String::new(),
        host_name: "mbp".into(),
        linked_device_count: 0,
        busy: false,
        want_join: None,
        view_h: 10,
        comp_i: 0,
        comp_key: String::new(),
        stop_queued: false,
        stop_side: false,
        want_restart: false,
        want_reload: false,
        want_update: false,
        want_reconnect: false,
        palette: Palette::vivid(),
        selectable_lines: Vec::new(),
        transcript_origin: (0, 0),
        transcript_size: (0, 0),
        selection_anchor: None,
        selection_end: None,
        ask_marks: Vec::new(),
        reply_marks: Vec::new(),
        name_marks: Vec::new(),
        tasks: tasks::State::default(),
        term_links: term_links::State::default(),
        progress: super::progress::State::default(),
    }
}

pub(super) fn running_pool(ui: &mut UiState) {
    ui.task_pool = Some(crate::protocol::TaskPool {
        slots: vec![Some(crate::protocol::ExecutionState::Running), None, None],
        devices: Vec::new(),
        queued: 0,
        turns: ui
            .bubbles
            .iter()
            .filter(|b| matches!(b.phase, Phase::Thinking | Phase::Streaming))
            .filter_map(|b| {
                b.job_id.as_ref().map(|id| crate::protocol::LiveTurn {
                    job_id: id.clone(),
                    submission_id: id.clone(),
                })
            })
            .collect(),
    });
}

pub(super) fn assert_static_transcript(ui: &UiState) {
    let rows = transcript::lines(ui, 100).0;
    for row in rows {
        let text = row.to_string();
        assert!(
            transcript::SPIN.iter().all(|spin| !text.contains(spin)),
            "{text}"
        );
        for bubble in &ui.bubbles {
            if matches!(bubble.phase, Phase::Thinking | Phase::Streaming)
                && !bubble.status.is_empty()
            {
                assert!(!text.contains(&bubble.status), "{text}");
            }
        }
    }
}

pub(super) fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())
}

pub(super) fn tab() -> KeyEvent {
    KeyEvent::new(KeyCode::Tab, KeyModifiers::empty())
}

pub(super) fn complete() -> KeyEvent {
    KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)
}

pub(super) fn press(ui: &mut UiState, key: KeyEvent) -> bool {
    let mut hist = Vec::new();
    let mut pos = None;
    let mut inflight = None;
    room_key(ui, key, &mut hist, &mut pos, None, &mut inflight)
}

pub(super) fn frame_text(term: &Terminal<TestBackend>) -> String {
    let mut text = String::new();
    let buf = term.backend().buffer();
    for y in 0..buf.area.height {
        let mut x = 0;
        while x < buf.area.width {
            let cell = &buf[(x, y)];
            text.push_str(cell.symbol());
            x += UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
        }
        text.push('\n');
    }
    text
}

pub(super) fn cell_x(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
    let buf = term.backend().buffer();
    let chars: Vec<char> = needle.chars().collect();
    if chars.is_empty() {
        return None;
    }
    for y in 0..buf.area.height {
        let mut x = 0u16;
        while x + chars.len() as u16 <= buf.area.width {
            let ok = chars
                .iter()
                .enumerate()
                .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
            if ok {
                return Some(x);
            }
            x += 1;
        }
    }
    None
}

pub(super) fn cell_y(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
    let buf = term.backend().buffer();
    let chars: Vec<char> = needle.chars().collect();
    if chars.is_empty() {
        return None;
    }
    for y in 0..buf.area.height {
        let mut x = 0u16;
        while x + chars.len() as u16 <= buf.area.width {
            let ok = chars
                .iter()
                .enumerate()
                .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
            if ok {
                return Some(y);
            }
            x += 1;
        }
    }
    None
}

pub(super) fn give_duty(name: &str) {
    if let Some(dir) = crate::data_dir() {
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join(format!("{name}.md")), "测试职责").unwrap();
    }
}

pub(super) fn cell_at(term: &Terminal<TestBackend>, needle: &str) -> Option<(u16, u16)> {
    let buf = term.backend().buffer();
    let chars: Vec<char> = needle.chars().collect();
    if chars.is_empty() {
        return None;
    }
    for y in 0..buf.area.height {
        let mut x = 0u16;
        while x + chars.len() as u16 <= buf.area.width {
            let ok = chars
                .iter()
                .enumerate()
                .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
            if ok {
                return Some((x, y));
            }
            x += 1;
        }
    }
    None
}

pub(super) fn fg_at(term: &Terminal<TestBackend>, x: u16, y: u16) -> Option<Color> {
    term.backend().buffer()[(x, y)].style().fg
}

pub(super) fn first_glyph(term: &Terminal<TestBackend>, y: u16) -> Option<u16> {
    let buf = term.backend().buffer();
    (0..buf.area.width).find(|&x| buf[(x, y)].symbol() != " ")
}

pub(super) fn hint_text(ui: &UiState) -> String {
    super::status::hint(ui, 48)
        .spans
        .iter()
        .map(|s| s.content.to_string())
        .collect()
}
