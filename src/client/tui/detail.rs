//! 右侧详情阅读面板：笔记、定时任务与任务卡共用四段阅读骨架
//! （固定顶栏 + 副标题/摘要行 + 目录 + 正文阅读区），不改变对话流和输入框。
//! 面板永远只占右侧一栏，不占满整屏；底栏只在搜索时出现，且只显示搜索状态。

use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use rumi_core::protocol::{
    ClientMsg, CronItem, CronRunItem, StepStatus, Task, TaskStep, Todo, TodoStatus,
};
use crate::ledger::task::{public_state_label, TaskStatus};
use crate::presentation::links::{DictLink, LinkKind};

use super::detail_doc::{self, RenderedLine, TocEntry};
use super::paint::{self, link_cells, scrollbar_always, wrap_spans_links_hanging};
use super::{LinkHit, UiState};

/// 低于这个总宽度就隐藏右侧面板（非全屏模式），把整行留给对话流与输入框。
pub(super) const MIN_TOTAL_WIDTH: u16 = 64;
/// 对话占整行的比例，其余归详情；沿用旧「笔记＋对话」视图的 36/64。
const CHAT_PERCENT: u16 = 36;
const PANEL_MIN: u16 = 30;
const MIN_TRANSCRIPT: u16 = 30;
const PAD_X: u16 = 4;
const PAD_TOP: u16 = 1;
/// 正文与最右列滚动条之间的空白，外加 1 列滚动条。
const TEXT_RESERVE: u16 = PAD_X + 1;
/// 章节数达到这个数才画目录：太短的正文列目录只是占地方。
const TOC_MIN: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Note(String),
    Cron(String),
    Task(String),
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    target: Target,
    scroll: usize,
    toc_open: bool,
    meta_open: bool,
}

#[derive(Clone, Debug)]
struct CachedNote {
    name: String,
    content: Result<String, String>,
    sha256: Option<String>,
    fetched_at: Instant,
    stale: bool,
}

#[derive(Clone, Debug)]
enum ActionKind {
    Back,
    Forward,
    Close,
    ToggleToc,
    JumpLine(usize),
    ToggleMeta,
}

#[derive(Clone, Debug)]
struct ActionHit {
    x: u16,
    y: u16,
    w: u16,
    kind: ActionKind,
}

struct BodyRow {
    rendered: RenderedLine,
    action: Option<ActionKind>,
}

impl BodyRow {
    fn plain(rendered: RenderedLine) -> Self {
        Self {
            rendered,
            action: None,
        }
    }

    fn with_action(rendered: RenderedLine, action: ActionKind) -> Self {
        Self {
            rendered,
            action: Some(action),
        }
    }
}

struct DetailView {
    title: String,
    summary: Option<Line<'static>>,
    body: Vec<BodyRow>,
    toc: Vec<TocEntry>,
}

/// 面板的交互与最后一帧布局；内容本身从 UiState 的缓存/Hub 回填。
pub(super) struct State {
    pub(super) open: Option<Target>,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) view_h: usize,
    pub(super) area: Rect,
    pub(super) body_area: Rect,
    pub(super) link_marks: Vec<LinkHit>,
    pub(super) selectable_lines: Vec<String>,
    /// 详情正文自己的选区：与对话区（`UiState::selection_*`）各自独立，互不跨越。
    pub(super) selection_anchor: Option<(u16, u16)>,
    pub(super) selection_end: Option<(u16, u16)>,
    action_marks: Vec<ActionHit>,
    back_stack: Vec<HistoryEntry>,
    forward_stack: Vec<HistoryEntry>,
    search_active: bool,
    search_query: String,
    search_hits: Vec<usize>,
    search_cursor: usize,
    /// 目录默认展开：打开详情就能直接点锚点，不用先按 t。
    toc_open: bool,
    toc_entries: Vec<TocEntry>,
    meta_open: bool,
    note: Option<CachedNote>,
    task_detail: Option<(String, Task)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: None,
            scroll: 0,
            max_scroll: 0,
            view_h: 0,
            area: Rect::default(),
            body_area: Rect::default(),
            link_marks: Vec::new(),
            selectable_lines: Vec::new(),
            selection_anchor: None,
            selection_end: None,
            action_marks: Vec::new(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            search_active: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_cursor: 0,
            toc_open: true,
            toc_entries: Vec::new(),
            meta_open: false,
            note: None,
            task_detail: None,
        }
    }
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

    /// 面板缓存的笔记正文（Ok 正文 / Err 读不到的原因）。
    pub(super) fn note_result(&self, name: &str) -> Option<&Result<String, String>> {
        self.note
            .as_ref()
            .filter(|cached| cached.name == name)
            .map(|cached| &cached.content)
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
        let _ = self.set_note_with_sha(name, content, None);
    }

    /// 带 sha256 回填笔记正文；sha256 未变时只更新时间戳且保持滚动位置，返回是否变化。
    pub(super) fn set_note_with_sha(
        &mut self,
        name: &str,
        content: Result<String, String>,
        sha256: Option<String>,
    ) -> bool {
        if let Some(existing) = self.note.as_mut().filter(|c| c.name == name) {
            let same_sha = sha256.is_some() && existing.sha256 == sha256;
            let same_ok = matches!((&existing.content, &content), (Ok(a), Ok(b)) if a == b);
            if same_sha || same_ok {
                existing.fetched_at = Instant::now();
                existing.stale = false;
                if sha256.is_some() {
                    existing.sha256 = sha256;
                }
                return false;
            }
        }
        self.note = Some(CachedNote {
            name: name.to_string(),
            content,
            sha256,
            fetched_at: Instant::now(),
            stale: false,
        });
        true
    }

    /// 已缓存的笔记是否到了后台静默校验 sha256 的时机。
    pub(super) fn note_needs_refresh(&self, name: &str, interval: Duration) -> bool {
        self.note.as_ref().is_some_and(|cached| {
            cached.name == name
                && cached.content.is_ok()
                && (cached.stale || cached.fetched_at.elapsed() >= interval)
        })
    }

    /// 标记当前打开的笔记可能需要刷新（如 rumi 回复落屏后），下一轮静默比对 sha256。
    pub(super) fn mark_note_stale(&mut self) {
        if let Some(cached) = self.note.as_mut() {
            if cached.content.is_ok() {
                cached.stale = true;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn seed_note(&mut self, name: &str, body: &str) {
        self.set_note(name, Ok(body.to_string()));
    }

    pub(super) fn apply_task_detail(&mut self, task: &Task) {
        self.task_detail = Some((task.id.clone(), task.clone()));
    }

    pub(super) fn has_toc(&self) -> bool {
        self.toc_entries.len() >= TOC_MIN
    }

    pub(super) fn close(&mut self) {
        self.open = None;
        self.scroll = 0;
        self.max_scroll = 0;
        self.view_h = 0;
        self.area = Rect::default();
        self.body_area = Rect::default();
        self.link_marks.clear();
        self.selectable_lines.clear();
        self.selection_anchor = None;
        self.selection_end = None;
        self.action_marks.clear();
        self.back_stack.clear();
        self.forward_stack.clear();
        self.search_active = false;
        self.search_query.clear();
        self.search_hits.clear();
        self.search_cursor = 0;
        self.toc_open = true;
        self.toc_entries.clear();
        self.meta_open = false;
        self.note = None;
    }

    fn clear_search(&mut self) {
        self.search_active = false;
        self.search_query.clear();
        self.search_hits.clear();
        self.search_cursor = 0;
    }

    fn scroll_by(&mut self, n: usize, up: bool) {
        if up {
            self.scroll = self.scroll.saturating_sub(n);
        } else {
            self.scroll = self.scroll.saturating_add(n).min(self.max_scroll);
        }
    }

    fn jump_to_search_hit(&mut self) {
        if let Some(&line) = self.search_hits.get(self.search_cursor) {
            self.scroll = line.saturating_sub(2).min(self.max_scroll);
        }
    }

    fn step_search(&mut self, forward: bool) {
        if self.search_hits.is_empty() {
            return;
        }
        let len = self.search_hits.len();
        self.search_cursor = if forward {
            (self.search_cursor + 1) % len
        } else {
            (self.search_cursor + len - 1) % len
        };
        self.jump_to_search_hit();
    }
}

/// 详情区宽度：总宽足够的右侧按比例给宽，窄了隐藏。
pub(super) fn panel_width(total: u16) -> u16 {
    let max_by_left = total.saturating_sub(MIN_TRANSCRIPT);
    let desired = total * (100 - CHAT_PERCENT) / 100;
    desired.min(max_by_left).max(PANEL_MIN.min(total))
}

/// 从对话区打开笔记（清空旧跳转栈）。
pub(super) fn open_note(ui: &mut UiState, name: &str) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    ui.detail.back_stack.clear();
    ui.detail.forward_stack.clear();
    switch_target(ui, Target::Note(name.to_string()), None);
}

/// 从对话区打开定时任务（清空旧跳转栈）。
pub(super) fn open_cron(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    ui.detail.back_stack.clear();
    ui.detail.forward_stack.clear();
    switch_target(ui, Target::Cron(target.to_string()), net);
}

/// 从对话区打开任务卡（清空旧跳转栈）。
pub(super) fn open_task(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    ui.detail.back_stack.clear();
    ui.detail.forward_stack.clear();
    switch_target(ui, Target::Task(target.to_string()), net);
}

/// 面板内点击互链跳转：把当前视图压入后退栈，清空前进栈。
pub(super) fn navigate_note(ui: &mut UiState, name: &str) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    let next = Target::Note(name.to_string());
    if ui.detail.open.as_ref() == Some(&next) {
        return;
    }
    push_back_history(&mut ui.detail);
    switch_target(ui, next, None);
}

pub(super) fn navigate_cron(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    let next = Target::Cron(target.to_string());
    if ui.detail.open.as_ref() == Some(&next) {
        return;
    }
    push_back_history(&mut ui.detail);
    switch_target(ui, next, net);
}

pub(super) fn navigate_task(
    ui: &mut UiState,
    target: &str,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    let target = target.trim();
    if target.is_empty() {
        return;
    }
    let next = Target::Task(target.to_string());
    if ui.detail.open.as_ref() == Some(&next) {
        return;
    }
    push_back_history(&mut ui.detail);
    switch_target(ui, next, net);
}

pub(super) fn go_back(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(prev) = ui.detail.back_stack.pop() else {
        return false;
    };
    if let Some(current) = ui.detail.open.clone() {
        ui.detail.forward_stack.push(HistoryEntry {
            target: current,
            scroll: ui.detail.scroll,
            toc_open: ui.detail.toc_open,
            meta_open: ui.detail.meta_open,
        });
    }
    restore_entry(ui, prev, net);
    true
}

pub(super) fn go_forward(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(next) = ui.detail.forward_stack.pop() else {
        return false;
    };
    if let Some(current) = ui.detail.open.clone() {
        ui.detail.back_stack.push(HistoryEntry {
            target: current,
            scroll: ui.detail.scroll,
            toc_open: ui.detail.toc_open,
            meta_open: ui.detail.meta_open,
        });
    }
    restore_entry(ui, next, net);
    true
}

fn push_back_history(detail: &mut State) {
    if let Some(current) = detail.open.clone() {
        detail.back_stack.push(HistoryEntry {
            target: current,
            scroll: detail.scroll,
            toc_open: detail.toc_open,
            meta_open: detail.meta_open,
        });
    }
    detail.forward_stack.clear();
}

fn switch_target(ui: &mut UiState, target: Target, net: Option<&mpsc::Sender<ClientMsg>>) {
    drop_selection(ui);
    request_target_data(ui, &target, net);
    if matches!(target, Target::Note(_)) {
        if ui.detail.open.as_ref() != Some(&target) {
            ui.detail.note = None;
        }
    }
    ui.detail.open = Some(target);
    ui.detail.scroll = 0;
    ui.detail.max_scroll = 0;
    ui.detail.toc_open = true;
    ui.detail.meta_open = false;
    ui.detail.clear_search();
    ui.notice_focus = None;
}

fn restore_entry(ui: &mut UiState, entry: HistoryEntry, net: Option<&mpsc::Sender<ClientMsg>>) {
    drop_selection(ui);
    request_target_data(ui, &entry.target, net);
    if let Target::Note(ref name) = entry.target {
        if !ui.detail.has_note(name) {
            ui.detail.note = None;
        }
    }
    ui.detail.open = Some(entry.target);
    ui.detail.scroll = entry.scroll;
    ui.detail.toc_open = entry.toc_open;
    ui.detail.meta_open = entry.meta_open;
    ui.detail.clear_search();
    ui.notice_focus = None;
}

fn request_target_data(ui: &UiState, target: &Target, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(net) = net else {
        return;
    };
    match target {
        Target::Cron(name) => {
            if !ui
                .cron_items
                .iter()
                .any(|item| item.name == *name || item.id == *name)
            {
                let _ = net.try_send(ClientMsg::Crons);
            }
        }
        Target::Task(id) => {
            let _ = net.try_send(ClientMsg::TaskDetail { id: id.clone() });
        }
        Target::Note(_) => {}
    }
}

/// 面板打开且正在看笔记时，把 #笔记名 带到问话前面；已带则不重复。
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

/// 面板命中时的键盘响应：
/// - 搜索态接管输入（字符 / Backspace / Enter / Esc）
/// - Esc 分级返回：退出搜索 → 清除搜索高亮 → 后退上一篇 → 关闭面板
/// - PgUp / PgDn 滚动正文
/// - 输入框为空时：/ 进入搜索，n/N 搜索跳转，[/] 后退前进，t 目录，i 工程字段
pub(super) fn key(
    ui: &mut UiState,
    key: &ratatui::crossterm::event::KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
    mut copy: impl FnMut(&mut UiState, String, &str),
) -> bool {
    use ratatui::crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    if !ui.detail.is_open() || key.kind == KeyEventKind::Release {
        return false;
    }
    // 选区快捷键先于搜索态：Ctrl+G 选中可见正文，Ctrl+Y 复制选区或全文，选区中 ↑↓ 调整。
    let selecting = has_select(ui);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::SUPER);
    match key.code {
        KeyCode::Char('y' | 'Y') if ctrl => {
            return match copy_payload(ui) {
                Some(text) => {
                    copy(ui, text, "已复制详情正文");
                    drop_selection(ui);
                    true
                }
                None => false,
            };
        }
        KeyCode::Char('g' | 'G') if ctrl => {
            if select_visible(ui) {
                ui.toast =
                    "已选中可见正文：↑↓ 调整 · Shift+↑↓ 移起点 · Ctrl+Y 复制 · Esc 取消".into();
                return true;
            }
            return false;
        }
        KeyCode::Up | KeyCode::Down
            if selecting && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT) =>
        {
            adjust_select(
                ui,
                key.code == KeyCode::Up,
                key.modifiers.contains(KeyModifiers::SHIFT),
            );
            return true;
        }
        _ => {}
    }

    if ui.detail.search_active {
        match key.code {
            KeyCode::Esc => {
                ui.detail.clear_search();
                return true;
            }
            KeyCode::Enter => {
                ui.detail.search_active = false;
                ui.detail.jump_to_search_hit();
                return true;
            }
            KeyCode::Backspace => {
                ui.detail.search_query.pop();
                ui.detail.search_cursor = 0;
                return true;
            }
            KeyCode::PageUp => {
                let step = ui.detail.view_h.max(1);
                ui.detail.scroll_by(step, true);
                return true;
            }
            KeyCode::PageDown => {
                let step = ui.detail.view_h.max(1);
                ui.detail.scroll_by(step, false);
                return true;
            }
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                ui.detail.search_query.push(c);
                ui.detail.search_cursor = 0;
                return true;
            }
            _ => return true,
        }
    }

    if key.code == KeyCode::Char('f') && key.modifiers.contains(KeyModifiers::CONTROL) {
        ui.detail.search_active = true;
        ui.detail.search_query.clear();
        ui.detail.search_cursor = 0;
        return true;
    }

    match key.code {
        KeyCode::Esc => {
            if selecting {
                // 有选区时 Esc 先只取消选择，不动搜索高亮与跳转栈。
                drop_selection(ui);
                ui.toast = "已取消选择".into();
            } else if !ui.detail.search_query.is_empty() {
                ui.detail.clear_search();
            } else if !go_back(ui, net) {
                drop_selection(ui);
                ui.detail.close();
            }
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
        KeyCode::Char('/')
            if ui.input.is_empty()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.search_active = true;
            ui.detail.search_query.clear();
            ui.detail.search_cursor = 0;
            true
        }
        KeyCode::Char('n')
            if ui.input.is_empty()
                && !ui.detail.search_query.is_empty()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.step_search(true);
            true
        }
        KeyCode::Char('N')
            if ui.input.is_empty()
                && !ui.detail.search_query.is_empty()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.step_search(false);
            true
        }
        KeyCode::Char('[')
            if ui.input.is_empty()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            go_back(ui, net)
        }
        KeyCode::Char(']')
            if ui.input.is_empty()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            go_forward(ui, net)
        }
        KeyCode::Char('t')
            if ui.input.is_empty()
                && ui.detail.has_toc()
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.toc_open = !ui.detail.toc_open;
            true
        }
        KeyCode::Char('i')
            if ui.input.is_empty()
                && matches!(ui.detail.open, Some(Target::Task(_) | Target::Cron(_)))
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.meta_open = !ui.detail.meta_open;
            true
        }
        _ => false,
    }
}

/// 点是否落在详情正文区；右边界放宽一列，容纳键盘整页选区的收尾坐标。
pub(super) fn in_text(ui: &UiState, x: u16, y: u16) -> bool {
    let area = ui.detail.body_area;
    !area.is_empty()
        && x >= area.x
        && x <= area.x.saturating_add(area.width)
        && y >= area.y
        && y < area.y.saturating_add(area.height)
}

/// 把一个屏幕坐标收敛进详情正文区：拖选越出面板时选区不跨到对话区。
pub(super) fn clamp_to_text(ui: &UiState, x: u16, y: u16) -> (u16, u16) {
    let area = ui.detail.body_area;
    if area.is_empty() {
        return (x, y);
    }
    (
        x.clamp(area.x, area.x.saturating_add(area.width)),
        y.clamp(area.y, area.y.saturating_add(area.height).saturating_sub(1)),
    )
}

fn has_select(ui: &UiState) -> bool {
    ui.detail
        .selection_anchor
        .zip(ui.detail.selection_end)
        .is_some_and(|(a, b)| a != b && in_text(ui, a.0, a.1) && in_text(ui, b.0, b.1))
}

/// 换对象、跳转或关面板时丢掉落在旧正文上的选区；对话区的选区不受影响。
pub(super) fn drop_selection(ui: &mut UiState) {
    ui.detail.selection_anchor = None;
    ui.detail.selection_end = None;
}

/// 详情选区的纯文本：按屏幕坐标从可见行切片，去掉样式，保留换行与缩进。
pub(super) fn selected_text(ui: &UiState) -> Option<String> {
    let (start, end) = ui.detail.selection_anchor.zip(ui.detail.selection_end)?;
    selected_text_between(ui, start, end)
}

/// 指定屏幕坐标区间内的详情正文纯文本（选区两端相同或区间不在正文内时为 None）。
pub(super) fn selected_text_between(
    ui: &UiState,
    start: (u16, u16),
    end: (u16, u16),
) -> Option<String> {
    if start == end {
        return None;
    }
    let area = ui.detail.body_area;
    super::frame::selected_text_in(
        &ui.detail.selectable_lines,
        (area.x, area.y),
        (area.width, area.height),
        start,
        end,
    )
    .filter(|text| !text.is_empty())
}

/// Ctrl+Y 的复制内容：有选区复制选区，否则复制整个阅读正文（含滚动不可见部分）。
fn copy_payload(ui: &UiState) -> Option<String> {
    if let Some(text) = selected_text(ui) {
        return Some(text);
    }
    let width = ui.detail.body_area.width as usize;
    if !ui.detail.is_open() || width == 0 {
        return None;
    }
    let text = build_view(ui, width)
        .body
        .iter()
        .map(|row| row.rendered.plain.clone())
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim_end().to_string();
    (!text.is_empty()).then_some(text)
}

/// 键盘选择模式入口：整页可见正文选中，起点在首行行首、终点在末行行尾。
fn select_visible(ui: &mut UiState) -> bool {
    let area = ui.detail.body_area;
    if area.is_empty() {
        return false;
    }
    ui.detail.selection_anchor = Some((area.x, area.y));
    ui.detail.selection_end = Some((
        area.x.saturating_add(area.width),
        area.y.saturating_add(area.height - 1),
    ));
    true
}

/// ↑↓ 移动选区终点一行，Shift+↑↓ 移动起点；都收敛在可见正文内。
fn adjust_select(ui: &mut UiState, up: bool, move_anchor: bool) {
    let area = ui.detail.body_area;
    if area.height == 0 {
        return;
    }
    let oy = area.y;
    let height = area.height;
    let point = if move_anchor {
        &mut ui.detail.selection_anchor
    } else {
        &mut ui.detail.selection_end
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

/// 鼠标点击详情面板里的控件（返回/前进/关闭/目录/章节跳转/工程字段折叠）。
pub(super) fn click_action(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    col: u16,
    row: u16,
) -> bool {
    let Some(kind) = ui
        .detail
        .action_marks
        .iter()
        .find(|hit| row == hit.y && col >= hit.x && col < hit.x.saturating_add(hit.w))
        .map(|hit| hit.kind.clone())
    else {
        return false;
    };
    match kind {
        ActionKind::Back => {
            let _ = go_back(ui, net);
        }
        ActionKind::Forward => {
            let _ = go_forward(ui, net);
        }
        ActionKind::Close => {
            drop_selection(ui);
            ui.detail.close();
        }
        ActionKind::ToggleToc => {
            ui.detail.toc_open = !ui.detail.toc_open;
        }
        ActionKind::JumpLine(line) => {
            ui.detail.scroll = line.min(ui.detail.max_scroll);
        }
        ActionKind::ToggleMeta => {
            ui.detail.meta_open = !ui.detail.meta_open;
        }
    }
    true
}

/// 鼠标点击详情正文中的可点链接，返回命中的 DictLink。
pub(super) fn click_link(ui: &UiState, col: u16, row: u16) -> Option<DictLink> {
    ui.detail
        .link_marks
        .iter()
        .find(|hit| row == hit.y && col >= hit.x && col < hit.x.saturating_add(hit.w))
        .map(|hit| hit.link.clone())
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
        ui.detail.body_area = Rect::default();
        ui.detail.link_marks.clear();
        ui.detail.selectable_lines.clear();
        ui.detail.action_marks.clear();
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
        ui.detail.body_area = Rect::default();
        ui.detail.link_marks.clear();
        ui.detail.selectable_lines.clear();
        ui.detail.action_marks.clear();
        return;
    }

    let text_w = inner.width.saturating_sub(TEXT_RESERVE).max(1);
    let text_width = text_w as usize;
    let view = build_view(ui, text_width);
    ui.detail.toc_entries = view.toc;

    // 搜索命中统计
    if ui.detail.search_query.is_empty() {
        ui.detail.search_hits.clear();
        ui.detail.search_cursor = 0;
    } else {
        let needle = ui.detail.search_query.to_lowercase();
        ui.detail.search_hits = view
            .body
            .iter()
            .enumerate()
            .filter(|(_, row)| row.rendered.plain.to_lowercase().contains(&needle))
            .map(|(idx, _)| idx)
            .collect();
        if ui.detail.search_hits.is_empty() {
            ui.detail.search_cursor = 0;
        } else {
            ui.detail.search_cursor = ui
                .detail
                .search_cursor
                .min(ui.detail.search_hits.len() - 1);
        }
    }

    ui.detail.action_marks.clear();
    ui.detail.link_marks.clear();
    ui.detail.selectable_lines.clear();

    // 四段纵向切分：固定顶栏(1) + 副标题摘要(0/1) + 正文阅读区(剩余) + 搜索行(0/1)
    let mut top_y = inner.y;
    let mut remain_h = inner.height;

    // 1. 固定顶栏
    let top_rect = Rect::new(inner.x, top_y, text_w, 1);
    let (top_line, top_actions) = build_top_bar(ui, &view.title, text_width, top_rect.x, top_rect.y);
    frame.render_widget(Paragraph::new(vec![top_line]), top_rect);
    ui.detail.action_marks.extend(top_actions);
    top_y = top_y.saturating_add(1);
    remain_h = remain_h.saturating_sub(1);

    // 2. 副标题 / 状态摘要行（空间足够时固定展示）
    if let Some(summary_line) = view.summary {
        if remain_h >= 3 {
            let sum_rect = Rect::new(inner.x, top_y, text_w, 1);
            frame.render_widget(Paragraph::new(vec![summary_line]), sum_rect);
            top_y = top_y.saturating_add(1);
            remain_h = remain_h.saturating_sub(1);
        }
    }

    // 4. 底栏只在搜索时留一行，且只显示搜索状态：不搜索时整行让给正文，
    //    面板底部不再出现任何操作提示。
    let show_footer = (ui.detail.search_active || !ui.detail.search_query.is_empty())
        && remain_h >= 2;
    let body_h = if show_footer {
        remain_h.saturating_sub(1)
    } else {
        remain_h
    };

    // 3. 正文阅读区
    let total = view.body.len();
    let height = body_h as usize;
    let max_scroll = total.saturating_sub(height);
    ui.detail.max_scroll = max_scroll;
    ui.detail.view_h = height;
    ui.detail.scroll = ui.detail.scroll.min(max_scroll);
    let start = ui.detail.scroll;
    let body_area = Rect::new(inner.x, top_y, text_w, body_h);
    ui.detail.body_area = body_area;

    let current_hit_line = ui.detail.search_hits.get(ui.detail.search_cursor).copied();
    let mut visible_lines: Vec<Line<'static>> = Vec::with_capacity(height);
    for (vis_idx, row) in view.body.into_iter().enumerate().skip(start).take(height) {
        let screen_y = body_area.y.saturating_add((vis_idx - start) as u16);
        ui.detail.selectable_lines.push(row.rendered.plain.clone());
        if let Some(action) = row.action {
            let w = UnicodeWidthStr::width(row.rendered.plain.as_str()).min(text_width) as u16;
            if w > 0 {
                ui.detail.action_marks.push(ActionHit {
                    x: body_area.x,
                    y: screen_y,
                    w,
                    kind: action,
                });
            }
        }
        let linked = paint::LinkedRow {
            spans: row.rendered.spans,
            links: row.rendered.links,
        };
        for (col_off, w, link) in link_cells(&linked) {
            ui.detail.link_marks.push(LinkHit {
                x: body_area.x.saturating_add(col_off),
                y: screen_y,
                w,
                link,
            });
        }
        let mut line = Line::from(linked.spans);
        if !ui.detail.search_query.is_empty() {
            line = highlight_search_line(
                line,
                &ui.detail.search_query,
                current_hit_line == Some(vis_idx),
                &ui.palette,
            );
        }
        line = super::frame::highlight_selection_in(
            ui,
            ui.detail.selection_anchor.zip(ui.detail.selection_end),
            (body_area.x, body_area.y),
            body_area.width,
            vis_idx - start,
            line,
        );
        visible_lines.push(line);
    }
    if !body_area.is_empty() {
        frame.render_widget(Paragraph::new(visible_lines), body_area);
    }

    if show_footer {
        let foot_y = top_y.saturating_add(body_h);
        let foot_rect = Rect::new(inner.x, foot_y, text_w, 1);
        let foot_line = build_footer_bar(ui, text_width);
        frame.render_widget(Paragraph::new(vec![foot_line]), foot_rect);
    }

    scrollbar_always(frame, inner, total, start, &ui.palette);
}

fn build_top_bar(
    ui: &UiState,
    title: &str,
    width: usize,
    x: u16,
    y: u16,
) -> (Line<'static>, Vec<ActionHit>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut actions: Vec<ActionHit> = Vec::new();
    let mut left_used = 0usize;

    let ctrl_style = dim_style(ui);
    if !ui.detail.back_stack.is_empty() {
        let label = "‹ ";
        let w = UnicodeWidthStr::width(label);
        actions.push(ActionHit {
            x: x.saturating_add(left_used as u16),
            y,
            w: w as u16,
            kind: ActionKind::Back,
        });
        spans.push(Span::styled(label.to_string(), ctrl_style));
        left_used += w;
    }
    if !ui.detail.forward_stack.is_empty() {
        let label = "› ";
        let w = UnicodeWidthStr::width(label);
        actions.push(ActionHit {
            x: x.saturating_add(left_used as u16),
            y,
            w: w as u16,
            kind: ActionKind::Forward,
        });
        spans.push(Span::styled(label.to_string(), ctrl_style));
        left_used += w;
    }

    let close_label = "×";
    let right_w = UnicodeWidthStr::width(close_label);
    let show_right = width > left_used + right_w + 6;
    let title_budget = if show_right {
        width.saturating_sub(left_used + right_w + 1)
    } else {
        width.saturating_sub(left_used)
    };
    let shown_title = truncate_to_width(title, title_budget);
    let title_w = UnicodeWidthStr::width(shown_title.as_str());
    spans.push(Span::styled(shown_title, title_style(ui)));
    left_used += title_w;

    if show_right {
        let gap = width.saturating_sub(left_used + right_w);
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
            left_used += gap;
        }

        let close_w = UnicodeWidthStr::width(close_label);
        actions.push(ActionHit {
            x: x.saturating_add(left_used as u16),
            y,
            w: close_w as u16,
            kind: ActionKind::Close,
        });
        spans.push(Span::styled(close_label.to_string(), ctrl_style));
    }

    (Line::from(spans), actions)
}

/// 底栏：只在搜索时出现，只显示搜索状态（查询与命中计数），不带任何操作提示。
fn build_footer_bar(ui: &UiState, width: usize) -> Line<'static> {
    let total = ui.detail.search_hits.len();
    let cur = if total == 0 { 0 } else { ui.detail.search_cursor + 1 };
    let text = if ui.detail.search_active {
        format!("/{}█  ({cur}/{total})", ui.detail.search_query)
    } else {
        format!("搜索 \"{}\" ({cur}/{total})", ui.detail.search_query)
    };
    let color = if ui.detail.search_active {
        ui.palette.accent
    } else {
        ui.palette.gold
    };
    Line::from(Span::styled(
        truncate_to_width(&text, width),
        Style::default().fg(color),
    ))
}

fn build_view(ui: &UiState, width: usize) -> DetailView {
    match ui.detail.open.as_ref() {
        Some(Target::Note(name)) => build_note_view(ui, name, width),
        Some(Target::Cron(target)) => build_cron_view(ui, target, width),
        Some(Target::Task(target)) => build_task_view(ui, target, width),
        None => DetailView {
            title: String::new(),
            summary: None,
            body: Vec::new(),
            toc: Vec::new(),
        },
    }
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

fn push_text(rows: &mut Vec<BodyRow>, text: &str, style: Style, width: usize) {
    if text.is_empty() {
        rows.push(BodyRow::plain(RenderedLine::empty()));
        return;
    }
    for row in wrap_spans_links_hanging(
        vec![Span::styled(text.to_string(), style)],
        vec![None],
        width.max(1),
        0,
    ) {
        rows.push(BodyRow::plain(RenderedLine::from_spans_links(
            row.spans, row.links,
        )));
    }
}

fn push_markdown(ui: &UiState, rows: &mut Vec<BodyRow>, text: &str, width: usize) {
    for line in detail_doc::render_markdown_lines(ui, text, width) {
        rows.push(BodyRow::plain(line));
    }
}

fn push_section(rows: &mut Vec<BodyRow>, text: &str, ui: &UiState) {
    if !rows.is_empty() && !rows.last().is_some_and(|r| r.rendered.plain.is_empty()) {
        rows.push(BodyRow::plain(RenderedLine::empty()));
    }
    rows.push(BodyRow::plain(RenderedLine::from_spans(vec![
        Span::styled(
            "▍".to_string(),
            Style::default()
                .fg(ui.palette.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            text.to_string(),
            Style::default()
                .fg(ui.palette.self_corner)
                .add_modifier(Modifier::BOLD),
        ),
    ])));
}

/// 章节标题 + 一条目录锚点：锚点行号是标题行在正文里的位置（目录块前置后统一后移）。
fn push_section_toc(rows: &mut Vec<BodyRow>, toc: &mut Vec<TocEntry>, text: &str, ui: &UiState) {
    push_section(rows, text, ui);
    toc.push(TocEntry {
        level: 1,
        title: text.to_string(),
        line: rows.len() - 1,
    });
}

/// 沉底的工程字段折叠行：与目录标题同一套记号，目录里也给它一个锚点。
fn push_meta_fold(rows: &mut Vec<BodyRow>, toc: &mut Vec<TocEntry>, label: &str, ui: &UiState) {
    rows.push(BodyRow::plain(RenderedLine::empty()));
    let marker = if ui.detail.meta_open { "▾" } else { "▸" };
    let title = format!("工程字段（{label}）");
    rows.push(BodyRow::with_action(
        RenderedLine::from_spans(vec![Span::styled(
            format!("{marker} {title}"),
            Style::default().fg(ui.palette.accent),
        )]),
        ActionKind::ToggleMeta,
    ));
    toc.push(TocEntry {
        level: 1,
        title,
        line: rows.len() - 1,
    });
}

/// 目录块：标题行 + 各级锚点行 + 一个空行；章节太少时不画。
/// 锚点行号按「正文行号 + 目录块自身高度」换算，折叠与否都算得对。
fn push_toc_block(rows: &mut Vec<BodyRow>, toc: &[TocEntry], ui: &UiState, width: usize) {
    if toc.len() < TOC_MIN {
        return;
    }
    let marker = if ui.detail.toc_open { "▾" } else { "▸" };
    rows.push(BodyRow::with_action(
        RenderedLine::from_spans(vec![Span::styled(
            format!("{marker} 目录（{}）", toc.len()),
            Style::default().fg(ui.palette.accent),
        )]),
        ActionKind::ToggleToc,
    ));
    let toc_offset = if ui.detail.toc_open {
        1 + toc.len() + 1
    } else {
        2
    };
    if ui.detail.toc_open {
        for entry in toc {
            let indent = match entry.level {
                1 => "  ",
                2 => "  · ",
                _ => "    · ",
            };
            let label = truncate_to_width(&format!("{indent}{}", entry.title), width);
            rows.push(BodyRow::with_action(
                RenderedLine::from_spans(vec![Span::styled(label, dim_style(ui))]),
                ActionKind::JumpLine(entry.line + toc_offset),
            ));
        }
    }
    rows.push(BodyRow::plain(RenderedLine::empty()));
}

/// 给已经排好的正文前置目录块（定时任务/任务卡的锚点记在正文行号上）。
fn with_toc(ui: &UiState, rows: Vec<BodyRow>, toc: &[TocEntry], width: usize) -> Vec<BodyRow> {
    if toc.len() < TOC_MIN {
        return rows;
    }
    let mut out = Vec::with_capacity(rows.len() + toc.len() + 2);
    push_toc_block(&mut out, toc, ui, width);
    out.extend(rows);
    out
}

fn push_indented(
    rows: &mut Vec<BodyRow>,
    text: &str,
    style: Style,
    indent: usize,
    width: usize,
) {
    let avail = width.saturating_sub(indent).max(1);
    let pad = " ".repeat(indent);
    for row in wrap_spans_links_hanging(
        vec![Span::styled(text.to_string(), style)],
        vec![None],
        avail,
        0,
    ) {
        let mut spans = vec![Span::raw(pad.clone())];
        let mut links = vec![None];
        spans.extend(row.spans);
        links.extend(row.links);
        rows.push(BodyRow::plain(RenderedLine::from_spans_links(spans, links)));
    }
}

fn build_note_view(ui: &UiState, name: &str, width: usize) -> DetailView {
    let title = format!("笔记 · {name}");
    let mut rows = Vec::new();
    match ui.detail.note_result(name) {
        Some(Ok(text)) => {
            let doc = detail_doc::render_note_doc(ui, name, text, width);
            let summary = doc.frontmatter.summary_text().map(|s| {
                Line::from(Span::styled(truncate_to_width(&s, width), dim_style(ui)))
            });
            let toc = doc.toc;
            push_toc_block(&mut rows, &toc, ui, width);
            for line in doc.lines {
                rows.push(BodyRow::plain(line));
            }
            DetailView {
                title,
                summary,
                body: rows,
                toc,
            }
        }
        Some(Err(error)) => {
            push_text(
                &mut rows,
                error,
                Style::default().fg(ui.palette.err),
                width,
            );
            DetailView {
                title,
                summary: None,
                body: rows,
                toc: Vec::new(),
            }
        }
        None => {
            push_text(
                &mut rows,
                "读取中…（正在向 Hub 请求笔记正文）",
                dim_style(ui),
                width,
            );
            DetailView {
                title,
                summary: None,
                body: rows,
                toc: Vec::new(),
            }
        }
    }
}

fn build_cron_view(ui: &UiState, target: &str, width: usize) -> DetailView {
    let Some(item) = ui
        .cron_items
        .iter()
        .find(|item| item.name == target || item.id == target)
    else {
        let mut rows = Vec::new();
        push_text(
            &mut rows,
            "未找到该定时任务；已向 Hub 请求定时列表，稍候再试。",
            dim_style(ui),
            width,
        );
        return DetailView {
            title: format!("定时任务 · {target}"),
            summary: None,
            body: rows,
            toc: Vec::new(),
        };
    };

    let title = format!("定时任务 · {}", display_or(&item.name, &item.id));
    let status = cron_status_text(item);
    let status_color = if !item.enabled {
        ui.palette.gold
    } else if cron_problem(item).is_some() {
        ui.palette.err
    } else {
        ui.palette.online
    };
    let next = if item.next_run > 0 {
        crate::ledger::format_ts(item.next_run as u64)
    } else {
        "未排期".to_string()
    };
    let summary = Some(Line::from(vec![
        Span::styled(status.clone(), Style::default().fg(status_color)),
        Span::styled(
            truncate_to_width(&format!(" · 下次 {next}"), width.saturating_sub(UnicodeWidthStr::width(status.as_str()))),
            dim_style(ui),
        ),
    ]));

    let mut rows = Vec::new();
    let mut toc = Vec::new();

    // 状态、暂停原因与最近一次结论都已经在摘要行里说清楚了，正文只留成段的章节，
    // 不再在正文顶上重复一遍。
    if !item.goal.trim().is_empty() {
        push_section_toc(&mut rows, &mut toc, "目标", ui);
        push_markdown(ui, &mut rows, item.goal.trim(), width);
    }
    if !item.steps.is_empty() {
        push_section_toc(&mut rows, &mut toc, "步骤", ui);
        for (at, step) in item.steps.iter().enumerate() {
            push_indented(
                &mut rows,
                &format!("{}. {}", at + 1, step.trim()),
                body_style(ui),
                2,
                width,
            );
        }
    }
    push_section_toc(
        &mut rows,
        &mut toc,
        &format!("最近运行（{} 次）", item.runs.len()),
        ui,
    );
    if item.runs.is_empty() {
        push_text(&mut rows, "暂无运行记录", dim_style(ui), width);
    } else {
        for run in item.runs.iter().rev() {
            push_cron_run(&mut rows, ui, run, width);
        }
    }

    // 沉底折叠：工程字段（编号、表达式、执行器、创建人）
    push_meta_fold(&mut rows, &mut toc, "编号 · 计划 · 执行器", ui);
    if ui.detail.meta_open {
        if !item.id.is_empty() {
            push_indented(&mut rows, &format!("编号：{}", item.id), dim_style(ui), 2, width);
        }
        let plan = join_nonempty(
            &[item.human.as_str(), item.expr.as_str(), item.tz.as_str()],
            " · ",
        );
        if !plan.is_empty() {
            push_indented(&mut rows, &format!("计划：{plan}"), dim_style(ui), 2, width);
        }
        let mut where_parts = Vec::new();
        if !item.runner.is_empty() {
            where_parts.push(format!("执行器 {}", item.runner));
        }
        if !item.owner.is_empty() {
            where_parts.push(format!("创建人 {}", item.owner));
        }
        if !where_parts.is_empty() {
            push_indented(&mut rows, &where_parts.join(" · "), dim_style(ui), 2, width);
        }
        if item.dry_run {
            push_indented(&mut rows, "模式：试跑（不动数据）", dim_style(ui), 2, width);
        }
    }

    DetailView {
        title,
        summary,
        body: with_toc(ui, rows, &toc, width),
        toc,
    }
}

fn push_cron_run(rows: &mut Vec<BodyRow>, ui: &UiState, run: &CronRunItem, width: usize) {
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
    let status_style = match run.status.as_str() {
        "failed" | "blocked" => Style::default().fg(ui.palette.err),
        "progress" | "ok" => Style::default().fg(ui.palette.online),
        _ => body_style(ui),
    };
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(format!("{when} · "), dim_style(ui)),
        Span::styled(cron_run_label(&run.status).to_string(), status_style),
    ];
    let mut links: Vec<Option<DictLink>> = vec![None, None, None];
    if !run.trigger.is_empty() {
        spans.push(Span::styled(
            format!(" · {}", cron_trigger(&run.trigger)),
            dim_style(ui),
        ));
        links.push(None);
    }
    if !run.task_id.is_empty() {
        spans.push(Span::styled(" · ".to_string(), dim_style(ui)));
        links.push(None);
        spans.push(Span::styled(
            format!("卡 {}", run.task_id),
            Style::default()
                .fg(ui.palette.mention)
                .add_modifier(Modifier::UNDERLINED),
        ));
        links.push(Some(DictLink {
            kind: LinkKind::Task,
            target: run.task_id.clone(),
        }));
    }
    for wrapped in wrap_spans_links_hanging(spans, links, width.max(1), 4) {
        rows.push(BodyRow::plain(RenderedLine::from_spans_links(
            wrapped.spans,
            wrapped.links,
        )));
    }
    let reason = first_line(&run.reason);
    if !reason.is_empty() {
        let style = if matches!(run.status.as_str(), "failed" | "blocked") {
            Style::default().fg(ui.palette.err)
        } else {
            dim_style(ui)
        };
        push_indented(rows, reason, style, 4, width);
    }
}

fn build_task_view(ui: &UiState, target: &str, width: usize) -> DetailView {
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
        let mut rows = Vec::new();
        push_text(
            &mut rows,
            "未找到该任务卡；已向 Hub 请求详情，稍候再试。",
            dim_style(ui),
            width,
        );
        return DetailView {
            title: format!("任务 · {target}"),
            summary: None,
            body: rows,
            toc: Vec::new(),
        };
    };

    let title = if task.title.trim().is_empty() {
        format!("任务 · {}", task.id)
    } else {
        format!("任务 · {}", task.title.trim())
    };
    let (state_label, state_color) = task_state(ui, task);
    // 摘要只说「现在什么状态、下一步做什么」：回执原文留在正文里，不在这里重复一遍。
    let next_text = task_next_step(task);
    let summary = Some(Line::from(vec![
        Span::styled(state_label.clone(), Style::default().fg(state_color)),
        match &next_text {
            Some(text) => Span::styled(
                truncate_to_width(
                    &format!(" · 下一步 {text}"),
                    width.saturating_sub(UnicodeWidthStr::width(state_label.as_str())),
                ),
                dim_style(ui),
            ),
            None => Span::raw(String::new()),
        },
    ]));

    let mut rows = Vec::new();
    let mut toc = Vec::new();

    // 1. 回执置顶：有就渲染原文，没有就明说暂无，不把空回执甩到正文末尾。
    push_section_toc(&mut rows, &mut toc, "回执", ui);
    let has_delivery = !task.delivery_result.trim().is_empty();
    let has_result = !task.result.trim().is_empty();
    if !has_delivery && !has_result {
        push_text(&mut rows, "暂无回执", dim_style(ui), width);
    } else {
        if has_delivery {
            push_text(&mut rows, "交付结果：", dim_style(ui), width);
            push_markdown(ui, &mut rows, task.delivery_result.trim(), width);
        }
        if has_result {
            if has_delivery {
                rows.push(BodyRow::plain(RenderedLine::empty()));
            }
            push_text(&mut rows, "执行结果：", dim_style(ui), width);
            push_markdown(ui, &mut rows, task.result.trim(), width);
        }
    }

    // 2. 目标、步骤、范围、禁止事项、外部链接
    let goal = if task.goal.trim().is_empty() {
        task.title.trim()
    } else {
        task.goal.trim()
    };
    if !goal.is_empty() {
        push_section_toc(&mut rows, &mut toc, "目标", ui);
        push_markdown(ui, &mut rows, goal, width);
    }
    if !task.steps.is_empty() {
        push_section_toc(&mut rows, &mut toc, &format!("步骤（{}）", task.steps.len()), ui);
        for (at, step) in task.steps.iter().enumerate() {
            push_step(&mut rows, ui, at, step, width);
        }
    } else if !task.todos.is_empty() {
        push_section_toc(&mut rows, &mut toc, &format!("步骤（{}）", task.todos.len()), ui);
        for (at, todo) in task.todos.iter().enumerate() {
            push_todo(&mut rows, ui, at, todo, width);
        }
    }
    if !task.scope_note.trim().is_empty() {
        push_section_toc(&mut rows, &mut toc, "范围与落点", ui);
        push_markdown(ui, &mut rows, task.scope_note.trim(), width);
    }
    if !task.no_go.is_empty() {
        push_section_toc(&mut rows, &mut toc, "禁止事项", ui);
        for item in &task.no_go {
            push_indented(&mut rows, &format!("· {}", item.trim()), body_style(ui), 2, width);
        }
    }
    if !task.external_links.is_empty() {
        push_section_toc(&mut rows, &mut toc, "外部链接", ui);
        for link in &task.external_links {
            let label = if link.label.is_empty() {
                link.r#ref.as_str()
            } else {
                link.label.as_str()
            };
            if link.open.starts_with("http://") || link.open.starts_with("https://") {
                let shown = if label.is_empty() {
                    detail_doc::short_url_label(&link.open)
                } else {
                    format!("{label} ↗")
                };
                let spans = vec![
                    Span::raw("  "),
                    Span::styled(
                        shown,
                        Style::default()
                            .fg(ui.palette.mention)
                            .add_modifier(Modifier::UNDERLINED),
                    ),
                ];
                let links = vec![
                    None,
                    Some(DictLink {
                        kind: LinkKind::Url,
                        target: link.open.clone(),
                    }),
                ];
                for wrapped in wrap_spans_links_hanging(spans, links, width.max(1), 2) {
                    rows.push(BodyRow::plain(RenderedLine::from_spans_links(
                        wrapped.spans,
                        wrapped.links,
                    )));
                }
            } else {
                let text = join_nonempty(&[label, link.open.as_str()], " · ");
                push_indented(&mut rows, &text, body_style(ui), 2, width);
            }
        }
    }

    // 3. 沉底折叠：工程字段（卡号、执行器、设备、来源、时间）
    push_meta_fold(&mut rows, &mut toc, "卡号 · 执行器 · 设备 · 时间", ui);
    if ui.detail.meta_open {
        push_indented(&mut rows, &format!("卡号：{}", task.id), dim_style(ui), 2, width);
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
            push_indented(&mut rows, &meta.join(" · "), dim_style(ui), 2, width);
        }
        let mut times = Vec::new();
        if task.created_ms > 0 {
            times.push(format!("创建 {}", crate::ledger::format_ts(task.created_ms)));
        }
        if task.updated_ms > 0 {
            times.push(format!("更新 {}", crate::ledger::format_ts(task.updated_ms)));
        }
        if !times.is_empty() {
            push_indented(&mut rows, &times.join(" · "), dim_style(ui), 2, width);
        }
    }

    DetailView {
        title,
        summary,
        body: with_toc(ui, rows, &toc, width),
        toc,
    }
}

fn task_next_step(task: &Task) -> Option<String> {
    if task.await_owner {
        return Some("等你拍板".to_string());
    }
    if let Some(step) = task
        .steps
        .iter()
        .find(|s| matches!(s.status, StepStatus::Running | StepStatus::Pending))
    {
        return Some(format!(
            "{} · {}",
            step.title.trim(),
            step_status_label(&step.status)
        ));
    }
    if let Some(todo) = task
        .todos
        .iter()
        .find(|t| matches!(t.status, TodoStatus::InProgress | TodoStatus::Pending))
    {
        return Some(format!(
            "{} · {}",
            todo.title.trim(),
            todo_status_label(&todo.status)
        ));
    }
    None
}

fn push_step(
    rows: &mut Vec<BodyRow>,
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
    push_indented(rows, &head, body_style(ui), 2, width);
    if !step.agent.is_empty() {
        push_indented(rows, &format!("执行器：{}", step.agent), dim_style(ui), 5, width);
    }
    if !step.summary.trim().is_empty() {
        push_indented(rows, step.summary.trim(), dim_style(ui), 5, width);
    }
    if let Some(note) = &step.no_change {
        push_indented(
            rows,
            &format!("无需改动：{} · 依据：{}", note.reason, note.evidence),
            dim_style(ui),
            5,
            width,
        );
    }
}

fn push_todo(rows: &mut Vec<BodyRow>, ui: &UiState, at: usize, todo: &Todo, width: usize) {
    let n = todo.n.map(|n| n as usize).unwrap_or(at + 1);
    let label = todo_status_label(&todo.status);
    let mut head = format!("{n}. {}", todo.title.trim());
    if !label.is_empty() {
        head.push_str(&format!(" · {label}"));
    }
    push_indented(rows, &head, body_style(ui), 2, width);
    if !todo.summary.trim().is_empty() {
        push_indented(rows, todo.summary.trim(), dim_style(ui), 5, width);
    }
    if let Some(note) = &todo.no_change {
        push_indented(
            rows,
            &format!("无需改动：{} · 依据：{}", note.reason, note.evidence),
            dim_style(ui),
            5,
            width,
        );
    }
}

fn highlight_search_line(
    mut line: Line<'static>,
    query: &str,
    is_current: bool,
    palette: &crate::client::theme::Palette,
) -> Line<'static> {
    let needle_chars: Vec<char> = query.to_lowercase().chars().collect();
    if needle_chars.is_empty() {
        return line;
    }
    let mut chars: Vec<(char, Style)> = Vec::new();
    for span in &line.spans {
        for ch in span.content.chars() {
            chars.push((ch, span.style));
        }
    }
    let lower: Vec<char> = chars
        .iter()
        .map(|(ch, _)| ch.to_lowercase().next().unwrap_or(*ch))
        .collect();
    let nlen = needle_chars.len();
    if lower.len() < nlen {
        return line;
    }
    let mut matched = vec![false; chars.len()];
    let mut idx = 0;
    while idx + nlen <= lower.len() {
        if lower[idx..idx + nlen] == needle_chars[..] {
            for flag in &mut matched[idx..idx + nlen] {
                *flag = true;
            }
            idx += nlen;
        } else {
            idx += 1;
        }
    }
    if !matched.iter().any(|&m| m) {
        return line;
    }
    let hi_style = if palette.gold == Color::Reset {
        Style::default().add_modifier(Modifier::REVERSED)
    } else if is_current {
        Style::default()
            .fg(palette.ink)
            .bg(palette.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.ink).bg(palette.gold)
    };
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut cur_style: Option<Style> = None;
    for ((ch, base), is_hit) in chars.into_iter().zip(matched) {
        let st = if is_hit { base.patch(hi_style) } else { base };
        if cur_style == Some(st) {
            buf.push(ch);
        } else {
            if !buf.is_empty() {
                out.push(Span::styled(std::mem::take(&mut buf), cur_style.unwrap()));
            }
            buf.push(ch);
            cur_style = Some(st);
        }
    }
    if !buf.is_empty() {
        out.push(Span::styled(buf, cur_style.unwrap()));
    }
    line.spans = out;
    line
}

fn truncate_to_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn task_state(ui: &UiState, task: &Task) -> (String, Color) {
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
    let last = item
        .runs
        .iter()
        .rev()
        .find(|run| matches!(run.status.as_str(), "failed" | "blocked"));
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
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
    fn draw_renders_fixed_header_and_scrolls_body_within_panel() {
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
        // 不搜索时底栏不占行：顶栏 1 行 + 正文 8 行。
        assert_eq!(ui.detail.view_h, 8);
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
        assert!(after.contains("笔记·P-决策板"), "固定顶栏不随正文滚走：{after}");
        assert!(!after.contains("第1行内容"), "{after}");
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
    fn history_stack_and_graded_esc_work() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-一");
        ui.detail.scroll = 12;
        navigate_note(&mut ui, "P-二");
        assert_eq!(ui.detail.note_name(), Some("P-二"));
        assert_eq!(ui.detail.scroll, 0);

        // 搜索态下第一次 Esc 退出搜索，不退栈
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE), None, |_, _, _| {}));
        assert!(ui.detail.search_active);
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None, |_, _, _| {}));
        assert!(!ui.detail.search_active);
        assert_eq!(ui.detail.note_name(), Some("P-二"));

        // 下一次 Esc 回退到上一篇并恢复滚动位置
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None, |_, _, _| {}));
        assert_eq!(ui.detail.note_name(), Some("P-一"));
        assert_eq!(ui.detail.scroll, 12);

        // ] 前进回 P-二
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE), None, |_, _, _| {}));
        assert_eq!(ui.detail.note_name(), Some("P-二"));

        // 连续两次 Esc：回退 P-一，再关闭面板
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None, |_, _, _| {}));
        assert_eq!(ui.detail.note_name(), Some("P-一"));
        assert!(key(&mut ui, &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), None, |_, _, _| {}));
        assert!(!ui.detail.is_open());
    }

    #[test]
    fn sha256_refresh_preserves_scroll_and_detects_change() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-一");
        assert!(ui.detail.set_note_with_sha("P-一", Ok("v1".into()), Some("aaa".into())));
        ui.detail.scroll = 7;
        assert!(!ui.detail.set_note_with_sha("P-一", Ok("v1".into()), Some("aaa".into())));
        assert_eq!(ui.detail.scroll, 7);
        assert!(ui.detail.set_note_with_sha("P-一", Ok("v2".into()), Some("bbb".into())));
        assert_eq!(ui.detail.scroll, 7);
        assert_eq!(ui.detail.note_result("P-一"), Some(&Ok("v2".into())));
    }

    #[test]
    fn cron_detail_lists_sections_in_toc_and_folds_engineering_meta() {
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
        let view = build_view(&ui, 80);
        assert_eq!(view.title, "定时任务 · 每日巡检");
        // 目录默认展开，锚点与正文里的章节一一对应。
        assert_eq!(
            view.toc
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["目标", "步骤", "最近运行（1 次）", "工程字段（编号 · 计划 · 执行器）"]
        );
        let collapsed: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed.starts_with("▾ 目录（4）"), "{collapsed}");
        assert!(collapsed.contains("巡检磁盘与进程"), "{collapsed}");
        assert!(collapsed.contains("检查磁盘"), "{collapsed}");
        assert!(collapsed.contains("卡 card-9"), "{collapsed}");
        assert!(collapsed.contains("▸ 工程字段"), "{collapsed}");
        assert!(!collapsed.contains("编号：cron-1"), "默认应折叠工程字段：{collapsed}");
        // 状态与最近一次结论只出现在摘要行，正文顶上不再重复一遍。
        assert!(!collapsed.contains("最近结果："), "{collapsed}");

        ui.detail.meta_open = true;
        let expanded: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("编号：cron-1"), "{expanded}");
        assert!(expanded.contains("计划：每天 03:00 · 0 3 * * * · Asia/Shanghai"), "{expanded}");
    }

    #[test]
    fn task_detail_puts_receipt_first_and_folds_meta() {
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
        let view = build_view(&ui, 80);
        assert_eq!(view.title, "任务 · 修复面板");
        assert!(view.toc.len() >= 3, "任务详情也应有目录：{:?}", view.toc);
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let receipt_pos = text.find("交付结果：").expect("receipt");
        let goal_pos = text.find("恢复右侧详情").expect("goal");
        assert!(receipt_pos < goal_pos, "回执应置顶在目标之前：{text}");
        assert!(text.contains("1. 加面板 · 完成"), "{text}");
        assert!(text.contains("2. 写测试 · 无需改动"), "{text}");
        assert!(text.contains("无需改动：已有覆盖 · 依据：tests::panel"), "{text}");
        assert!(!text.contains("卡号：card-1"), "默认应折叠工程字段：{text}");

        ui.detail.meta_open = true;
        let expanded: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("卡号：card-1"), "{expanded}");
    }

    #[test]
    fn empty_receipt_stays_on_top_instead_of_trailing_the_body() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-2",
            "job_id": "job-2",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "title": "还没回执",
            "status": "doing",
            "result": "",
            "delivery_result": "",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "把面板改好",
            "steps": [{"n": 1, "title": "动手", "status": "running"}]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-2", None);
        let text: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let empty_pos = text.find("暂无回执").expect("空回执");
        let goal_pos = text.find("把面板改好").expect("goal");
        assert!(empty_pos < goal_pos, "空回执也应置顶：{text}");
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

    #[test]
    fn toc_is_expanded_by_default_for_notes() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note(
            "P-决策板",
            "# 一\n\n正文一\n\n## 二\n\n正文二\n\n## 三\n\n正文三\n",
        );
        assert!(ui.detail.toc_open, "目录默认展开");
        let text: String = build_view(&ui, 60)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("▾ 目录（3）"), "{text}");
        assert!(text.contains("  一"), "{text}");
        assert!(text.contains("  · 二"), "{text}");
    }

    #[test]
    fn cron_toc_anchor_scrolls_to_its_section() {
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
        draw_panel(&mut ui, 60, 10);
        assert!(ui.detail.max_scroll > 0, "正文应当能滚动");
        let jumps: Vec<(u16, u16, usize)> = ui
            .detail
            .action_marks
            .iter()
            .filter_map(|hit| match hit.kind {
                ActionKind::JumpLine(line) => Some((hit.x, hit.y, line)),
                _ => None,
            })
            .collect();
        assert_eq!(jumps.len(), 4, "四个章节各一个锚点：{jumps:?}");
        // 锚点换算后的行号必须正好落在对应章节标题上。
        let view = build_view(&ui, 51);
        let titles = [
            "目标",
            "步骤",
            "最近运行（1 次）",
            "工程字段（编号 · 计划 · 执行器）",
        ];
        for ((_, _, line), title) in jumps.iter().zip(titles) {
            let row = &view.body[*line];
            assert!(
                row.rendered.plain.contains(title),
                "锚点 {line} 应指向「{title}」，实际是 {:?}",
                row.rendered.plain
            );
        }
        let (x, y, line) = jumps[2];
        assert!(click_action(&mut ui, None, x, y), "点击目录锚点应命中");
        assert_eq!(ui.detail.scroll, line.min(ui.detail.max_scroll));
    }

    #[test]
    fn panel_bottom_has_no_action_hints_and_only_shows_search_state() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        fn bottom_line(ui: &mut UiState) -> String {
            let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("terminal");
            let area = Rect::new(0, 0, 60, 12);
            terminal
                .draw(|frame| draw(frame, ui, Some(area)))
                .expect("draw");
            let buffer = terminal.backend().buffer();
            let body = ui.detail.body_area;
            // 底栏正好落在正文区下面那一行；不搜索时那一行可能已在缓冲区外，按空行算。
            let y = body.y.saturating_add(body.height);
            let mut out = String::new();
            if y < 12 {
                for x in body.x..body.x.saturating_add(body.width) {
                    out.push_str(buffer[(x, y)].symbol());
                }
            }
            out.trim_end().to_string()
        }

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行\n\n第二行");
        // 不搜索：底栏整行让给正文，底部没有任何操作提示。
        let idle = bottom_line(&mut ui);
        assert!(!idle.contains("Esc"), "{idle:?}");
        assert!(!idle.contains("搜索"), "{idle:?}");

        // 搜索中：底栏只显示查询与命中计数，不带按键提示。
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('二'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        let searching = bottom_line(&mut ui);
        // 宽字符在测试缓冲区里占两格，符号之间可能夹一个占位空格，按片段断言。
        assert!(searching.starts_with("/二"), "{searching:?}");
        assert!(searching.contains("█"), "{searching:?}");
        assert!(searching.contains("(1/1)"), "{searching:?}");
        for hint in ["Enter", "Esc", "n/N"] {
            assert!(!searching.contains(hint), "{hint} 不该出现在底栏：{searching:?}");
        }
    }

    #[test]
    fn detail_has_no_fullscreen_toggle_left() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "正文");
        assert!(
            !key(
                &mut ui,
                &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
                None,
                |_, _, _| {}
            ),
            "f 不再是面板按键"
        );
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("terminal");
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(Rect::new(0, 0, 60, 12))))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let mut top = String::new();
        for x in 0..60 {
            top.push_str(buffer[(x, 1)].symbol());
        }
        assert!(!top.contains("全屏"), "{top}");
        assert!(!top.contains("还原"), "{top}");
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
        let area = ui.detail.body_area;
        ui.detail.selection_anchor = Some((area.x, area.y));
        ui.detail.selection_end = Some((
            area.x.saturating_add(area.width),
            area.y.saturating_add(area.height - 1),
        ));
    }

    #[test]
    fn note_detail_marks_body_and_table_cell_links() {
        let mut ui = state::bare("tester");
        ui.note_links = true;
        open_note(&mut ui, "P-入口");
        ui.detail.seed_note(
            "P-入口",
            "正文 [入口](rumi-note:P-目标) 结束\n\n| 列 | 链接 |\n| --- | --- |\n| a | [表内](rumi-note:P-表内) |\n",
        );
        draw_panel(&mut ui, 80, 24);
        for target in ["P-目标", "P-表内"] {
            let hit = ui
                .detail
                .link_marks
                .iter()
                .find(|m| m.link.target == target)
                .unwrap_or_else(|| panic!("{target} 应有命中区"));
            // 命中区内的每一列都能点中同一个链接。
            for col in hit.x..hit.x.saturating_add(hit.w) {
                assert_eq!(
                    click_link(&ui, col, hit.y).map(|link| link.target),
                    Some(target.to_string()),
                    "列 {col} 应命中 {target}"
                );
            }
        }
    }

    #[test]
    fn cron_and_task_details_mark_links_in_body() {
        let mut ui = state::bare("tester");
        ui.note_links = true;
        ui.cron_items.push(CronItem {
            id: "cron-1".into(),
            name: "每日巡检".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            enabled: true,
            goal: "巡检 [入口](rumi-note:P-目标)".into(),
            steps: vec!["检查磁盘".into()],
            ..Default::default()
        });
        open_cron(&mut ui, "每日巡检", None);
        draw_panel(&mut ui, 80, 24);
        let cron_hit = ui
            .detail
            .link_marks
            .iter()
            .find(|m| m.link.target == "P-目标")
            .unwrap_or_else(|| panic!("定时详情正文链接应有命中区"));
        assert_eq!(
            click_link(&ui, cron_hit.x, cron_hit.y).map(|link| link.target),
            Some("P-目标".to_string())
        );

        let mut ui = state::bare("tester");
        ui.note_links = true;
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-1",
            "job_id": "job-1",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "title": "修复面板",
            "status": "done",
            "result": "已修复",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "恢复 [入口](rumi-note:P-目标)",
            "steps": [{"n": 1, "title": "加面板", "status": "done", "summary": "已加"}]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-1", None);
        draw_panel(&mut ui, 80, 24);
        let task_hit = ui
            .detail
            .link_marks
            .iter()
            .find(|m| m.link.target == "P-目标")
            .unwrap_or_else(|| panic!("任务详情正文链接应有命中区"));
        assert_eq!(
            click_link(&ui, task_hit.x, task_hit.y).map(|link| link.target),
            Some("P-目标".to_string())
        );
    }

    #[test]
    fn detail_selection_does_not_read_transcript_selection() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "详情正文内容");
        draw_panel(&mut ui, 60, 12);
        let body = ui.detail.body_area;
        // 对话区选区不产生详情文本。
        ui.selection_anchor = Some((body.x, body.y));
        ui.selection_end = Some((body.x.saturating_add(body.width), body.y + 1));
        assert!(selected_text(&ui).is_none(), "对话区选区不应被详情读取");
        // 详情自己的选区只取详情正文。
        ui.detail.selection_anchor = Some((body.x, body.y));
        ui.detail.selection_end = Some((body.x.saturating_add(body.width), body.y));
        let text = selected_text(&ui).expect("详情应有选区文本");
        assert!(text.contains("详情正文内容"), "{text}");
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
        let body = ui.detail.body_area;
        let (ox, oy) = (body.x, body.y);
        let first = ui
            .detail
            .selectable_lines
            .first()
            .cloned()
            .expect("应有可见正文");
        ui.detail.selection_anchor = Some((ox, oy));
        ui.detail.selection_end = Some((ox + 2, oy));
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
        // 名称在固定顶栏，不在可选正文里；正文应含目标与步骤。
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
        // 标题在固定顶栏；正文应含目标与回执。
        assert!(text.contains("恢复右侧详情"), "{text}");
        assert!(text.contains("已修复并通过测试"), "{text}");
    }

    #[test]
    fn ctrl_g_selects_visible_and_ctrl_y_copies_it() {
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
            None,
            &mut copy
        ));
        assert!(has_select(&ui));
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            None,
            &mut copy
        ));
        let text = copied.expect("应复制出文本");
        assert_plain(&text);
        assert!(text.contains("第一行内容"), "{text}");
        assert!(!has_select(&ui), "复制后应清掉选区");
    }

    #[test]
    fn ctrl_y_without_selection_copies_whole_detail_body() {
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
            None,
            &mut copy
        ));
        let text = copied.expect("应复制出全文");
        assert_plain(&text);
        assert!(text.contains("第40行内容"), "应含滚动不可见的部分：{text}");
    }

    #[test]
    fn esc_cancels_selection_before_closing_panel() {
        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行内容");
        draw_panel(&mut ui, 60, 12);
        select_visible_all(&mut ui);
        let mut copy = |_: &mut UiState, _: String, _: &str| {};
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
            &mut copy
        ));
        assert!(ui.detail.is_open(), "第一次 Esc 只取消选择");
        assert!(!has_select(&ui));
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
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
