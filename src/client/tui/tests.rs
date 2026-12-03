//! Shared fixtures for responsibility-owned TUI tests.
use super::*;

pub(super) fn sample() -> UiState {
    UiState {
        name: "alice".into(),
        session: format!("tui-{}-{}", std::process::id(), rumi_core::protocol::nid()),
        peers: vec!["alice".into(), "bob".into()],
        devices: Vec::new(),
        agents: Vec::new(),
        backends: Vec::new(),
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
                kind: Kind::Llm,
                from: "bob".into(),
                text: String::new(),
                status: "正在思考中".into(),
                phase: Phase::Thinking,
                ts: 1_700_000_000_000,
            },
        ],
        input: String::new(),
        manual_continue_task_id: None,
        task_pool: None,
        images: Vec::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        conn_error: None,
        pending_send: VecDeque::new(),
        accept_dm: true,
        allow_tools: false,
        queued: 0,
        queued_items: Vec::new(),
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
        dictionary: super::dictionary::Dictionary::default(),
        tasks: tasks::State::default(),
        term_links: term_links::State::default(),
        progress: super::progress::State::default(),
        transcript_cache: super::transcript::Cache::default(),
    }
}

/// SSH 断线时面板是空的，但用户要能看到「为什么空」：任务与定时由 hub 推，
/// 笔记读本地盘。以前一律写“暂无任务”，看起来像数据被删了。
#[test]
fn empty_pages_and_status_bar_name_the_hub_failure() {
    let mut ui = sample();
    ui.toast.clear();
    assert_eq!(super::tasks::empty_hint(&ui, "暂无任务"), "暂无任务");
    assert_eq!(
        super::tasks::empty_detail(&ui, "暂无定时任务"),
        "暂无定时任务"
    );
    let bar = super::status::hint(&ui, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(!bar.contains("未连上 hub"), "connected bar: {bar}");

    ui.conn_error = Some("全部候选不通（1 个）：127.0.0.1:8787 连接被拒绝".into());
    assert!(super::tasks::empty_hint(&ui, "暂无任务").contains("未连上 hub"));
    let detail = super::tasks::empty_detail(&ui, "暂无定时任务");
    assert!(detail.contains("全部候选不通"), "{detail}");
    assert!(detail.contains("笔记读本地盘"), "{detail}");
    let bar = super::status::hint(&ui, 120)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(bar.contains("未连上 hub"), "offline bar: {bar}");
}
