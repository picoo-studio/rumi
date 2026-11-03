//! Cron 只读页与对话命令。数据来自 hub 的 `ServerMsg::Crons`。

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use tokio::sync::mpsc;

use crate::protocol::{ClientMsg, CronAction, CronItem, Scope, Task, RUMI};

use super::tasks::{set_page, Page};
use super::UiState;

/// 预约行只显示 24 小时内的下次运行。
pub(super) const BOOKING_WINDOW_MS: i64 = 24 * 3600 * 1000;
pub(super) const BOOKING_PREFIX: &str = "cron:";

#[derive(Default)]
pub(super) struct State {
    pub(super) items: Vec<CronItem>,
    pub(super) selected: Option<String>,
    /// 对话创建进行中（`/cron new`）。
    pub(super) wizard: Option<crate::agent::cron_wizard::Wizard>,
    offset: usize,
    list: Rect,
}

impl State {
    pub(super) fn sync(&mut self, items: Vec<CronItem>) {
        self.items = items;
        self.items
            .sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        if self
            .selected
            .as_ref()
            .is_some_and(|id| !self.items.iter().any(|c| &c.id == id))
        {
            self.selected = None;
        }
        if self.selected.is_none() {
            self.selected = self.items.first().map(|c| c.id.clone());
        }
    }

    pub(super) fn name_of(&self, id: &str) -> Option<&str> {
        self.items
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.as_str())
    }

    fn current(&self) -> Option<&CronItem> {
        let id = self.selected.as_deref()?;
        self.items.iter().find(|c| c.id == id)
    }
}

fn hhmm(ms: i64) -> String {
    let ts = crate::jobs::format_ts(ms.max(0) as u64);
    ts
}

/// Tasks「待开始」里的只读预约行：启用中、24 小时内要跑的。
pub(super) fn bookings(items: &[CronItem], now: i64) -> Vec<Task> {
    items
        .iter()
        .filter(|c| {
            c.enabled
                && c.next_run > 0
                && c.next_run <= now + BOOKING_WINDOW_MS
                && c.next_run + 60_000 >= now
        })
        .map(|c| Task {
            id: format!("{BOOKING_PREFIX}{}", c.id),
            job_id: format!("{BOOKING_PREFIX}{}", c.id),
            scope: Scope::Room,
            peer: None,
            from: String::new(),
            runner: if c.runner.is_empty() {
                RUMI.into()
            } else {
                c.runner.clone()
            },
            title: format!("预约 {} · {}", hhmm(c.next_run), c.name),
            status: "scheduled".into(),
            result: String::new(),
            updated_ms: c.next_run.max(0) as u64,
            todos: Vec::new(),
            kind: String::new(),
            source: "cron".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: format!(
                "定时任务「{}」{}，{} 开始；只读，Enter 打开定时页",
                c.name,
                c.human,
                hhmm(c.next_run)
            ),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            cron: c.id.clone(),
        })
        .collect()
}

pub(super) fn is_booking(id: &str) -> bool {
    id.starts_with(BOOKING_PREFIX)
}

/// 打开 Cron 页并选中某条（空 = 保持）。
pub(super) fn open(ui: &mut UiState, id: Option<&str>) {
    set_page(ui, Page::Cron);
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        ui.tasks.cron.selected = Some(id.to_string());
    }
}

fn status_text(c: &CronItem) -> String {
    if !c.enabled {
        if c.paused_reason.is_empty() {
            "已暂停".into()
        } else {
            format!("已暂停（{}）", c.paused_reason)
        }
    } else if c.runs.last().is_some_and(|r| r.status == "await_confirm") {
        "待放行".into()
    } else if c.runs.last().is_some_and(|r| r.status == "started") {
        "运行中".into()
    } else {
        "启用".into()
    }
}

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);
    let st = &mut ui.tasks.cron;
    st.list = cols[0];
    if st.items.is_empty() {
        frame.render_widget(
            Paragraph::new("在对话里说：/cron new 每天03:00 做什么").wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let height = cols[0].height.max(1) as usize;
    let index = st
        .items
        .iter()
        .position(|c| Some(&c.id) == st.selected.as_ref())
        .unwrap_or(0);
    if index < st.offset {
        st.offset = index;
    } else if index >= st.offset + height {
        st.offset = index + 1 - height;
    }
    let lines: Vec<Line> = st
        .items
        .iter()
        .skip(st.offset)
        .take(height)
        .map(|c| {
            let selected = Some(&c.id) == st.selected.as_ref();
            let mark = if c.enabled { "●" } else { "○" };
            let style = if selected {
                Style::default().fg(ui.palette.ink).bg(ui.palette.accent)
            } else if c.enabled {
                Style::default()
            } else {
                Style::default().fg(ui.palette.dim)
            };
            Line::from(Span::styled(
                format!("{mark} {} · {}", c.name, c.human),
                style,
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), cols[0]);
    let Some(c) = st.current() else { return };
    let mut out = vec![
        Line::from(Span::styled(
            c.name.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(format!("计划：{}（{}，{}）", c.human, c.expr, c.tz)),
        Line::from(format!("状态：{}", status_text(c))),
        Line::from(format!(
            "下次：{}",
            if c.enabled && c.next_run > 0 {
                hhmm(c.next_run)
            } else {
                "—".into()
            }
        )),
        Line::from(format!(
            "机器：{} · 执行：@{} · 创建：{}",
            c.machine, c.runner, c.owner
        )),
    ];
    if c.dry_run || c.confirm_first {
        out.push(Line::from(format!(
            "{}{}",
            if c.dry_run { "试跑模式 " } else { "" },
            if c.confirm_first {
                "首次运行需对话放行（/cron approve <名称或id>）"
            } else {
                ""
            }
        )));
    }
    if c.fail_streak > 0 {
        out.push(Line::from(format!("连续失败：{}", c.fail_streak)));
    }
    if !c.goal.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from(format!("目标：{}", c.goal)));
    }
    if !c.steps.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from("步骤"));
        out.extend(c.steps.iter().map(|s| Line::from(format!("  {s}"))));
    }
    if !c.runs.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from("最近运行"));
        for r in c.runs.iter().rev() {
            out.push(Line::from(format!(
                "  {} {} {}{}{}",
                hhmm(if r.fired_at > 0 { r.fired_at } else { r.due_at }),
                r.trigger,
                r.status,
                if r.task_id.is_empty() {
                    String::new()
                } else {
                    format!(" #{}", r.task_id)
                },
                if r.reason.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", r.reason)
                }
            )));
        }
    }
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "只读 · ↑↓ 选择 · Enter 看任务 · Tab/BackTab 切页 · 创建与管理请用对话 /cron",
        Style::default().fg(ui.palette.dim),
    )));
    frame.render_widget(Paragraph::new(out).wrap(Wrap { trim: false }), cols[2]);
}

pub(super) fn move_selection(ui: &mut UiState, delta: isize) {
    let st = &mut ui.tasks.cron;
    if st.items.is_empty() {
        st.selected = None;
        return;
    }
    let len = st.items.len() as isize;
    let cur = st
        .items
        .iter()
        .position(|c| Some(&c.id) == st.selected.as_ref())
        .unwrap_or(0) as isize;
    let next = ((cur + delta) % len + len) % len;
    st.selected = Some(st.items[next as usize].id.clone());
}

fn send(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, action: CronAction, target: &str) {
    if target.is_empty() {
        ui.toast = "用法：/cron pause|resume|run|dry|approve|delete <名称或id>".into();
        return;
    }
    let c = if let Some(c) = ui.tasks.cron.items.iter().find(|c| c.id == target) {
        c
    } else {
        let mut matches = ui.tasks.cron.items.iter().filter(|c| c.name == target);
        let Some(c) = matches.next() else {
            ui.toast = format!("找不到定时任务「{target}」");
            return;
        };
        if matches.next().is_some() {
            ui.toast = "定时任务重名，请用 id 指定".into();
            return;
        }
        c
    };
    if c.owner != ui.name {
        ui.toast = "只能管理自己创建的定时任务".into();
        return;
    }
    let msg = ClientMsg::CronControl {
        id: c.id.clone(),
        action,
        from: None,
    };
    ui.toast = match net {
        Some(net) if net.try_send(msg).is_ok() => "已发送定时任务操作".into(),
        _ => "操作没发出去，请检查连接".into(),
    };
}

/// Cron 页按键。返回 true = 已处理（不再走输入框）。
pub(super) fn key(ui: &mut UiState, code: crossterm::event::KeyCode) -> bool {
    use crossterm::event::KeyCode;
    match code {
        KeyCode::Up => move_selection(ui, -1),
        KeyCode::Down => move_selection(ui, 1),
        KeyCode::Enter => {
            let task = ui
                .tasks
                .cron
                .current()
                .and_then(|c| c.runs.iter().rev().find(|r| !r.task_id.is_empty()))
                .map(|r| r.task_id.clone());
            match task {
                Some(id) => super::tasks::open_task(ui, &id),
                None => ui.toast = "这条还没跑出任务".into(),
            }
        }
        _ => return false,
    }
    true
}

pub(super) fn click(ui: &mut UiState, x: u16, y: u16) -> bool {
    let st = &mut ui.tasks.cron;
    if !st.list.contains((x, y).into()) {
        return false;
    }
    let i = st.offset + (y - st.list.y) as usize;
    if let Some(c) = st.items.get(i) {
        st.selected = Some(c.id.clone());
    }
    true
}

/// `/cron` 打开只读页；`new` / 回答走创建向导；控制命令按名称或 id 查找并校验 owner。
pub(super) fn command(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    use crate::agent::cron_wizard::{Step, Wizard};
    let arg = arg.trim();
    if arg.is_empty() {
        open(ui, None);
        return;
    }
    let mut parts = arg.splitn(2, char::is_whitespace);
    let verb = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    let action = match verb {
        "pause" => Some(CronAction::Pause),
        "resume" => Some(CronAction::Resume),
        "run" => Some(CronAction::Run),
        "dry" => Some(CronAction::Dry),
        "approve" => Some(CronAction::Approve),
        "delete" => Some(CronAction::Delete),
        _ => None,
    };
    if let Some(action) = action {
        send(ui, net, action, rest);
        return;
    }
    let text = if verb == "new" {
        ui.tasks.cron.wizard = Some(Wizard::new());
        rest
    } else {
        arg
    };
    let Some(wizard) = ui.tasks.cron.wizard.as_mut() else {
        ui.toast = "用法：/cron 打开只读页 · /cron new 每天3点 做什么 · /cron pause|resume|run|dry|approve|delete <名称或id>".into();
        return;
    };
    // 本地模型可缺省：TUI 侧只走规则，抽不出就追问。
    let step = if text.is_empty() {
        wizard.feed("", None)
    } else {
        wizard.feed(text, None)
    };
    let say = match step {
        Step::Ask(_, q) => {
            prefill(ui);
            q
        }
        Step::Card(card) => {
            prefill(ui);
            card
        }
        Step::Cancelled => {
            ui.tasks.cron.wizard = None;
            "已取消新建定时任务".into()
        }
        Step::Save(def) => {
            ui.tasks.cron.wizard = None;
            let def = serde_json::to_string(&*def).unwrap_or_default();
            match net {
                Some(net)
                    if net
                        .try_send(ClientMsg::CronSave { def, from: None })
                        .is_ok() =>
                {
                    "正在创建…".into()
                }
                _ => "没连上 hub，定时任务没保存".into(),
            }
        }
    };
    super::apply_server(
        ui,
        crate::protocol::ServerMsg::Sys {
            text: say,
            ts: crate::protocol::now_ms(),
        },
    );
}

fn prefill(ui: &mut UiState) {
    ui.input = "/cron ".into();
    ui.cursor = ui.input.len();
}

#[cfg(test)]
mod tests {
    #[test]
    fn slash_cron_new_asks_then_cards_then_saves_only_after_confirm() {
        let mut ui = super::super::tests::sample();
        let (tx, mut rx) = mpsc::channel(8);
        command(&mut ui, Some(&tx), "new 每天3点 归档旧任务");
        assert_eq!(ui.input, "/cron ");
        command(&mut ui, Some(&tx), "默认");
        assert!(rx.try_recv().is_err());
        command(&mut ui, Some(&tx), "确认");
        let Ok(ClientMsg::CronSave { def, from: None }) = rx.try_recv() else {
            panic!()
        };
        assert!(def.contains("0 3 * * *"));
        assert!(ui.tasks.cron.wizard.is_none());
    }

    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    fn item(id: &str, next_run: i64, enabled: bool) -> CronItem {
        CronItem {
            id: id.into(),
            name: format!("名-{id}"),
            human: "每天 03:00".into(),
            owner: "alice".into(),
            runner: "worker".into(),
            enabled,
            next_run,
            ..Default::default()
        }
    }

    fn key(ui: &mut UiState, code: KeyCode) {
        let mut hist = super::super::input::InputHist::default();
        let event = Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let _ = super::super::handle_key(ui, event, &mut hist, None, &mut None);
    }

    #[test]
    fn bookings_only_for_enabled_runs_within_24h_and_are_read_only_waiting_rows() {
        let now = 1_000_000_000_000;
        let rows = bookings(
            &[
                item("soon", now + 3_600_000, true),
                item("far", now + BOOKING_WINDOW_MS + 1, true),
                item("off", now + 60_000, false),
                item("none", 0, true),
            ],
            now,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "cron:soon");
        assert_eq!(rows[0].cron, "soon");
        assert!(rows[0].from.is_empty());
        assert_eq!(super::super::task_view::group(&rows[0].status), 1);
    }

    #[test]
    fn tab_cycles_three_pages_and_slash_cron_opens_directly() {
        let mut ui = super::super::tests::sample();
        assert!(ui.tasks.page == Page::Current);
        super::super::tasks::toggle(&mut ui);
        assert!(ui.tasks.page == Page::Tasks);
        key(&mut ui, KeyCode::Tab);
        assert!(ui.tasks.page == Page::Cron);
        key(&mut ui, KeyCode::Tab);
        assert!(ui.tasks.page == Page::Current);
        command(&mut ui, None, "");
        assert!(ui.tasks.page == Page::Cron);
    }

    #[test]
    fn enter_on_booking_jumps_to_cron_page() {
        let mut ui = super::super::tests::sample();
        ui.name = "alice".into();
        let now = crate::protocol::now_ms() as i64;
        ui.tasks.sync_crons(vec![
            item("a", now + 60_000, true),
            item("b", now + 120_000, true),
        ]);
        set_page(&mut ui, Page::Tasks);
        super::super::tasks::move_selection(&mut ui, 1);
        assert!(ui.tasks.selected_id().is_some_and(is_booking));
        // 预约行只读：空格不发。
        key(&mut ui, KeyCode::Char(' '));
        assert!(ui.toast.contains("只读"));
        let want = ui
            .tasks
            .selected_id()
            .unwrap()
            .trim_start_matches(BOOKING_PREFIX)
            .to_string();
        key(&mut ui, KeyCode::Enter);
        assert!(ui.tasks.page == Page::Cron);
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some(want.as_str()));
    }

    #[test]
    fn cron_characters_and_editing_go_to_input_without_actions() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        for ch in "/cron new r y a n dd R Y A N D 每天03:00 做什么".chars() {
            assert!(!super::key(&mut ui, KeyCode::Char(ch)));
            assert!(!super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            ));
        }
        assert_eq!(ui.input, "/cron new r y a n dd R Y A N D 每天03:00 做什么");
        assert_eq!(ui.cursor, ui.input.chars().count());
        assert!(ui.tasks.page == Page::Cron);
        assert!(ui.tasks.cron.wizard.is_none());
        assert!(rx.try_recv().is_err());
        key(&mut ui, KeyCode::Left);
        key(&mut ui, KeyCode::Backspace);
        key(&mut ui, KeyCode::Delete);
        assert!(ui.input.ends_with("做"));
        let ctrl_u = Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        super::super::handle_key(&mut ui, ctrl_u, &mut hist, Some(&tx), &mut None);
        assert!(ui.input.is_empty());
        assert!(rx.try_recv().is_err());
    }

    fn submit(ui: &mut UiState, tx: &mpsc::Sender<ClientMsg>, text: &str) {
        let mut hist = super::super::input::InputHist::default();
        ui.input.clear();
        ui.cursor = 0;
        super::super::handle_key(
            ui,
            Event::Paste(text.into()),
            &mut hist,
            Some(tx),
            &mut None,
        );
        assert_eq!(ui.input, text);
        super::super::handle_key(
            ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut hist,
            Some(tx),
            &mut None,
        );
    }

    #[test]
    fn cron_page_submits_wizard_answers_and_saves_only_after_confirmation() {
        let mut ui = super::super::tests::sample();
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        submit(&mut ui, &tx, "/cron new");
        assert!(ui.tasks.cron.wizard.is_some());
        assert!(rx.try_recv().is_err());
        submit(&mut ui, &tx, "/cron 每天3点 归档旧任务");
        assert!(rx.try_recv().is_err());
        submit(&mut ui, &tx, "/cron 默认");
        assert!(rx.try_recv().is_err());
        submit(&mut ui, &tx, "/cron 确认");
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::CronSave { from: None, .. })
        ));
        assert!(ui.tasks.cron.wizard.is_none());
        assert!(ui.tasks.page == Page::Cron);
    }

    const ACTIONS: [(&str, CronAction); 6] = [
        ("pause", CronAction::Pause),
        ("resume", CronAction::Resume),
        ("run", CronAction::Run),
        ("dry", CronAction::Dry),
        ("approve", CronAction::Approve),
        ("delete", CronAction::Delete),
    ];

    #[test]
    fn slash_controls_send_all_actions_by_exact_name_or_id_not_selection() {
        let mut ui = super::super::tests::sample();
        let mut target = item("b", 0, true);
        target.name = "每日 归档".into();
        ui.tasks.sync_crons(vec![item("a", 0, true), target]);
        open(&mut ui, Some("a"));
        let (tx, mut rx) = mpsc::channel(16);
        for (verb, want) in ACTIONS {
            for target in ["b", "每日 归档"] {
                submit(&mut ui, &tx, &format!("/cron {verb} {target}"));
                let Ok(ClientMsg::CronControl {
                    id,
                    action,
                    from: None,
                }) = rx.try_recv()
                else {
                    panic!("missing control for {verb} {target}");
                };
                assert_eq!(id, "b");
                assert_eq!(action, want);
                assert_eq!(ui.tasks.cron.selected.as_deref(), Some("a"));
            }
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn others_cron_is_not_controllable_by_any_command() {
        let mut ui = super::super::tests::sample();
        ui.name = "bob".into();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        let (tx, mut rx) = mpsc::channel(8);
        for (verb, _) in ACTIONS {
            for target in ["a", "名-a"] {
                submit(&mut ui, &tx, &format!("/cron {verb} {target}"));
                assert!(rx.try_recv().is_err());
                assert!(ui.toast.contains("只能管理自己创建"));
            }
        }
    }

    #[test]
    fn controls_reject_missing_unknown_or_ambiguous_targets_and_report_disconnect() {
        let mut ui = super::super::tests::sample();
        let mut other = item("b", 0, true);
        other.name = "名-a".into();
        ui.tasks.sync_crons(vec![item("a", 0, true), other]);
        let (tx, mut rx) = mpsc::channel(8);
        for (target, hint) in [("", "用法"), ("absent", "找不到"), ("名-a", "重名")] {
            command(&mut ui, Some(&tx), &format!("delete {target}"));
            assert!(ui.toast.contains(hint));
            assert!(rx.try_recv().is_err());
        }
        command(&mut ui, None, "run a");
        assert!(ui.toast.contains("操作没发出去"));
        drop(rx);
        command(&mut ui, Some(&tx), "run a");
        assert!(ui.toast.contains("操作没发出去"));
    }

    #[test]
    fn control_commands_do_not_reset_an_active_wizard_and_new_requires_a_word() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        let (tx, mut rx) = mpsc::channel(8);
        command(&mut ui, Some(&tx), "new 每天3点 归档");
        let goal = ui.tasks.cron.wizard.as_ref().unwrap().goal.clone();
        command(&mut ui, Some(&tx), "pause a");
        assert_eq!(ui.tasks.cron.wizard.as_ref().unwrap().goal, goal);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::CronControl {
                action: CronAction::Pause,
                ..
            })
        ));
        ui.tasks.cron.wizard = None;
        command(&mut ui, Some(&tx), "newspaper");
        assert!(ui.tasks.cron.wizard.is_none());
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("用法"));
    }

    #[test]
    fn cron_page_keeps_navigation_mouse_selection_and_read_only_help() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = super::super::tests::sample();
        let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut ui, frame.area()))
            .unwrap();
        assert!(super::super::tests::frame_text(&terminal)
            .contains("在对话里说：/cron new 每天03:00 做什么"));
        ui.tasks
            .sync_crons(vec![item("a", 0, true), item("b", 0, true)]);
        open(&mut ui, Some("a"));
        key(&mut ui, KeyCode::Down);
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some("b"));
        key(&mut ui, KeyCode::Up);
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some("a"));
        key(&mut ui, KeyCode::Enter);
        assert!(ui.toast.contains("还没跑出任务"));
        terminal
            .draw(|frame| draw(frame, &mut ui, frame.area()))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert!(text.contains("只读"));
        assert!(text.contains("创建与管理请用对话 /cron"));
        for removed in ["空格 启停", "r 立即运行", "dd 删除", "n 新建", "放行(a)"] {
            assert!(!text.contains(removed));
        }
        let list = ui.tasks.cron.list;
        assert!(click(&mut ui, list.x, list.y + 1));
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some("b"));
        ui.toast.clear();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert!(text.contains("只读 展示"));
        assert!(text.contains("/cron 对话管理"));
        ui.input = "/cron new".into();
        ui.cursor = ui.input.chars().count();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(super::super::tests::frame_text(&terminal).contains("enter 发送"));
        key(&mut ui, KeyCode::BackTab);
        assert!(ui.tasks.page == Page::Tasks);
    }

    #[test]
    fn empty_enter_opens_latest_run_with_a_task_without_sending_control() {
        let mut ui = super::super::tests::sample();
        let mut cron = item("a", 0, true);
        cron.runs = vec![
            crate::protocol::CronRunItem {
                task_id: "old".into(),
                ..Default::default()
            },
            crate::protocol::CronRunItem {
                task_id: "latest".into(),
                ..Default::default()
            },
            crate::protocol::CronRunItem::default(),
        ];
        ui.tasks.sync_crons(vec![cron]);
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut super::super::input::InputHist::default(),
            Some(&tx),
            &mut None,
        );
        assert!(ui.tasks.page == Page::Tasks);
        assert_eq!(ui.tasks.selected_id(), Some("latest"));
        assert!(rx.try_recv().is_err());
    }
}
