//! Ruminations 中的定时段，以及对话里的 `/cron` 命令。数据来自 hub 的 `ServerMsg::Crons`。

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::Frame;
use tokio::sync::mpsc;

use rumi_core::protocol::{ClientMsg, CronAction, CronItem, Scope, Task, RUMI};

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
    pub(super) offset: usize,
    pub(super) list: Rect,
    pub(super) list_max: usize,
    pub(super) detail: Rect,
    pub(super) detail_scroll: usize,
    pub(super) detail_max: usize,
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
    let ts = crate::dispatch_log::format_ts(ms.max(0) as u64);
    ts
}

fn due_in(next_run: i64, now: i64) -> String {
    let mins = ((next_run - now).max(0) / 60_000).max(1);
    if mins < 60 {
        format!("{mins}min后")
    } else {
        format!("{}h后", (mins + 59) / 60)
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_start_matches('#')
        .trim()
        .to_string()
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
            title: format!("{} · {}", due_in(c.next_run, now), c.name),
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
                "定时任务「{}」{}，{} 开始；只读，Enter 查看定时",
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
        })
        .collect()
}

pub(super) fn is_booking(id: &str) -> bool {
    id.starts_with(BOOKING_PREFIX)
}

/// 打开 Ruminations 并选中某条定时（空 = 只切到定时段）。
pub(super) fn open(ui: &mut UiState, id: Option<&str>) {
    set_page(ui, Page::Tasks);
    ui.tasks.focus = super::tasks::ListFocus::Cron;
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        ui.tasks.cron.selected = Some(id.to_string());
        ui.tasks.cron.detail_scroll = 0;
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

pub(super) fn list_row_count(items: &[CronItem]) -> usize {
    if items.is_empty() {
        return 0;
    }
    let statuses: Vec<_> = items.iter().map(list_status).collect();
    super::task_view::list_rows(&statuses).0.len()
}

fn append_markdown(
    out: &mut Vec<Line<'static>>,
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
) {
    for line in super::markdown::paint_markdown(ui, text, base, width.max(1)) {
        if line.spans.is_empty() {
            out.push(Line::default());
            continue;
        }
        for row in super::paint::wrap_spans_hanging(line.spans, width.max(1), line.hang) {
            out.push(Line::from(row));
        }
    }
}

fn append_markdown_indented(
    out: &mut Vec<Line<'static>>,
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
    indent: usize,
) {
    let inner = width.saturating_sub(indent).max(1);
    let pad = " ".repeat(indent);
    for line in super::markdown::paint_markdown(ui, text, base, inner) {
        if line.spans.is_empty() {
            out.push(Line::from(Span::raw(pad.clone())));
            continue;
        }
        for row in super::paint::wrap_spans_hanging(line.spans, inner, line.hang) {
            let mut spans = Vec::with_capacity(row.len() + 1);
            spans.push(Span::raw(pad.clone()));
            spans.extend(row);
            out.push(Line::from(spans));
        }
    }
}

pub(super) fn draw_list(frame: &mut Frame, ui: &mut UiState, area: Rect, focused: bool) {
    {
        let st = &mut ui.tasks.cron;
        st.list = area;
        st.hits.clear();
    }
    if area.is_empty() {
        ui.tasks.cron.list_max = 0;
        ui.tasks.cron.offset = 0;
        return;
    }
    if ui.tasks.cron.items.is_empty() {
        ui.tasks.cron.offset = 0;
        ui.tasks.cron.list_max = 0;
        frame.render_widget(
            Paragraph::new("暂无定时")
                .style(Style::default().fg(ui.palette.dim)),
            area,
        );
        return;
    }
    let height = area.height as usize;
    let index = ui
        .tasks
        .cron
        .items
        .iter()
        .position(|c| Some(&c.id) == ui.tasks.cron.selected.as_ref())
        .unwrap_or(0);
    let statuses: Vec<_> = ui.tasks.cron.items.iter().map(list_status).collect();
    let (rows, at) = super::task_view::list_rows(&statuses);
    let selected_row = at.get(index).copied().unwrap_or(0);
    {
        let st = &mut ui.tasks.cron;
        if focused {
            if selected_row <= st.offset {
                st.offset = selected_row.saturating_sub(1);
            } else if selected_row >= st.offset + height {
                st.offset = (selected_row + 1).saturating_sub(height);
            }
        }
        st.list_max = rows.len().saturating_sub(height);
        st.offset = st.offset.min(st.list_max);
    }
    let offset = ui.tasks.cron.offset;
    let selected = ui.tasks.cron.selected.clone();
    let mut lines = Vec::new();
    for (i, row) in rows.iter().skip(offset).take(height).enumerate() {
        let row = if i == 0 {
            rows[..=offset]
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
            super::task_view::ListRow::Task(index) => &ui.tasks.cron.items[*index],
        };
        let is_selected = focused && selected.as_deref() == Some(c.id.as_str());
        let style = if is_selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(if c.enabled {
                ui.palette.mist
            } else {
                ui.palette.dim
            })
        };
        lines.push(Line::from(vec![
            Span::styled(if is_selected { "› " } else { "  " }, style),
            Span::styled(
                if c.enabled { "●  " } else { "○  " },
                style.patch(status_style(c, &ui.palette)),
            ),
            Span::styled(format!(" {}", first_line(&c.name)), style),
            Span::styled(
                format!(" · {}", first_line(&c.human)),
                if is_selected {
                    style
                } else {
                    Style::default().fg(ui.palette.dim)
                },
            ),
        ]));
        ui.tasks.hits.push((
            Rect {
                y: area.y + i as u16,
                height: 1,
                ..area
            },
            super::tasks::Action::JumpCron(c.id.clone()),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: area.width.saturating_sub(super::paint::SCROLLBAR_RESERVE),
            ..area
        },
    );
    super::paint::scrollbar(frame, area, rows.len(), offset, &ui.palette);
}

pub(super) fn draw_detail(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    ui.tasks.cron.detail = area;
    ui.tasks.detail = area;
    if area.is_empty() {
        return;
    }
    if ui.tasks.cron.items.is_empty() {
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        frame.render_widget(
            Paragraph::new("在对话里说：/cron new 每天03:00 做什么")
                .style(Style::default().fg(ui.palette.dim))
                .wrap(Wrap { trim: false }),
            super::paint::detail_inner(area),
        );
        return;
    }
    let detail_content_area = super::paint::detail_inner(area);
    let detail_width = detail_content_area.width as usize;
    let Some(c) = ui.tasks.cron.current().cloned() else {
        return;
    };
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
            Span::styled(status_text(&c), status_style(&c, &ui.palette)),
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
        append_markdown(
            &mut out,
            ui,
            &c.goal,
            Style::default().fg(ui.palette.mist),
            detail_width,
        );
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
                    "  {} {} {}{}",
                    hhmm(if r.fired_at > 0 { r.fired_at } else { r.due_at }),
                    r.trigger,
                    r.status,
                    if r.task_id.is_empty() {
                        String::new()
                    } else {
                        format!(" #{}", r.task_id)
                    },
                ),
                match r.status.as_str() {
                    "failed" => Style::default().fg(ui.palette.err),
                    "await_confirm" | "skipped" => Style::default().fg(ui.palette.gold),
                    "started" => Style::default().fg(ui.palette.accent),
                    _ => meta,
                },
            )));
            if !r.reason.is_empty() {
                append_markdown_indented(
                    &mut out,
                    ui,
                    &r.reason,
                    Style::default().fg(ui.palette.mist),
                    detail_width,
                    4,
                );
            }
        }
    }
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        "↑↓ 选择 · ␣ 停用/继续 · Enter 看任务 · Tab 回对话 · 其他管理请用对话 /cron",
        meta,
    )));
    let detail_h = area.height as usize;
    let detail_pad = super::DETAIL_BOTTOM_PAD.min(detail_h.saturating_sub(1));
    out.extend((0..detail_pad).map(|_| Line::default()));
    {
        let st = &mut ui.tasks.cron;
        st.detail_max = out.len().saturating_sub(detail_h);
        st.detail_scroll = st.detail_scroll.min(st.detail_max);
    }
    let detail_scroll = ui.tasks.cron.detail_scroll;
    let detail_lines: Vec<_> = out.into_iter().skip(detail_scroll).take(detail_h).collect();
    ui.transcript_origin = (detail_content_area.x, detail_content_area.y);
    ui.transcript_size = (detail_content_area.width, detail_content_area.height);
    ui.selectable_lines = detail_lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    let detail_lines = detail_lines
        .into_iter()
        .enumerate()
        .map(|(row, line)| super::frame::highlight_selection(ui, row, line))
        .collect::<Vec<_>>();
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(detail_lines).wrap(Wrap { trim: false }),
        detail_content_area,
    );
    super::paint::scrollbar(
        frame,
        area,
        ui.tasks.cron.detail_max + detail_h,
        detail_scroll,
        &ui.palette,
    );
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
    st.detail_scroll = 0;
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

/// 定时段按键（停用/继续、Enter 看任务、详情滚动）。返回 true = 已处理。
pub(super) fn key(ui: &mut UiState, code: crossterm::event::KeyCode) -> bool {
    use crossterm::event::KeyCode;
    match code {
        KeyCode::Up => move_selection(ui, -1),
        KeyCode::Down => move_selection(ui, 1),
        KeyCode::PageUp => {
            let st = &mut ui.tasks.cron;
            st.detail_scroll = st
                .detail_scroll
                .saturating_sub((st.detail.height.saturating_sub(2) as usize).max(1));
        }
        KeyCode::PageDown => {
            let st = &mut ui.tasks.cron;
            st.detail_scroll = st
                .detail_scroll
                .saturating_add((st.detail.height.saturating_sub(2) as usize).max(1))
                .min(st.detail_max);
        }
        KeyCode::Home => ui.tasks.cron.detail_scroll = 0,
        KeyCode::End => ui.tasks.cron.detail_scroll = ui.tasks.cron.detail_max,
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
        st.detail_scroll = 0;
    }
    true
}

pub(super) fn wheel(
    ui: &mut UiState,
    x: u16,
    y: u16,
    kind: crossterm::event::MouseEventKind,
) -> bool {
    use crossterm::event::MouseEventKind;
    let st = &mut ui.tasks.cron;
    if st.list.contains((x, y).into()) {
        match kind {
            MouseEventKind::ScrollUp => move_selection(ui, -1),
            MouseEventKind::ScrollDown => move_selection(ui, 1),
            _ => return true,
        }
        return true;
    }
    if !st.detail.contains((x, y).into()) {
        return false;
    }
    match kind {
        MouseEventKind::ScrollDown => {
            st.detail_scroll = st.detail_scroll.saturating_add(3).min(st.detail_max);
        }
        MouseEventKind::ScrollUp => {
            st.detail_scroll = st.detail_scroll.saturating_sub(3);
        }
        _ => return true,
    }
    true
}

/// `/cron` 打开 Ruminations 的定时段；`new` / 回答走创建向导；控制命令按名称或 id 查找并校验 owner。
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
        ui.toast = "用法：/cron 查看定时 · /cron new 每天3点 做什么 · /cron pause|resume|run|dry|approve|delete <名称或id>".into();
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
        rumi_core::protocol::ServerMsg::Sys {
            text: say,
            ts: rumi_core::protocol::now_ms(),
        },
    );
}

fn prefill(ui: &mut UiState) {
    ui.input = "/cron ".into();
    ui.cursor = ui.input.len();
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn detail_scrollbar_leaves_one_char_right_margin() {
        let mut ui = super::super::tests::sample();
        let long_prompt = (0..30)
            .map(|i| format!("第 {i} 行定时任务详情说明内容"))
            .collect::<Vec<_>>()
            .join("\n");
        let item = CronItem {
            id: "fictional-cron".into(),
            name: "fictional".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            machine: String::new(),
            runner: String::new(),
            owner: String::new(),
            enabled: true,
            dry_run: false,
            confirm_first: false,
            next_run: 0,
            fail_streak: 0,
            paused_reason: String::new(),
            goal: long_prompt,
            steps: Vec::new(),
            acceptance: Vec::new(),
            runs: Vec::new(),
        };
        ui.tasks.cron.items = vec![item];
        ui.tasks.cron.selected = Some("fictional-cron".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        ui.tasks.page = Page::Tasks;
        ui.tasks.focus = super::super::tasks::ListFocus::Cron;
        terminal
            .draw(|frame| {
                super::super::tasks::layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let detail = ui.tasks.cron.detail;
        assert!(!detail.is_empty());
        let buf = terminal.backend().buffer();
        let bar_x = detail.right().saturating_sub(2);
        assert_eq!(buf[(bar_x, detail.y)].symbol(), "│");
        assert_eq!(buf[(detail.right().saturating_sub(1), detail.y)].symbol(), " ");
    }

    #[test]
    fn detail_selection_highlights_background() {
        let mut ui = super::super::tests::sample();
        let item = CronItem {
            id: "fictional-cron".into(),
            name: "daily-check".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            machine: String::new(),
            runner: String::new(),
            owner: String::new(),
            enabled: true,
            dry_run: false,
            confirm_first: false,
            next_run: 0,
            fail_streak: 0,
            paused_reason: String::new(),
            goal: "hello world".into(),
            steps: Vec::new(),
            acceptance: Vec::new(),
            runs: Vec::new(),
        };
        ui.tasks.cron.items = vec![item];
        ui.tasks.cron.selected = Some("fictional-cron".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        ui.tasks.page = Page::Tasks;
        ui.tasks.focus = super::super::tasks::ListFocus::Cron;
        terminal
            .draw(|frame| {
                super::super::tasks::layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let (ox, oy) = ui.transcript_origin;
        ui.selection_anchor = Some((ox, oy));
        ui.selection_end = Some((ox + 5, oy));
        terminal
            .draw(|frame| {
                super::super::tasks::layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        for x in ox..ox + 5 {
            assert_eq!(buf[(x, oy)].bg, ui.palette.accent);
            assert_eq!(buf[(x, oy)].fg, ui.palette.ink);
        }
        assert_ne!(buf[(ox + 5, oy)].bg, ui.palette.accent);
    }
}
