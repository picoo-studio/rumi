//! Cron 页与对话命令。数据来自 hub 的 `ServerMsg::Crons`。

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
    hits: Vec<(Rect, String)>,
}

impl State {
    pub(super) fn sync(&mut self, items: Vec<CronItem>) {
        self.items = items;
        self.items.sort_by(|a, b| {
            super::task_view::group(list_status(a))
                .cmp(&super::task_view::group(list_status(b)))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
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
            jobs: Vec::new(),
            scope: Scope::Room,
            peer: None,
            from: String::new(),
            runner: if c.runner.is_empty() {
                RUMI.into()
            } else {
                c.runner.clone()
            },
            title: format!("预约 {} · {}", hhmm(c.next_run), c.name),
            execution_device: String::new(),
            context_bytes: None,
            status: "scheduled".into(),
            result: String::new(),
            created_ms: 0,
            updated_ms: c.next_run.max(0) as u64,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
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
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: c.id.clone(),
            confirmation: None,
            iteration: None,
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

fn status_style(c: &CronItem, palette: &crate::client::theme::Palette) -> Style {
    Style::default().fg(if !c.enabled {
        palette.gold
    } else {
        match c.runs.last().map(|r| r.status.as_str()) {
            Some("await_confirm") => palette.gold,
            Some("started") => palette.accent,
            _ => palette.online,
        }
    })
}

fn list_status(c: &CronItem) -> &'static str {
    if !c.enabled {
        "paused"
    } else {
        match c.runs.last().map(|r| r.status.as_str()) {
            Some("await_confirm") => "blocked",
            Some("started") => "running",
            _ => "scheduled",
        }
    }
}

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let shell = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(38),
            Constraint::Length(2),
            Constraint::Min(0),
        ])
        .split(shell[2]);
    let list_area = Rect {
        x: cols[0].x.saturating_add(2),
        y: cols[0].y + cols[0].height.min(1),
        width: cols[0].width.saturating_sub(3),
        height: cols[0].height.saturating_sub(2),
    };
    let st = &mut ui.tasks.cron;
    st.list = list_area;
    st.hits.clear();
    if st.items.is_empty() {
        st.offset = 0;
        frame.render_widget(
            Paragraph::new("在对话里说：/cron new 每天03:00 做什么")
                .style(Style::default().fg(ui.palette.dim))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let height = list_area.height as usize;
    let index = st
        .items
        .iter()
        .position(|c| Some(&c.id) == st.selected.as_ref())
        .unwrap_or(0);
    let statuses: Vec<_> = st.items.iter().map(list_status).collect();
    let (rows, at) = super::task_view::list_rows(&statuses);
    let selected_row = at[index];
    if selected_row <= st.offset {
        st.offset = selected_row.saturating_sub(1);
    } else if selected_row >= st.offset + height {
        st.offset = (selected_row + 1).saturating_sub(height);
    }
    st.offset = st.offset.min(rows.len().saturating_sub(height));
    let mut lines = Vec::new();
    for (i, row) in rows.iter().skip(st.offset).take(height).enumerate() {
        let row = if i == 0 {
            rows[..=st.offset]
                .iter()
                .rev()
                .find(|row| matches!(row, super::task_view::ListRow::Header(_)))
                .unwrap_or(row)
        } else {
            row
        };
        let c = match row {
            super::task_view::ListRow::Blank => {
                lines.push(Line::default());
                continue;
            }
            super::task_view::ListRow::Header(name) => {
                lines.push(Line::from(Span::styled(
                    format!("  {name}"),
                    Style::default().fg(ui.palette.dim),
                )));
                continue;
            }
            super::task_view::ListRow::Task(index) => &st.items[*index],
        };
        let selected = Some(&c.id) == st.selected.as_ref();
        let style = if selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(if c.enabled {
                ui.palette.mist
            } else {
                ui.palette.dim
            })
        };
        lines.push(Line::from(vec![
            Span::styled(if selected { "› " } else { "  " }, style),
            Span::styled(
                if c.enabled { "●  " } else { "○  " },
                style.patch(status_style(c, &ui.palette)),
            ),
            Span::styled(
                format!(" {}", crate::agent::copilot::one_line(&c.name)),
                style,
            ),
            Span::styled(
                format!(" · {}", crate::agent::copilot::one_line(&c.human)),
                if selected {
                    style
                } else {
                    Style::default().fg(ui.palette.dim)
                },
            ),
        ]));
        st.hits.push((
            Rect {
                y: list_area.y + i as u16,
                height: 1,
                ..list_area
            },
            c.id.clone(),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: list_area.width.saturating_sub(2),
            ..list_area
        },
    );
    super::paint::scrollbar(frame, list_area, rows.len(), st.offset, &ui.palette);
    let Some(c) = st.current() else { return };
    let head = Style::default()
        .fg(ui.palette.mist)
        .add_modifier(Modifier::BOLD);
    let meta = Style::default().fg(ui.palette.dim);
    let field = |label: &'static str, value: String| {
        Line::from(vec![
            Span::styled(label, Style::default().fg(ui.palette.mist)),
            Span::raw(value),
        ])
    };
    let mut out = vec![
        Line::from(Span::styled(c.name.clone(), head)),
        field("计划：", format!("{}（{}，{}）", c.human, c.expr, c.tz)),
        Line::from(vec![
            Span::styled("状态：", Style::default().fg(ui.palette.mist)),
            Span::styled(status_text(c), status_style(c, &ui.palette)),
        ]),
        field(
            "下次：",
            if c.enabled && c.next_run > 0 {
                hhmm(c.next_run)
            } else {
                "—".into()
            },
        ),
        Line::from(Span::styled(
            format!(
                "机器：{} · 执行：@{} · 创建：{}",
                c.machine, c.runner, c.owner
            ),
            meta,
        )),
    ];
    if c.dry_run || c.confirm_first {
        out.push(Line::from(Span::styled(
            format!(
                "{}{}",
                if c.dry_run { "试跑模式 " } else { "" },
                if c.confirm_first {
                    "首次运行需对话放行（/cron approve <名称或id>）"
                } else {
                    ""
                }
            ),
            Style::default().fg(ui.palette.gold),
        )));
    }
    if c.fail_streak > 0 {
        out.push(Line::from(Span::styled(
            format!("连续失败：{}", c.fail_streak),
            Style::default().fg(ui.palette.err),
        )));
    }
    if !c.goal.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled("目标", head)));
        out.push(Line::from(c.goal.clone()));
    }
    if !c.steps.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled("步骤", head)));
        out.extend(c.steps.iter().map(|s| Line::from(format!("  {s}"))));
    }
    if !c.runs.is_empty() {
        out.push(Line::from(""));
        out.push(Line::from(Span::styled("最近运行", head)));
        for r in c.runs.iter().rev() {
            out.push(Line::from(Span::styled(
                format!(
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
                ),
                match r.status.as_str() {
                    "failed" => Style::default().fg(ui.palette.err),
                    "await_confirm" | "skipped" => Style::default().fg(ui.palette.gold),
                    "started" => Style::default().fg(ui.palette.accent),
                    _ => meta,
                },
            )));
        }
    }
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "↑↓ 选择 · ␣ 停用/继续 · Enter 看任务 · Tab/BackTab 切页 · 其他管理请用对话 /cron",
        meta,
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

pub(super) fn toggle_key(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(c) = ui.tasks.cron.current() else {
        ui.toast = "没有选中的定时任务".into();
        return;
    };
    let action = if c.enabled {
        CronAction::Pause
    } else {
        CronAction::Resume
    };
    let id = c.id.clone();
    send(ui, net, action, &id);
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
    if let Some((_, id)) = st
        .hits
        .iter()
        .find(|(rect, _)| rect.contains((x, y).into()))
    {
        st.selected = Some(id.clone());
    }
    true
}

/// `/cron` 打开定时页；`new` / 回答走创建向导；控制命令按名称或 id 查找并校验 owner。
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
        ui.toast = "用法：/cron 打开定时页 · /cron new 每天3点 做什么 · /cron pause|resume|run|dry|approve|delete <名称或id>".into();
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
    fn cron_status_colors_survive_selection_and_server_pause_resume() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use ratatui::{backend::TestBackend, Terminal};

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                let mut ui = super::super::tests::sample();
                ui.palette = Palette::resolve(theme, level);
                let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
                for selected in ["a", "b"] {
                    for enabled in [true, false, true] {
                        super::super::apply_server(
                            &mut ui,
                            crate::protocol::ServerMsg::Crons {
                                crons: vec![item("a", 0, enabled), item("b", 0, !enabled)],
                            },
                        );
                        open(&mut ui, Some(selected));
                        terminal
                            .draw(|frame| draw(frame, &mut ui, frame.area()))
                            .unwrap();
                        let buf = terminal.backend().buffer();
                        for (rect, id) in &ui.tasks.cron.hits {
                            let active = if id == "a" { enabled } else { !enabled };
                            let mark = &buf[(rect.x + 2, rect.y)];
                            assert_eq!(mark.symbol(), if active { "●" } else { "○" });
                            assert_eq!(
                                mark.fg,
                                if active {
                                    ui.palette.online
                                } else {
                                    ui.palette.gold
                                }
                            );
                            assert_eq!(mark.bg, ratatui::style::Color::Reset);
                            let name = &buf[(rect.x + 6, rect.y)];
                            assert_eq!(
                                name.fg,
                                if id == selected {
                                    ratatui::style::Color::Reset
                                } else if active {
                                    ui.palette.mist
                                } else {
                                    ui.palette.dim
                                }
                            );
                            assert_eq!(name.modifier.contains(Modifier::BOLD), id == selected);
                            assert_eq!(name.bg, ratatui::style::Color::Reset);
                            assert_eq!(
                                buf[(rect.x, rect.y)].symbol(),
                                if id == selected { "›" } else { " " }
                            );
                        }
                        let active = if selected == "a" { enabled } else { !enabled };
                        let status = buf
                            .content
                            .iter()
                            .find(|cell| cell.symbol() == if active { "启" } else { "已" })
                            .unwrap();
                        assert_eq!(
                            status.fg,
                            if active {
                                ui.palette.online
                            } else {
                                ui.palette.gold
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn cron_and_task_lists_share_geometry_headers_and_selection_style() {
        use ratatui::{backend::TestBackend, Terminal};

        for (width, height) in [(48, 12), (80, 20), (160, 30)] {
            let mut ui = super::super::tests::sample();
            let mut cron = item("same", 0, true);
            cron.name = "same".into();
            ui.tasks.sync(vec![Task {
                id: "same".into(),
                title: cron.name.clone(),
                status: "queued".into(),
                scope: Scope::Room,
                runner: "worker".into(),
                execution_device: String::new(),
                context_bytes: None,
                job_id: String::new(),
                jobs: Vec::new(),
                peer: None,
                from: String::new(),
                result: String::new(),
                created_ms: 0,
                updated_ms: 0,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: String::new(),
                source: String::new(),
                cursor: 0,
                steps: Vec::new(),
                goal: String::new(),
                scope_note: String::new(),
                no_go: Vec::new(),
                acceptance: Vec::new(),
                acceptance_result: Vec::new(),
                external_links: Vec::new(),
                cron: String::new(),
                confirmation: None,
                iteration: None,
            }]);
            ui.tasks.sync_crons(vec![cron]);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            set_page(&mut ui, Page::Tasks);
            terminal
                .draw(|frame| {
                    super::super::tasks::layout(frame, &mut ui, frame.area());
                })
                .unwrap();
            let selected = super::super::tests::cell_at(&terminal, "›").unwrap();
            let title = (
                (selected.0..width)
                    .find(|x| terminal.backend().buffer()[(*x, selected.1)].symbol() == "s")
                    .unwrap(),
                selected.1,
            );
            assert_eq!(terminal.backend().buffer()[title].symbol(), "s");
            let heading = super::super::tests::cell_at(&terminal, "待").unwrap();
            assert!(super::super::tests::frame_text(&terminal)
                .lines()
                .nth(heading.1 as usize)
                .unwrap()
                .contains("待开始"));
            let task_style = terminal.backend().buffer()[title].style();
            open(&mut ui, None);
            terminal
                .draw(|frame| {
                    super::super::tasks::layout(frame, &mut ui, frame.area());
                })
                .unwrap();
            let cron_selected = super::super::tests::cell_at(&terminal, "›").unwrap();
            let cron_title = (cron_selected.0 + 6, cron_selected.1);
            assert_eq!(cron_selected.0, selected.0);
            assert_eq!(terminal.backend().buffer()[cron_title].symbol(), "s");
            let cron_heading = super::super::tests::cell_at(&terminal, "待").unwrap();
            assert!(super::super::tests::frame_text(&terminal)
                .lines()
                .nth(cron_heading.1 as usize)
                .unwrap()
                .contains("待开始"));
            assert_eq!(cron_selected.1 - cron_heading.1, 1);
            assert_eq!(selected.1 - heading.1, 1, "Tasks keeps tabs in its header");
            assert_eq!(terminal.backend().buffer()[cron_title].style(), task_style);
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            assert!(super::super::tasks::click(
                &mut ui,
                Some(&tx),
                cron_selected.0,
                cron_selected.1,
            ));
            assert!(
                rx.try_recv().is_err(),
                "Cron selection must not control tasks"
            );
            let list = ui.tasks.cron.list;
            for y in [list.y - 1, list.bottom()] {
                for x in list.x..list.right() {
                    assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), " ");
                }
                assert!(!click(&mut ui, list.x, y));
            }
        }
    }

    #[test]
    fn cron_group_scroll_clipping_and_clicks_follow_visible_rows() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut ui = super::super::tests::sample();
        let mut crons: Vec<_> = (0..30)
            .map(|n| {
                let mut cron = item(&format!("{n:02}"), 0, n < 25);
                cron.name = format!("cron-{n:02}-{}", "x".repeat(150));
                cron
            })
            .collect();
        crons[0].runs = vec![crate::protocol::CronRunItem {
            status: "await_confirm".into(),
            ..Default::default()
        }];
        crons[1].runs = vec![crate::protocol::CronRunItem {
            status: "started".into(),
            ..Default::default()
        }];
        ui.tasks.sync_crons(crons);
        assert_eq!(ui.tasks.cron.items[0].id, "00");
        assert_eq!(ui.tasks.cron.items[1].id, "01");
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        for selected in ["00", "12", "01", "29", "00"] {
            open(&mut ui, Some(selected));
            terminal
                .draw(|frame| draw(frame, &mut ui, frame.area()))
                .unwrap();
            let list = ui.tasks.cron.list;
            let hits = ui.tasks.cron.hits.clone();
            assert!(hits.iter().any(|(_, id)| id == selected));
            let rendered = super::super::tests::frame_text(&terminal);
            let header = rendered.lines().nth(list.y as usize).unwrap();
            assert!(super::super::task_view::GROUPS
                .iter()
                .any(|name| header.trim_start().starts_with(name)));
            let before = ui.tasks.cron.selected.clone();
            assert!(click(&mut ui, list.x, list.y));
            assert_eq!(ui.tasks.cron.selected, before);
            for (rect, id) in hits {
                let rendered: String = (list.x..list.right() - 2)
                    .map(|x| terminal.backend().buffer()[(x, rect.y)].symbol())
                    .collect();
                assert!(rendered.contains(&format!("cron-{id}-")));
                assert!(click(&mut ui, rect.x, rect.y));
                assert_eq!(ui.tasks.cron.selected.as_ref(), Some(&id));
            }
            for y in list.y..list.bottom() {
                assert_eq!(
                    terminal.backend().buffer()[(list.right() - 2, y)].symbol(),
                    " "
                );
            }
            let statuses: Vec<_> = ui.tasks.cron.items.iter().map(list_status).collect();
            let (rows, _) = super::super::task_view::list_rows(&statuses);
            assert!(ui.tasks.cron.offset <= rows.len().saturating_sub(list.height as usize));
        }
        // Resizing and clearing must not leave clickable rows from the previous frame.
        terminal.backend_mut().resize(3, 3);
        terminal.autoresize().unwrap();
        terminal
            .draw(|frame| draw(frame, &mut ui, frame.area()))
            .unwrap();
        assert!(ui.tasks.cron.hits.is_empty());
        ui.tasks.sync_crons(Vec::new());
        terminal
            .draw(|frame| draw(frame, &mut ui, frame.area()))
            .unwrap();
        assert!(ui.tasks.cron.hits.is_empty());
        assert_eq!(ui.tasks.cron.offset, 0);
    }

    #[test]
    fn cron_detail_uses_task_detail_text_hierarchy_and_status_warnings() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut ui = super::super::tests::sample();
        let mut cron = item("a", 0, true);
        cron.name = "cron-title".into();
        cron.goal = "goal-body".into();
        cron.steps = vec!["step-body".into()];
        cron.machine = "machine-meta".into();
        cron.fail_streak = 1;
        cron.confirm_first = true;
        cron.runs = vec![crate::protocol::CronRunItem {
            status: "failed".into(),
            reason: "failure-body".into(),
            ..Default::default()
        }];
        ui.tasks.sync_crons(vec![cron.clone()]);
        let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut ui, frame.area()))
            .unwrap();
        let buf = terminal.backend().buffer();
        for symbol in ["目", "步", "最"] {
            let cell = buf.content.iter().find(|c| c.symbol() == symbol).unwrap();
            assert_eq!(cell.fg, ui.palette.mist);
            assert!(cell.modifier.contains(Modifier::BOLD));
        }
        for (text, color) in [
            ("goal-body", ratatui::style::Color::Reset),
            ("step-body", ratatui::style::Color::Reset),
            ("machine-meta", ui.palette.dim),
            ("failure-body", ui.palette.err),
        ] {
            let (x, y) = super::super::tests::cell_at(&terminal, text).unwrap();
            assert_eq!(buf[(x, y)].fg, color);
        }
        for (enabled, run, color) in [
            (true, "await_confirm", ui.palette.gold),
            (true, "started", ui.palette.accent),
            (false, "started", ui.palette.gold),
        ] {
            cron.enabled = enabled;
            cron.runs[0].status = run.into();
            assert_eq!(status_style(&cron, &ui.palette).fg, Some(color));
        }
        for (run, color) in [
            ("failed", ui.palette.err),
            ("await_confirm", ui.palette.gold),
            ("skipped", ui.palette.gold),
            ("started", ui.palette.accent),
            ("ok", ui.palette.dim),
        ] {
            cron.runs[0].status = run.into();
            ui.tasks.sync_crons(vec![cron.clone()]);
            terminal
                .draw(|frame| draw(frame, &mut ui, frame.area()))
                .unwrap();
            let (x, y) = super::super::tests::cell_at(&terminal, "failure-body").unwrap();
            assert_eq!(terminal.backend().buffer()[(x, y)].fg, color);
        }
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
        assert_eq!(rows[0].status, "scheduled");
        assert_eq!(
            super::super::task_view::group(&rows[0].status),
            super::super::task_view::group("queued")
        );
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
    fn cron_ignores_typing_editing_and_paste_and_preserves_chat_draft() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        ui.input = "/cron new 每天03:00 做什么".into();
        ui.cursor = 5;
        ui.images.push(super::super::tests::image());
        let draft = ui.input.clone();
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        for ch in "/cronnewryanddRYAND每天03:00做什么".chars() {
            assert!(!super::key(&mut ui, KeyCode::Char(ch)));
            assert!(!super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            ));
        }
        key(&mut ui, KeyCode::Left);
        key(&mut ui, KeyCode::Backspace);
        key(&mut ui, KeyCode::Delete);
        let ctrl_u = Event::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        super::super::handle_key(&mut ui, ctrl_u, &mut hist, Some(&tx), &mut None);
        super::super::handle_key(
            &mut ui,
            Event::Paste("不应加入草稿".into()),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(ui.toast.contains("Cron 页不接受输入"));
        for content in [
            Ok(super::super::clipboard::Content::Text("文本".into())),
            Ok(super::super::clipboard::Content::Image(
                super::super::tests::image(),
            )),
            Err("剪贴板失败".into()),
        ] {
            super::super::input::apply_paste(&mut ui, content);
        }
        assert_eq!(ui.toast, "剪贴板失败");
        assert_eq!(ui.input, draft);
        assert_eq!(ui.cursor, 5);
        assert_eq!(ui.images.len(), 1);
        assert!(ui.tasks.page == Page::Cron);
        assert!(ui.tasks.cron.wizard.is_none());
        assert!(hist.items.is_empty());
        assert!(rx.try_recv().is_err());
        key(&mut ui, KeyCode::Tab);
        assert!(ui.tasks.page == Page::Current);
        key(&mut ui, KeyCode::Char('x'));
        assert_eq!(ui.input, "/cronx new 每天03:00 做什么");
    }

    #[test]
    fn space_pauses_and_resumes_selected_cron_after_server_update() {
        let mut ui = super::super::tests::sample();
        ui.tasks
            .sync_crons(vec![item("a", 0, true), item("b", 0, true)]);
        open(&mut ui, Some("b"));
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        for (enabled, action) in [(true, CronAction::Pause), (false, CronAction::Resume)] {
            super::super::apply_server(
                &mut ui,
                crate::protocol::ServerMsg::Crons {
                    crons: vec![item("a", 0, true), item("b", 0, enabled)],
                },
            );
            super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            );
            assert!(matches!(
                rx.try_recv(),
                Ok(ClientMsg::CronControl { id, action: sent, from: None })
                    if id == "b" && sent == action
            ));
            assert!(ui.input.is_empty());
            assert_eq!(ui.tasks.cron.selected.as_deref(), Some("b"));
            assert_eq!(ui.tasks.cron.current().unwrap().enabled, enabled);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn iterm_captured_space_repeat_sends_once_until_release() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        hist.one_shot.track_releases = true;
        for _ in 0..3 {
            super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            );
        }
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::CronControl { .. })));
        assert!(rx.try_recv().is_err());
        super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(' '),
                KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Release,
            )),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::CronControl { .. })));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn space_controls_cron_with_hidden_chat_draft_but_not_on_repeat() {
        use crossterm::event::KeyEventKind;
        let mut ui = super::super::tests::sample();
        ui.tasks.sync_crons(vec![item("a", 0, true)]);
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        ui.images.push(super::super::tests::image());
        ui.tasks.cron.wizard = Some(crate::agent::cron_wizard::Wizard::new());
        for draft in ["草稿", " "] {
            ui.input = draft.into();
            ui.cursor = draft.chars().count();
            super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            );
            assert_eq!(ui.input, draft);
            assert!(matches!(
                rx.try_recv(),
                Ok(ClientMsg::CronControl {
                    action: CronAction::Pause,
                    ..
                })
            ));
        }
        ui.input.clear();
        ui.cursor = 0;
        for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
            super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char(' '),
                    KeyModifiers::NONE,
                    kind,
                )),
                &mut hist,
                Some(&tx),
                &mut None,
            );
            assert!(ui.input.is_empty());
        }
        super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            &mut hist,
            Some(&tx),
            &mut None,
        );
        assert!(ui.input.is_empty());
        assert_eq!(ui.images.len(), 1);
        assert!(ui.tasks.cron.wizard.is_some());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn space_reports_no_selection_foreign_owner_and_send_failure() {
        let mut ui = super::super::tests::sample();
        open(&mut ui, None);
        let (tx, mut rx) = mpsc::channel(1);
        let mut hist = super::super::input::InputHist::default();
        for (items, name, hint) in [
            (vec![], "alice", "没有选中"),
            (vec![item("a", 0, true)], "bob", "只能管理自己创建"),
        ] {
            ui.tasks.sync_crons(items);
            ui.name = name.into();
            super::super::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut None,
            );
            assert!(ui.toast.contains(hint));
            assert!(rx.try_recv().is_err());
        }
        ui.name = "alice".into();
        key(&mut ui, KeyCode::Char(' '));
        assert!(ui.toast.contains("操作没发出去"));
        drop(rx);
        toggle_key(&mut ui, Some(&tx));
        assert!(ui.toast.contains("操作没发出去"));
        assert!(ui.tasks.cron.current().unwrap().enabled);
    }

    fn submit(ui: &mut UiState, tx: &mpsc::Sender<ClientMsg>, text: &str) {
        set_page(ui, Page::Current);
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
    fn chat_submits_wizard_answers_and_saves_only_after_confirmation() {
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
        assert!(ui.tasks.page == Page::Current);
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
    fn cron_page_hides_composer_and_reclaims_space_with_empty_or_populated_list() {
        use ratatui::{backend::TestBackend, Terminal};
        for (width, height) in [(160, 30), (40, 12), (20, 6), (10, 3)] {
            for populated in [false, true] {
                let mut ui = super::super::tests::sample();
                ui.input = "/cron draft".into();
                ui.cursor = ui.input.chars().count();
                ui.images.push(super::super::tests::image());
                if populated {
                    ui.tasks.sync_crons(vec![item("a", 0, true)]);
                }
                open(&mut ui, None);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let text = super::super::tests::frame_text(&terminal);
                assert!(!text.contains("/cron draft"));
                assert!(!text.contains("图片 ×"));
                assert!(!text.contains("clipboard-1.png"));
                assert!(!text.contains(super::super::paint::PROMPT));
                if height >= 12 {
                    assert_eq!(ui.tasks.cron.list.bottom(), height - 2);
                }
                assert_eq!(ui.input, "/cron draft");
                assert_eq!(ui.images.len(), 1);
                key(&mut ui, KeyCode::Tab);
                assert!(ui.tasks.page == Page::Current);
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                if width >= 40 {
                    let text = super::super::tests::frame_text(&terminal);
                    assert!(text.contains("/cron draft"));
                    assert!(text.contains("clipboard-1.png"));
                }
            }
        }
    }

    #[test]
    fn cron_page_keeps_navigation_mouse_selection_and_toggle_help() {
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
        assert!(text.contains("␣ 停用/继续"));
        assert!(text.contains("其他管理请用对话 /cron"));
        for removed in ["只读", "r 立即运行", "dd 删除", "n 新建", "放行(a)"] {
            assert!(!text.contains(removed));
        }
        let row = ui
            .tasks
            .cron
            .hits
            .iter()
            .find(|(_, id)| id == "b")
            .unwrap()
            .0;
        assert!(click(&mut ui, row.x, row.y));
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some("b"));
        ui.toast.clear();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert!(text.contains("␣ 停用/继续"));
        assert!(text.contains("/cron 对话管理"));
        ui.input = "/cron new".into();
        ui.cursor = ui.input.chars().count();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert!(text.contains("enter 看任务"));
        assert!(!text.contains("enter 发送"));
        assert!(!text.contains("/cron new"));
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
        ui.input = "保留草稿".into();
        ui.cursor = 2;
        ui.images.push(super::super::tests::image());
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
        assert_eq!(ui.input, "保留草稿");
        assert_eq!(ui.cursor, 2);
        assert_eq!(ui.images.len(), 1);
        assert!(rx.try_recv().is_err());
    }
}
