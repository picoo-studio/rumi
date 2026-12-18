//! 右侧详情面板：只读展示笔记、定时任务与任务卡，不改变对话流和输入框。

use tokio::sync::mpsc;

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use rumi_core::protocol::{
    ClientMsg, CronItem, CronRunItem, StepStatus, Task, TaskStep, Todo, TodoStatus,
};
use crate::ledger::task::{public_state_label, TaskStatus};

use super::paint::{self, scrollbar_always};
use super::{markdown, UiState};

/// 低于这个总宽度就隐藏右侧面板，把整行留给对话流与输入框。
pub(super) const MIN_TOTAL_WIDTH: u16 = 64;
/// 对话占整行的比例，其余归详情；沿用旧「笔记＋对话」视图的 36/64。
const CHAT_PERCENT: u16 = 36;
const PANEL_MIN: u16 = 30;
const MIN_TRANSCRIPT: u16 = 30;
const PAD_X: u16 = 4;
const PAD_TOP: u16 = 1;
/// 正文与最右列滚动条之间的空白，外加 1 列滚动条。
const TEXT_RESERVE: u16 = PAD_X + 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Note(String),
    Cron(String),
    Task(String),
}

/// 面板的交互与最后一帧布局；内容本身从 `UiState` 的缓存/笔记目录读取。
#[derive(Default)]
pub(super) struct State {
    pub(super) open: Option<Target>,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) view_h: usize,
    pub(super) area: Rect,
    /// 正文区（不含留白与滚动条）的屏幕原点与尺寸；选区坐标换算用。
    text_origin: (u16, u16),
    text_size: (u16, u16),
    /// 当前可见正文的纯文本行（高亮前），复制选区时按列切片。
    selectable_lines: Vec<String>,
    note: Option<(String, Result<String, String>)>,
    task_detail: Option<(String, Task)>,
}

impl State {
    pub(super) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// 当前正展示的笔记名；只有面板停在笔记详情时才算。
    pub(super) fn note_name(&self) -> Option<&str> {
        match self.open.as_ref() {
            Some(Target::Note(name)) => Some(name.as_str()),
            _ => None,
        }
    }

    /// 面板缓存的笔记正文（`Ok` 正文 / `Err` 读不到的原因）。
    /// 正文由 `super::notes` 向 hub 取回填，绘制不再自己读盘。
    pub(super) fn note_result(&self, name: &str) -> Option<&Result<String, String>> {
        self.note
            .as_ref()
            .filter(|(cached, _)| cached == name)
            .map(|(_, result)| result)
    }

    pub(super) fn has_note(&self, name: &str) -> bool {
        self.note_result(name).is_some()
    }

    /// 换了 hub 就把缓存的正文丢掉：那份正文属于上一个 hub。
    pub(super) fn drop_note(&mut self) {
        self.note = None;
    }

    /// 回填笔记正文：hub 回执与本地回落都走这里。
    pub(super) fn set_note(&mut self, name: &str, content: Result<String, String>) {
        self.note = Some((name.to_string(), content));
    }

    #[cfg(test)]
    pub(super) fn seed_note(&mut self, name: &str, body: &str) {
        self.set_note(name, Ok(body.to_string()));
    }

    pub(super) fn apply_task_detail(&mut self, task: &Task) {
        self.task_detail = Some((task.id.clone(), task.clone()));
    }

    pub(super) fn close(&mut self) {
        self.open = None;
        self.scroll = 0;
        self.max_scroll = 0;
        self.view_h = 0;
        self.area = Rect::default();
        self.text_origin = (0, 0);
        self.text_size = (0, 0);
        self.selectable_lines.clear();
        self.note = None;
    }

    fn scroll_by(&mut self, n: usize, up: bool) {
        if up {
            self.scroll = self.scroll.saturating_sub(n);
        } else {
            self.scroll = self.scroll.saturating_add(n).min(self.max_scroll);
        }
    }
}

/// 详情区宽度：总宽足够的右侧按比例给宽，窄了隐藏。
pub(super) fn panel_width(total: u16) -> u16 {
    let max_by_left = total.saturating_sub(MIN_TRANSCRIPT);
    let desired = total * (100 - CHAT_PERCENT) / 100;
    desired.min(max_by_left).max(PANEL_MIN.min(total))
}

pub(super) fn open_note(ui: &mut UiState, name: &str) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    drop_detail_selection(ui);
    ui.detail.open = Some(Target::Note(name.to_string()));
    ui.detail.scroll = 0;
    ui.detail.max_scroll = 0;
    ui.detail.note = None;
    ui.notice_focus = None;
}

pub(super) fn open_cron(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    drop_detail_selection(ui);
    ui.detail.open = Some(Target::Cron(target.to_string()));
    ui.detail.scroll = 0;
    ui.detail.max_scroll = 0;
    ui.notice_focus = None;
    if !ui
        .cron_items
        .iter()
        .any(|item| item.name == target || item.id == target)
    {
        if let Some(net) = net {
            let _ = net.try_send(ClientMsg::Crons);
        }
    }
}

pub(super) fn open_task(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    drop_detail_selection(ui);
    ui.detail.open = Some(Target::Task(target.to_string()));
    ui.detail.scroll = 0;
    ui.detail.max_scroll = 0;
    ui.notice_focus = None;
    if let Some(net) = net {
        let _ = net.try_send(ClientMsg::TaskDetail {
            id: target.to_string(),
        });
    }
}

/// 面板打开且正在看笔记时，把 `#笔记名` 带到问话前面；已带则不重复。
pub(super) fn carry_note(ui: &UiState, text: &str) -> String {
    let Some(name) = ui.detail.note_name() else {
        return text.to_string();
    };
    let tag = format!("#{name}");
    if text.contains(&tag) {
        return text.to_string();
    }
    if text.is_empty() {
        tag
    } else {
        format!("{tag} {text}")
    }
}

/// 面板命中时的键盘响应：Esc 关闭（先清选区），PgUp/PgDn 滚动，
/// Ctrl+G 键盘选中可见正文，Ctrl+Y 复制选区或全文；其余键仍交给输入框。
pub(super) fn key(
    ui: &mut UiState,
    key: &ratatui::crossterm::event::KeyEvent,
    mut copy: impl FnMut(&mut UiState, String, &str),
) -> bool {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers};
    if !ui.detail.is_open() {
        return false;
    }
    let selecting = has_select(ui);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SUPER);
    match key.code {
        KeyCode::Esc if selecting => {
            ui.selection_anchor = None;
            ui.selection_end = None;
            ui.toast = "已取消选择".into();
            true
        }
        KeyCode::Esc => {
            drop_detail_selection(ui);
            ui.detail.close();
            true
        }
        KeyCode::Char('y' | 'Y') if ctrl => match copy_payload(ui) {
            Some(text) => {
                copy(ui, text, "已复制详情正文");
                drop_detail_selection(ui);
                true
            }
            None => false,
        },
        KeyCode::Char('g' | 'G') if ctrl => {
            if select_visible(ui) {
                ui.toast = "已选中可见正文：↑↓ 调整 · Shift+↑↓ 移起点 · Ctrl+Y 复制 · Esc 取消".into();
                true
            } else {
                false
            }
        }
        KeyCode::Up | KeyCode::Down
            if selecting
                && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
        {
            adjust_select(
                ui,
                key.code == KeyCode::Up,
                key.modifiers.contains(KeyModifiers::SHIFT),
            );
            true
        }
        KeyCode::PageUp => {
            let step = ui.detail.view_h.max(1);
            ui.detail.scroll_by(step, true);
            true
        }
        KeyCode::PageDown => {
            let step = ui.detail.view_h.max(1);
            ui.detail.scroll_by(step, false);
            true
        }
        _ => false,
    }
}

/// 点是否落在详情正文区；右边界放宽一列，容纳键盘整页选区的收尾坐标。
pub(super) fn in_text(ui: &UiState, x: u16, y: u16) -> bool {
    let (ox, oy) = ui.detail.text_origin;
    let (width, height) = ui.detail.text_size;
    width > 0
        && height > 0
        && x >= ox
        && x <= ox.saturating_add(width)
        && y >= oy
        && y < oy.saturating_add(height)
}

fn has_select(ui: &UiState) -> bool {
    ui.selection_anchor
        .zip(ui.selection_end)
        .is_some_and(|(a, b)| a != b && in_text(ui, a.0, a.1) && in_text(ui, b.0, b.1))
}

/// 换对象或关面板时丢掉落在旧正文上的选区；对话区的选区不受影响。
fn drop_detail_selection(ui: &mut UiState) {
    if has_select(ui) {
        ui.selection_anchor = None;
        ui.selection_end = None;
    }
}

/// 详情选区的纯文本：按屏幕坐标从可见行切片，去掉样式，保留换行与缩进。
pub(super) fn selected_text(ui: &UiState) -> Option<String> {
    let (start, end) = ui.selection_anchor.zip(ui.selection_end)?;
    if start == end {
        return None;
    }
    super::frame::selected_text_in(
        &ui.detail.selectable_lines,
        ui.detail.text_origin,
        ui.detail.text_size,
        start,
        end,
    )
    .filter(|text| !text.is_empty())
}

/// Ctrl+Y 的复制内容：有选区复制选区，否则复制整个面板正文（含滚动不可见部分）。
pub(super) fn copy_payload(ui: &UiState) -> Option<String> {
    if let Some(text) = selected_text(ui) {
        return Some(text);
    }
    let width = ui.detail.text_size.0 as usize;
    if !ui.detail.is_open() || width == 0 {
        return None;
    }
    let text = build_lines(ui, width)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

/// 键盘选择模式入口：整页可见正文选中，起点在首行行首、终点在末行行尾。
fn select_visible(ui: &mut UiState) -> bool {
    let (ox, oy) = ui.detail.text_origin;
    let (width, height) = ui.detail.text_size;
    if width == 0 || height == 0 {
        return false;
    }
    ui.selection_anchor = Some((ox, oy));
    ui.selection_end = Some((ox.saturating_add(width), oy.saturating_add(height - 1)));
    true
}

/// ↑↓ 移动选区终点一行，Shift+↑↓ 移动起点；都收敛在可见正文内。
fn adjust_select(ui: &mut UiState, up: bool, move_anchor: bool) {
    let (_, oy) = ui.detail.text_origin;
    let height = ui.detail.text_size.1;
    if height == 0 {
        return;
    }
    let point = if move_anchor {
        &mut ui.selection_anchor
    } else {
        &mut ui.selection_end
    };
    if let Some((x, y)) = *point {
        let y = if up {
            y.saturating_sub(1).max(oy)
        } else {
            y.saturating_add(1).min(oy.saturating_add(height - 1))
        };
        *point = Some((x, y));
    }
}

/// 鼠标在面板区域内滚轮时滚面板；否则返回 false 交给对话流。
pub(super) fn wheel(
    ui: &mut UiState,
    col: u16,
    row: u16,
    kind: ratatui::crossterm::event::MouseEventKind,
) -> bool {
    use ratatui::crossterm::event::MouseEventKind;
    if !ui.detail.is_open()
        || ui.detail.area.is_empty()
        || !ui.detail.area.contains((col, row).into())
    {
        return false;
    }
    match kind {
        MouseEventKind::ScrollUp => ui.detail.scroll_by(super::WHEEL, true),
        MouseEventKind::ScrollDown => ui.detail.scroll_by(super::WHEEL, false),
        _ => {}
    }
    true
}

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState, area: Option<Rect>) {
    let Some(area) = area.filter(|area| !area.is_empty()) else {
        ui.detail.view_h = 0;
        ui.detail.max_scroll = 0;
        ui.detail.area = Rect::default();
        ui.detail.text_origin = (0, 0);
        ui.detail.text_size = (0, 0);
        ui.detail.selectable_lines.clear();
        return;
    };
    ui.detail.area = area;
    frame.render_widget(Clear, area);
    let inner = Rect {
        x: area.x.saturating_add(PAD_X),
        y: area.y.saturating_add(PAD_TOP),
        width: area.width.saturating_sub(PAD_X),
        height: area.height.saturating_sub(PAD_TOP),
    };
    if inner.is_empty() {
        ui.detail.view_h = 0;
        ui.detail.max_scroll = 0;
        ui.detail.text_origin = (0, 0);
        ui.detail.text_size = (0, 0);
        ui.detail.selectable_lines.clear();
        return;
    }
    let text_width = inner.width.saturating_sub(TEXT_RESERVE).max(1) as usize;
    let lines = build_lines(ui, text_width);
    let total = lines.len();
    let height = inner.height as usize;
    let max_scroll = total.saturating_sub(height);
    ui.detail.max_scroll = max_scroll;
    ui.detail.view_h = height;
    ui.detail.scroll = ui.detail.scroll.min(max_scroll);
    let start = ui.detail.scroll;
    let visible: Vec<Line<'static>> = lines.into_iter().skip(start).take(height).collect();
    let text_area = Rect {
        width: inner.width.saturating_sub(TEXT_RESERVE),
        ..inner
    };
    ui.detail.text_origin = (text_area.x, text_area.y);
    ui.detail.text_size = (text_area.width, text_area.height);
    ui.detail.selectable_lines = visible
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    let visible = visible
        .into_iter()
        .enumerate()
        .map(|(at, line)| {
            super::frame::highlight_selection_in(
                ui,
                (text_area.x, text_area.y),
                text_area.width,
                at,
                line,
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible), text_area);
    scrollbar_always(frame, inner, total, start, &ui.palette);
}

fn build_lines(ui: &UiState, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match ui.detail.open.as_ref() {
        Some(Target::Note(name)) => note_lines(ui, name, width, &mut lines),
        Some(Target::Cron(target)) => cron_lines(ui, target, width, &mut lines),
        Some(Target::Task(target)) => task_lines(ui, target, width, &mut lines),
        None => {}
    }
    lines
}

fn title_style(ui: &UiState) -> Style {
    Style::default()
        .fg(ui.palette.accent)
        .add_modifier(Modifier::BOLD)
}

fn body_style(ui: &UiState) -> Style {
    Style::default().fg(ui.palette.body)
}

fn dim_style(ui: &UiState) -> Style {
    Style::default().fg(ui.palette.dim)
}

fn push_text(lines: &mut Vec<Line<'static>>, text: &str, style: Style, width: usize) {
    if text.is_empty() {
        lines.push(Line::default());
        return;
    }
    for row in paint::wrap_spans_hanging(vec![Span::styled(text.to_string(), style)], width.max(1), 0) {
        lines.push(Line::from(row));
    }
}

fn push_markdown(ui: &UiState, lines: &mut Vec<Line<'static>>, text: &str, width: usize) {
    let base = body_style(ui);
    for md in markdown::paint_markdown_with_note_check(ui, text, base, width, false, None) {
        for row in paint::wrap_spans_hanging(md.spans, width.max(1), md.hang) {
            lines.push(Line::from(row));
        }
    }
}

fn push_section(lines: &mut Vec<Line<'static>>, text: &str, ui: &UiState) {
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!("▍{text}"),
        Style::default()
            .fg(ui.palette.accent)
            .add_modifier(Modifier::BOLD),
    )));
}

fn push_indented(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    style: Style,
    indent: usize,
    width: usize,
) {
    let avail = width.saturating_sub(indent).max(1);
    let pad = " ".repeat(indent);
    for row in paint::wrap_spans_hanging(vec![Span::styled(text.to_string(), style)], avail, 0) {
        let mut out = vec![Span::raw(pad.clone())];
        out.extend(row);
        lines.push(Line::from(out));
    }
}

fn note_lines(ui: &UiState, name: &str, width: usize, lines: &mut Vec<Line<'static>>) {
    push_text(lines, &format!("笔记 · {name}"), title_style(ui), width);
    lines.push(Line::default());
    match ui.detail.note_result(name) {
        Some(Ok(text)) => push_markdown(ui, lines, &text.clone(), width),
        Some(Err(error)) => push_text(
            lines,
            &error.clone(),
            Style::default().fg(ui.palette.err),
            width,
        ),
        // 正文还没回填：直说在等 hub，不拿本地盘的结果顶上去。
        None => push_text(
            lines,
            "读取中…（正在向 Hub 请求笔记正文）",
            Style::default().fg(ui.palette.dim),
            width,
        ),
    }
}

fn cron_lines(ui: &UiState, target: &str, width: usize, lines: &mut Vec<Line<'static>>) {
    let Some(item) = ui
        .cron_items
        .iter()
        .find(|item| item.name == target || item.id == target)
    else {
        push_text(lines, &format!("定时任务 · {target}"), title_style(ui), width);
        lines.push(Line::default());
        push_text(
            lines,
            "未找到该定时任务；已向 Hub 请求定时列表，稍候再试。",
            dim_style(ui),
            width,
        );
        return;
    };
    push_text(
        lines,
        &format!("定时任务 · {}", display_or(&item.name, &item.id)),
        title_style(ui),
        width,
    );
    lines.push(Line::default());
    if !item.id.is_empty() {
        push_text(lines, &format!("编号：{}", item.id), dim_style(ui), width);
    }
    let plan = join_nonempty(&[item.human.as_str(), item.expr.as_str(), item.tz.as_str()], " · ");
    if !plan.is_empty() {
        push_text(lines, &format!("计划：{plan}"), body_style(ui), width);
    }
    let status = cron_status_text(item);
    let status_color = if !item.enabled {
        ui.palette.gold
    } else if cron_problem(item).is_some() {
        ui.palette.err
    } else {
        ui.palette.online
    };
    push_text(
        lines,
        &format!("状态：{status}"),
        Style::default().fg(status_color),
        width,
    );
    let next = if item.next_run > 0 {
        crate::ledger::format_ts(item.next_run as u64)
    } else {
        "未排期".to_string()
    };
    push_text(lines, &format!("下次运行：{next}"), dim_style(ui), width);
    let mut where_parts = Vec::new();
    if !item.runner.is_empty() {
        where_parts.push(format!("执行器 {}", item.runner));
    }
    if !item.owner.is_empty() {
        where_parts.push(format!("创建人 {}", item.owner));
    }
    if !where_parts.is_empty() {
        push_text(lines, &where_parts.join(" · "), dim_style(ui), width);
    }
    if item.dry_run {
        push_text(lines, "模式：试跑（不动数据）", dim_style(ui), width);
    }
    if item.fail_streak > 0 {
        push_text(
            lines,
            &format!("连续未推进：{} 轮", item.fail_streak),
            Style::default().fg(ui.palette.err),
            width,
        );
    }
    if !item.paused_reason.is_empty() {
        push_text(
            lines,
            &format!("暂停原因：{}", item.paused_reason),
            Style::default().fg(ui.palette.gold),
            width,
        );
    }
    if !item.goal.trim().is_empty() {
        push_section(lines, "目标", ui);
        push_markdown(ui, lines, item.goal.trim(), width);
    }
    if !item.steps.is_empty() {
        push_section(lines, "步骤", ui);
        for (at, step) in item.steps.iter().enumerate() {
            let text = format!("{}. {}", at + 1, step.trim());
            push_indented(lines, &text, body_style(ui), 2, width);
        }
    }
    push_section(lines, &format!("最近运行（{} 次）", item.runs.len()), ui);
    if item.runs.is_empty() {
        push_text(lines, "暂无运行记录", dim_style(ui), width);
    } else {
        for run in item.runs.iter().rev() {
            for row in cron_run_lines(ui, run, width) {
                lines.push(row);
            }
        }
    }
}

fn cron_run_lines(ui: &UiState, run: &CronRunItem, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    let ms = if run.fired_at > 0 {
        run.fired_at
    } else {
        run.due_at
    };
    let when = if ms > 0 {
        crate::ledger::format_ts(ms as u64)
    } else {
        "未记录时间".to_string()
    };
    let mut text = format!("{when} · {}", cron_run_label(&run.status));
    if !run.trigger.is_empty() {
        text.push_str(&format!(" · {}", cron_trigger(&run.trigger)));
    }
    if !run.task_id.is_empty() {
        text.push_str(&format!(" · 卡 {}", run.task_id));
    }
    let reason = first_line(&run.reason);
    if !reason.is_empty() {
        text.push_str(&format!(" · {reason}"));
    }
    push_indented(&mut rows, &text, body_style(ui), 2, width);
    rows
}

fn task_lines(ui: &UiState, target: &str, width: usize, lines: &mut Vec<Line<'static>>) {
    let cached = ui
        .detail
        .task_detail
        .as_ref()
        .map(|(_, task)| task)
        .filter(|task| task_matches(task, target));
    let record = cached.or_else(|| {
        ui.task_records
            .iter()
            .find(|task| task_matches(task, target))
    });
    let Some(task) = record else {
        push_text(lines, &format!("任务 · {target}"), title_style(ui), width);
        lines.push(Line::default());
        push_text(
            lines,
            "未找到该任务卡；已向 Hub 请求详情，稍候再试。",
            dim_style(ui),
            width,
        );
        return;
    };
    let heading = if task.title.trim().is_empty() {
        format!("任务 · {}", task.id)
    } else {
        format!("任务 · {}", task.title.trim())
    };
    push_text(lines, &heading, title_style(ui), width);
    lines.push(Line::default());
    push_text(lines, &format!("卡号：{}", task.id), dim_style(ui), width);
    let (state_label, state_color) = task_state(ui, task);
    push_text(
        lines,
        &format!("状态：{state_label}"),
        Style::default().fg(state_color),
        width,
    );
    let mut meta = Vec::new();
    if !task.runner.is_empty() {
        meta.push(format!("执行器 {}", task.runner));
    }
    if !task.execution_device.is_empty() {
        meta.push(format!("设备 {}", task.execution_device));
    }
    if !task.source.is_empty() {
        meta.push(format!("来源 {}", task.source));
    }
    if !task.cron.is_empty() {
        meta.push(format!("定时 {}", task.cron));
    }
    if !meta.is_empty() {
        push_text(lines, &meta.join(" · "), dim_style(ui), width);
    }
    let mut times = Vec::new();
    if task.created_ms > 0 {
        times.push(format!("创建 {}", crate::ledger::format_ts(task.created_ms)));
    }
    if task.updated_ms > 0 {
        times.push(format!("更新 {}", crate::ledger::format_ts(task.updated_ms)));
    }
    if !times.is_empty() {
        push_text(lines, &times.join(" · "), dim_style(ui), width);
    }
    let goal = if task.goal.trim().is_empty() {
        task.title.trim()
    } else {
        task.goal.trim()
    };
    if !goal.is_empty() {
        push_section(lines, "目标", ui);
        push_markdown(ui, lines, goal, width);
    }
    if !task.scope_note.trim().is_empty() {
        push_section(lines, "范围与落点", ui);
        push_markdown(ui, lines, task.scope_note.trim(), width);
    }
    if !task.no_go.is_empty() {
        push_section(lines, "禁止事项", ui);
        for item in &task.no_go {
            push_indented(lines, &format!("· {}", item.trim()), body_style(ui), 2, width);
        }
    }
    if !task.external_links.is_empty() {
        push_section(lines, "外部链接", ui);
        for link in &task.external_links {
            let label = if link.label.is_empty() {
                link.r#ref.as_str()
            } else {
                link.label.as_str()
            };
            let text = join_nonempty(&[label, link.open.as_str()], " · ");
            push_indented(lines, &text, body_style(ui), 2, width);
        }
    }
    if !task.steps.is_empty() {
        push_section(lines, &format!("步骤（{}）", task.steps.len()), ui);
        for (at, step) in task.steps.iter().enumerate() {
            push_step(lines, ui, at, step, width);
        }
    } else if !task.todos.is_empty() {
        push_section(lines, &format!("步骤（{}）", task.todos.len()), ui);
        for (at, todo) in task.todos.iter().enumerate() {
            push_todo(lines, ui, at, todo, width);
        }
    }
    push_section(lines, "回执", ui);
    if task.result.trim().is_empty() && task.delivery_result.trim().is_empty() {
        push_text(lines, "暂无回执", dim_style(ui), width);
    } else {
        if !task.result.trim().is_empty() {
            push_text(lines, "执行结果：", dim_style(ui), width);
            push_markdown(ui, lines, task.result.trim(), width);
        }
        if !task.delivery_result.trim().is_empty() {
            if !task.result.trim().is_empty() {
                lines.push(Line::default());
            }
            push_text(lines, "交付结果：", dim_style(ui), width);
            push_markdown(ui, lines, task.delivery_result.trim(), width);
        }
    }
}

fn push_step(
    lines: &mut Vec<Line<'static>>,
    ui: &UiState,
    at: usize,
    step: &TaskStep,
    width: usize,
) {
    let n = if step.n == 0 { at + 1 } else { step.n as usize };
    let label = step_status_label(&step.status);
    let mut head = format!("{n}. {}", step.title.trim());
    if !label.is_empty() {
        head.push_str(&format!(" · {label}"));
    }
    push_indented(lines, &head, body_style(ui), 2, width);
    if !step.agent.is_empty() {
        push_indented(lines, &format!("执行器：{}", step.agent), dim_style(ui), 5, width);
    }
    if !step.summary.trim().is_empty() {
        push_indented(lines, step.summary.trim(), dim_style(ui), 5, width);
    }
    if let Some(note) = &step.no_change {
        push_indented(
            lines,
            &format!("无需改动：{} · 依据：{}", note.reason, note.evidence),
            dim_style(ui),
            5,
            width,
        );
    }
}

fn push_todo(lines: &mut Vec<Line<'static>>, ui: &UiState, at: usize, todo: &Todo, width: usize) {
    let n = todo.n.map(|n| n as usize).unwrap_or(at + 1);
    let label = todo_status_label(&todo.status);
    let mut head = format!("{n}. {}", todo.title.trim());
    if !label.is_empty() {
        head.push_str(&format!(" · {label}"));
    }
    push_indented(lines, &head, body_style(ui), 2, width);
    if !todo.summary.trim().is_empty() {
        push_indented(lines, todo.summary.trim(), dim_style(ui), 5, width);
    }
    if let Some(note) = &todo.no_change {
        push_indented(
            lines,
            &format!("无需改动：{} · 依据：{}", note.reason, note.evidence),
            dim_style(ui),
            5,
            width,
        );
    }
}

fn task_state(ui: &UiState, task: &Task) -> (String, ratatui::style::Color) {
    match TaskStatus::from_name(&task.status) {
        Some(status) => (
            public_state_label(status, task.await_owner).to_string(),
            if task.await_owner {
                ui.palette.gold
            } else if status == TaskStatus::Done {
                ui.palette.online
            } else {
                ui.palette.accent
            },
        ),
        None => (
            if task.status.is_empty() {
                "未知".to_string()
            } else {
                task.status.clone()
            },
            ui.palette.mist,
        ),
    }
}

fn task_matches(task: &Task, target: &str) -> bool {
    task.id == target
        || task.job_id == target
        || task.jobs.iter().any(|job| job == target)
        || task.cron == target
}

fn step_status_label(status: &StepStatus) -> &'static str {
    match status {
        StepStatus::Pending => "待处理",
        StepStatus::Running => "进行中",
        StepStatus::Done => "完成",
        StepStatus::Failed => "失败",
        StepStatus::Skipped => "已跳过",
        StepStatus::NoChange => "无需改动",
    }
}

fn todo_status_label(status: &TodoStatus) -> &'static str {
    match status {
        TodoStatus::Pending => "待处理",
        TodoStatus::InProgress => "进行中",
        TodoStatus::Completed => "完成",
        TodoStatus::Failed => "失败",
        TodoStatus::Skipped => "已跳过",
        TodoStatus::NoChange => "无需改动",
    }
}

fn cron_status_text(item: &CronItem) -> String {
    if !item.enabled {
        return if item.paused_reason.is_empty() {
            "已暂停".to_string()
        } else {
            format!("已暂停（{}）", item.paused_reason)
        };
    }
    if item.runs.iter().any(|run| run.status == "started") {
        return "运行中".to_string();
    }
    if let Some(problem) = cron_problem(item) {
        return format!("有问题（{problem}）");
    }
    "启用".to_string()
}

fn cron_problem(item: &CronItem) -> Option<String> {
    if item.fail_streak > 0 {
        return Some(format!("连续 {} 轮未推进", item.fail_streak));
    }
    let last = item.runs.iter().rev().find(|run| {
        matches!(run.status.as_str(), "failed" | "blocked")
    });
    if let Some(run) = last {
        let reason = first_line(&run.reason);
        let reason = if reason.is_empty() {
            "最近一次运行未推进".to_string()
        } else {
            reason.to_string()
        };
        let reason: String = reason.chars().take(60).collect();
        return Some(reason);
    }
    None
}

fn cron_run_label(status: &str) -> &str {
    match status {
        "ok" => "运行成功（历史）",
        "checked" => "已检查",
        "no_change" => "无变化",
        "progress" => "有推进",
        "blocked" => "受阻",
        "failed" => "失败",
        "started" => "运行中",
        "skipped" => "已跳过",
        "stopped" => "已停止",
        "await_confirm" => "待确认",
        other => other,
    }
}

fn cron_trigger(trigger: &str) -> &str {
    match trigger {
        "schedule" => "按时",
        "catchup" => "补跑",
        "manual" => "手动",
        "dry" => "试跑",
        other => other,
    }
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

fn display_or<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() {
        fallback
    } else {
        value
    }
}

fn join_nonempty(parts: &[&str], sep: &str) -> String {
    parts
        .iter()
        .filter(|part| !part.trim().is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(sep)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::state;

    #[test]
    fn carry_note_follows_open_note_only() {
        let mut ui = state::bare("tester");
        assert_eq!(carry_note(&ui, "问一句"), "问一句");
        open_note(&mut ui, "P-决策板");
        assert_eq!(carry_note(&ui, "问一句"), "#P-决策板 问一句");
        assert_eq!(carry_note(&ui, "#P-决策板 已带"), "#P-决策板 已带");
        assert_eq!(carry_note(&ui, ""), "#P-决策板");
        ui.detail.open = Some(Target::Cron("每日巡检".into()));
        assert_eq!(carry_note(&ui, "问一句"), "问一句");
        ui.detail.close();
        assert_eq!(carry_note(&ui, "问一句"), "问一句");
    }

    #[test]
    fn panel_width_keeps_room_for_transcript() {
        assert_eq!(panel_width(100), 64);
        assert_eq!(panel_width(200), 128);
        assert_eq!(panel_width(300), 192);
        assert_eq!(panel_width(MIN_TOTAL_WIDTH), 34);
        assert!(panel_width(100).saturating_add(MIN_TRANSCRIPT) <= 100);
        assert!(panel_width(MIN_TOTAL_WIDTH).saturating_add(MIN_TRANSCRIPT) <= MIN_TOTAL_WIDTH);
    }

    #[test]
    fn draw_renders_note_and_scrolls_within_panel_area() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut terminal = Terminal::new(TestBackend::new(47, 10)).expect("terminal");
        let mut ui = state::bare("tester");
        ui.input = "正在输入".into();
        ui.cursor = 4;
        open_note(&mut ui, "P-决策板");
        let body = (1..=30)
            .map(|n| format!("第{n}行内容"))
            .collect::<Vec<_>>()
            .join("\n\n");
        ui.detail.seed_note("P-决策板", &body);
        let area = Rect::new(0, 0, 47, 10);
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(area)))
            .expect("draw");
        assert_eq!(ui.detail.area, area);
        assert_eq!(ui.detail.view_h, 9);
        assert!(ui.detail.max_scroll > 0);
        let before = buffer_text(&terminal);
        assert!(before.contains("笔记·P-决策板"), "{before}");
        assert!(before.contains("第1行内容"), "{before}");
        assert_eq!(ui.input, "正在输入");
        assert_eq!(ui.cursor, 4);

        ui.detail.scroll_by(5, false);
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(area)))
            .expect("draw");
        assert_eq!(ui.detail.scroll, 5);
        let after = buffer_text(&terminal);
        assert!(!after.contains("笔记·P-决策板"), "{after}");
        assert_eq!(ui.input, "正在输入");
    }

    #[test]
    fn draw_pads_top_and_sides_without_divider() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut terminal = Terminal::new(TestBackend::new(47, 10)).expect("terminal");
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "正文内容");
        let area = Rect::new(0, 0, 47, 10);
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(area)))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        for x in 0..47 {
            assert_eq!(buffer[(x, 0)].symbol(), " ", "顶部应留 1 个空行");
        }
        for x in 0..4 {
            for y in 0..10 {
                assert_eq!(buffer[(x, y)].symbol(), " ", "左侧应留 4 列");
            }
        }
        for x in 42..46 {
            for y in 1..10 {
                assert_eq!(buffer[(x, y)].symbol(), " ", "正文与滚动条之间应留 4 列空白");
            }
        }
        for y in 1..10 {
            assert_eq!(buffer[(46, y)].symbol(), "│", "最右列应是滚动条");
        }
        assert_eq!(buffer[(4, 1)].symbol(), "笔");
    }

    #[test]
    fn cron_detail_shows_definition_and_latest_run() {
        let mut ui = state::bare("tester");
        ui.cron_items.push(CronItem {
            id: "cron-1".into(),
            name: "每日巡检".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            enabled: true,
            goal: "巡检磁盘与进程".into(),
            steps: vec!["检查磁盘".into(), "检查进程".into()],
            runs: vec![CronRunItem {
                status: "failed".into(),
                trigger: "schedule".into(),
                fired_at: 1_796_562_208_000,
                task_id: "card-9".into(),
                reason: "网络超时".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        open_cron(&mut ui, "每日巡检", None);
        let text: String = build_lines(&ui, 80)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "定时任务 · 每日巡检",
            "计划：每天 03:00 · 0 3 * * * · Asia/Shanghai",
            "目标",
            "巡检磁盘与进程",
            "步骤",
            "检查磁盘",
            "最近运行（1 次）",
            "失败",
            "卡 card-9",
            "网络超时",
        ] {
            assert!(text.contains(expected), "缺「{expected}」：\n{text}");
        }
    }

    #[test]
    fn task_detail_shows_goal_steps_and_receipt() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-1",
            "job_id": "job-1",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "title": "修复面板",
            "status": "done",
            "result": "已修复并通过测试",
            "delivery_result": "提交 abc123",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "恢复右侧详情",
            "steps": [
                {"n": 1, "title": "加面板", "status": "done", "summary": "已加"},
                {"n": 2, "title": "写测试", "status": "no_change", "summary": "",
                 "no_change": {"reason": "已有覆盖", "evidence": "tests::panel"}}
            ]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-1", None);
        let text: String = build_lines(&ui, 80)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "任务 · 修复面板",
            "卡号：card-1",
            "目标",
            "恢复右侧详情",
            "1. 加面板 · 完成",
            "2. 写测试 · 无需改动",
            "无需改动：已有覆盖 · 依据：tests::panel",
            "执行结果：",
            "已修复并通过测试",
            "交付结果：",
            "提交 abc123",
        ] {
            assert!(text.contains(expected), "缺「{expected}」：\n{text}");
        }
    }

    fn draw_panel(ui: &mut UiState, width: u16, height: u16) {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        let area = Rect::new(0, 0, width, height);
        terminal
            .draw(|frame| draw(frame, ui, Some(area)))
            .expect("draw");
    }

    /// 复制出来的必须是纯文本：没有控制符，也没有边框/滚动条字符。
    fn assert_plain(text: &str) {
        assert!(!text.contains('\u{1b}'), "不应带 ANSI 控制符：{text:?}");
        assert!(
            text.chars().all(|c| !c.is_control() || c == '\n'),
            "不应带控制字符：{text:?}"
        );
        for glyph in ['│', '─', '█', '▐', '▌'] {
            assert!(!text.contains(glyph), "不应带边框/滚动条字符：{text:?}");
        }
    }

    fn select_visible_all(ui: &mut UiState) {
        let (ox, oy) = ui.detail.text_origin;
        let (width, height) = ui.detail.text_size;
        ui.selection_anchor = Some((ox, oy));
        ui.selection_end = Some((ox.saturating_add(width), oy.saturating_add(height - 1)));
    }

    #[test]
    fn note_detail_selection_copies_plain_text_with_newlines() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行内容\n\n第二行内容\n\n第三行内容");
        draw_panel(&mut ui, 60, 12);
        select_visible_all(&mut ui);
        let text = selected_text(&ui).expect("应有选区文本");
        assert_plain(&text);
        assert!(text.contains("第一行内容"), "{text}");
        assert!(text.contains("第二行内容"), "{text}");
        assert!(text.contains('\n'), "应保留换行：{text}");
    }

    #[test]
    fn note_detail_partial_drag_copies_only_selected_columns() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行内容");
        draw_panel(&mut ui, 60, 12);
        let (ox, oy) = ui.detail.text_origin;
        let first = ui
            .detail
            .selectable_lines
            .first()
            .cloned()
            .expect("应有可见正文");
        ui.selection_anchor = Some((ox, oy));
        ui.selection_end = Some((ox + 2, oy));
        let text = selected_text(&ui).expect("应有选区文本");
        assert_plain(&text);
        assert!(!text.is_empty() && first.starts_with(&text), "{text}");
        // 选区按终端列算：2 列宽刚好盖住 1 个全角字。
        assert_eq!(text.chars().count(), 1, "{text}");
    }

    #[test]
    fn cron_detail_selection_copies_plain_text() {
        let mut ui = state::bare("tester");
        ui.cron_items.push(CronItem {
            id: "cron-1".into(),
            name: "每日巡检".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            enabled: true,
            goal: "巡检磁盘与进程".into(),
            steps: vec!["检查磁盘".into()],
            ..Default::default()
        });
        open_cron(&mut ui, "每日巡检", None);
        draw_panel(&mut ui, 60, 20);
        select_visible_all(&mut ui);
        let text = selected_text(&ui).expect("应有选区文本");
        assert_plain(&text);
        assert!(text.contains("每日巡检"), "{text}");
        assert!(text.contains("巡检磁盘与进程"), "{text}");
        assert!(text.contains("检查磁盘"), "{text}");
    }

    #[test]
    fn task_detail_selection_copies_plain_text() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-1",
            "job_id": "job-1",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "title": "修复面板",
            "status": "done",
            "result": "已修复并通过测试",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "恢复右侧详情",
            "steps": [{"n": 1, "title": "加面板", "status": "done", "summary": "已加"}]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-1", None);
        draw_panel(&mut ui, 60, 20);
        select_visible_all(&mut ui);
        let text = selected_text(&ui).expect("应有选区文本");
        assert_plain(&text);
        assert!(text.contains("修复面板"), "{text}");
        assert!(text.contains("恢复右侧详情"), "{text}");
        assert!(text.contains("已修复并通过测试"), "{text}");
    }

    #[test]
    fn ctrl_g_selects_visible_and_ctrl_y_copies_it() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行内容\n第二行内容");
        draw_panel(&mut ui, 60, 12);
        let mut copied: Option<String> = None;
        let mut copy = |ui: &mut UiState, text: String, toast: &str| {
            copied = Some(text);
            ui.toast = toast.into();
        };
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            &mut copy
        ));
        assert!(has_select(&ui));
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut copy
        ));
        let text = copied.expect("应复制出文本");
        assert_plain(&text);
        assert!(text.contains("第一行内容"), "{text}");
        assert!(!has_select(&ui), "复制后应清掉选区");
    }

    #[test]
    fn ctrl_y_without_selection_copies_whole_detail_body() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        let body = (1..=40)
            .map(|n| format!("第{n}行内容"))
            .collect::<Vec<_>>()
            .join("\n\n");
        ui.detail.seed_note("P-决策板", &body);
        draw_panel(&mut ui, 60, 12);
        assert!(ui.detail.max_scroll > 0, "正文应超出可见区");
        let mut copied: Option<String> = None;
        let mut copy = |ui: &mut UiState, text: String, toast: &str| {
            copied = Some(text);
            ui.toast = toast.into();
        };
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &mut copy
        ));
        let text = copied.expect("应复制出全文");
        assert_plain(&text);
        assert!(text.contains("第40行内容"), "应含滚动不可见的部分：{text}");
    }

    #[test]
    fn esc_cancels_selection_before_closing_panel() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行内容");
        draw_panel(&mut ui, 60, 12);
        select_visible_all(&mut ui);
        let mut copy = |_: &mut UiState, _: String, _: &str| {};
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut copy
        ));
        assert!(ui.detail.is_open(), "第一次 Esc 只取消选择");
        assert!(!has_select(&ui));
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut copy
        ));
        assert!(!ui.detail.is_open(), "第二次 Esc 关闭面板");
    }

    fn buffer_text(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for y in area.y..area.y.saturating_add(area.height) {
            for x in area.x..area.x.saturating_add(area.width) {
                out.push_str(buffer[(x, y)].symbol());
            }
        }
        out.retain(|c| !c.is_whitespace());
        out
    }
}
