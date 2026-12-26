//! 右侧详情阅读面板：笔记、定时任务与任务卡共用三段阅读骨架
//! （标题层 + 元信息层 + 正文层；正文可带左侧目录窄栏），不改变对话流和输入框。
//! 面板只占右侧一栏（顶开时对话区压暗作背景）；目录是独立窄栏，不与正文并排混成第二个文字列。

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
/// 目录改成左侧窄栏：正文列宽低于这个值就隐藏（窄屏不挤占正文）。
const TOC_SIDEBAR_MIN_TEXT: usize = 66;
/// 目录栏与正文之间的空隙：1 列空白 + 1 列竖直分隔线 + 1 列空白。
const TOC_GAP: usize = 3;
const TOC_COL_MIN: usize = 16;
const TOC_COL_MAX: usize = 22;
/// 正文最大阅读列宽：约一屏六成，与对话页回复和清单的宽屏上限一致。
const READ_WIDTH_MAX: usize = 96;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Note(String),
    Cron(String),
    Task(String),
    ActiveTasks(super::StatusBadgeKind),
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    target: Target,
    scroll: usize,
    toc_open: bool,
    meta_open: bool,
    steps_open: bool,
    prompt_open: bool,
    receipt_open: bool,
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
    JumpLine(usize),
    ToggleMeta,
    ToggleSteps,
    TogglePrompt,
    ToggleReceipt,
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
    kind_tag: &'static str,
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
    /// 目录默认展开：打开详情就能直接点锚点，不用先按 t。
    toc_open: bool,
    toc_entries: Vec<TocEntry>,
    meta_open: bool,
    steps_open: bool,
    prompt_open: bool,
    receipt_open: bool,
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
            toc_open: true,
            toc_entries: Vec::new(),
            meta_open: false,
            steps_open: false,
            prompt_open: false,
            receipt_open: false,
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
        self.toc_open = true;
        self.toc_entries.clear();
        self.meta_open = false;
        self.steps_open = false;
        self.prompt_open = false;
        self.receipt_open = false;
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

/// 从底栏三枚徽标（等你决定 / 需要看看 / 在办）打开右侧任务清单（清空旧跳转栈）。
pub(super) fn open_active_tasks(ui: &mut UiState, focus: super::StatusBadgeKind) {
    ui.detail.back_stack.clear();
    ui.detail.forward_stack.clear();
    switch_target(ui, Target::ActiveTasks(focus), None);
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

fn capture_history(detail: &State, target: Target) -> HistoryEntry {
    HistoryEntry {
        target,
        scroll: detail.scroll,
        toc_open: detail.toc_open,
        meta_open: detail.meta_open,
        steps_open: detail.steps_open,
        prompt_open: detail.prompt_open,
        receipt_open: detail.receipt_open,
    }
}

pub(super) fn go_back(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(prev) = ui.detail.back_stack.pop() else {
        return false;
    };
    if let Some(current) = ui.detail.open.clone() {
        let entry = capture_history(&ui.detail, current);
        ui.detail.forward_stack.push(entry);
    }
    restore_entry(ui, prev, net);
    true
}

pub(super) fn go_forward(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) -> bool {
    let Some(next) = ui.detail.forward_stack.pop() else {
        return false;
    };
    if let Some(current) = ui.detail.open.clone() {
        let entry = capture_history(&ui.detail, current);
        ui.detail.back_stack.push(entry);
    }
    restore_entry(ui, next, net);
    true
}

fn push_back_history(detail: &mut State) {
    if let Some(current) = detail.open.clone() {
        let entry = capture_history(detail, current);
        detail.back_stack.push(entry);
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
    ui.detail.steps_open = false;
    ui.detail.prompt_open = false;
    ui.detail.receipt_open = false;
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
    ui.detail.steps_open = entry.steps_open;
    ui.detail.prompt_open = entry.prompt_open;
    ui.detail.receipt_open = entry.receipt_open;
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
        Target::Note(_) | Target::ActiveTasks(_) => {}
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
/// - Esc 分级返回：取消选择 → 后退上一篇 → 关闭面板
/// - PgUp / PgDn 滚动正文
/// - 输入框为空时：[/] 后退前进，t 目录，i 工程字段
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
    // 选区快捷键先于其它面板按键：Ctrl+G 选中可见正文，Ctrl+Y 复制选区或全文，选区中 ↑↓ 调整。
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

    match key.code {
        KeyCode::Esc => {
            if selecting {
                // 有选区时 Esc 先只取消选择，不动跳转栈。
                drop_selection(ui);
                ui.toast = "已取消选择".into();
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
                && matches!(ui.detail.open, Some(Target::Cron(_) | Target::Task(_)))
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.meta_open = !ui.detail.meta_open;
            true
        }
        KeyCode::Char('s')
            if ui.input.is_empty()
                && matches!(ui.detail.open, Some(Target::Task(_)))
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.steps_open = !ui.detail.steps_open;
            true
        }
        KeyCode::Char('g')
            if ui.input.is_empty()
                && matches!(ui.detail.open, Some(Target::Task(_) | Target::Cron(_)))
                && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            ui.detail.prompt_open = !ui.detail.prompt_open;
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
        ActionKind::JumpLine(line) => {
            ui.detail.scroll = line.min(ui.detail.max_scroll);
        }
        ActionKind::ToggleMeta => {
            ui.detail.meta_open = !ui.detail.meta_open;
        }
        ActionKind::ToggleSteps => {
            ui.detail.steps_open = !ui.detail.steps_open;
        }
        ActionKind::TogglePrompt => {
            ui.detail.prompt_open = !ui.detail.prompt_open;
        }
        ActionKind::ToggleReceipt => {
            ui.detail.receipt_open = !ui.detail.receipt_open;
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
    // 先按整幅宽度排一次拿目录项；目录改走左侧窄栏后正文列宽另算，再重排一次。
    let mut view = build_view(ui, text_width);
    let toc_sidebar = view.toc.len() >= TOC_MIN
        && ui.detail.toc_open
        && text_width >= TOC_SIDEBAR_MIN_TEXT;
    let toc_w = if toc_sidebar {
        toc_column_width(text_width)
    } else {
        0
    };
    let toc_take = if toc_sidebar { toc_w + TOC_GAP } else { 0 };
    let body_x = inner.x.saturating_add(toc_take as u16);
    let body_w = text_width
        .saturating_sub(toc_take)
        .min(READ_WIDTH_MAX)
        .max(1);
    if body_w != text_width {
        view = build_view(ui, body_w);
    }
    ui.detail.toc_entries = view.toc.clone();

    ui.detail.action_marks.clear();
    ui.detail.link_marks.clear();
    ui.detail.selectable_lines.clear();

    // CRAP 纵向分组：
    //   标题组：主标题(1) + 元信息摘要(0/1) — 紧靠成组
    //   分隔：极淡横线 + 一行空白 — 与正文拉开明确距离
    //   正文区：剩余高度（末尾保留 1 行呼吸空隙）；目录窄栏只占正文区左侧
    let mut top_y = inner.y;
    let mut remain_h = inner.height;

    // 1. 固定顶栏
    let top_rect = Rect::new(inner.x, top_y, text_w, 1);
    let (top_line, top_actions) = build_top_bar(
        ui,
        view.kind_tag,
        &view.title,
        text_width,
        top_rect.x,
        top_rect.y,
    );
    frame.render_widget(Paragraph::new(vec![top_line]), top_rect);
    ui.detail.action_marks.extend(top_actions);
    top_y = top_y.saturating_add(1);
    remain_h = remain_h.saturating_sub(1);

    // 2. 元信息行（日期 + 摘要）：紧跟标题、整体压灰，与标题同一亲密组
    if let Some(summary_line) = view.summary {
        if remain_h >= 3 {
            let sum_rect = Rect::new(inner.x, top_y, text_w, 1);
            let clipped = Line::from(paint::clip_spans(summary_line.spans, text_width));
            frame.render_widget(Paragraph::new(vec![clipped]), sum_rect);
            top_y = top_y.saturating_add(1);
            remain_h = remain_h.saturating_sub(1);
        }
    }

    // 2.5 头部与正文之间的极淡分割线（固定在正文区外，选区复制不会带入横线）
    if remain_h >= 3 {
        let rule_rect = Rect::new(inner.x, top_y, text_w, 1);
        let rule_line = Line::from(Span::styled(
            "─".repeat(text_width),
            Style::default()
                .fg(ui.palette.dim)
                .add_modifier(Modifier::DIM),
        ));
        frame.render_widget(Paragraph::new(vec![rule_line]), rule_rect);
        top_y = top_y.saturating_add(1);
        remain_h = remain_h.saturating_sub(1);
    }

    // 2.6 头部与正文之间再留 1 行空白：标题组与正文的分组间距
    if remain_h >= 2 {
        top_y = top_y.saturating_add(1);
        remain_h = remain_h.saturating_sub(1);
    }

    // 4. 没有底栏：整行高度都留给正文。
    let body_h = remain_h;
    // 正文末尾补 1 行呼吸留白，滚到底时表格底边或末行不顶在面板最底。
    if !view.body.is_empty()
        && !view.body.last().is_some_and(|r| r.rendered.plain.is_empty())
    {
        view.body.push(BodyRow::plain(RenderedLine::empty()));
    }

    // 3. 正文阅读区
    let total = view.body.len();
    let height = body_h as usize;
    let max_scroll = total.saturating_sub(height);
    ui.detail.max_scroll = max_scroll;
    ui.detail.view_h = height;
    ui.detail.scroll = ui.detail.scroll.min(max_scroll);
    let start = ui.detail.scroll;
    let toc = view.toc;
    if toc_sidebar {
        draw_toc_sidebar(
            frame, ui, inner.x, top_y, toc_w, body_h as usize, &toc, start,
        );
    }
    let body_area = Rect::new(body_x, top_y, body_w as u16, body_h);
    ui.detail.body_area = body_area;

    let mut visible_lines: Vec<Line<'static>> = Vec::with_capacity(height);
    for (vis_idx, row) in view.body.into_iter().enumerate().skip(start).take(height) {
        let screen_y = body_area.y.saturating_add((vis_idx - start) as u16);
        ui.detail.selectable_lines.push(row.rendered.plain.clone());
        if let Some(action) = row.action {
            let w = UnicodeWidthStr::width(row.rendered.plain.as_str()).min(body_w) as u16;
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

    scrollbar_always(frame, inner, total, start, &ui.palette);
}

/// 目录栏宽：随正文列宽成比例，钳在 16–22 列，既不抢地也不把章节名截得太早。
fn toc_column_width(text_width: usize) -> usize {
    (text_width / 4).clamp(TOC_COL_MIN, TOC_COL_MAX)
}

/// 滚动高亮：取视口顶那一行所在的章节，滚到那节就亮那节。
fn current_toc_index(toc: &[TocEntry], scroll: usize) -> Option<usize> {
    // 当前章节＝视口顶那一行所在的章节；视口还没到第一节时算第一节。
    // 不再往后探视口四分之一：任务卡的分区很短，探头往下一点就跳到后面的折叠行，
    // 开篇明明在看「01 结论」却高亮「任务说明」。
    toc.iter().rposition(|entry| entry.line <= scroll)
}

/// 左侧目录窄栏：题头「目录」+ 每个章节一行，当前章节用强调色和左侧标记高亮。
/// 目录项只用灰字／强调色，不加下划线，与正文的蓝色下划线链接区分开。
#[allow(clippy::too_many_arguments)]
fn draw_toc_sidebar(
    frame: &mut Frame,
    ui: &mut UiState,
    x: u16,
    y: u16,
    width: usize,
    height: usize,
    toc: &[TocEntry],
    scroll: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let dim = Style::default().fg(ui.palette.dim);
    let accent = Style::default()
        .fg(ui.palette.accent)
        .add_modifier(Modifier::BOLD);
    let header = Style::default()
        .fg(ui.palette.dim)
        .add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height);
    lines.push(Line::from(Span::styled("目录".to_string(), header)));

    let rows = height - 1;
    let current = current_toc_index(toc, scroll);
    let min_level = toc.iter().map(|entry| entry.level).min().unwrap_or(1);
    let mut first = 0usize;
    if rows > 0 {
        if let Some(cur) = current {
            if cur >= rows {
                first = cur + 1 - rows;
            }
        }
    }
    for (idx, entry) in toc.iter().enumerate().skip(first).take(rows) {
        let is_current = current == Some(idx);
        let indent = (entry.level.saturating_sub(min_level) as usize).min(2);
        let avail = width.saturating_sub(1 + indent);
        let label = paint::fit(&entry.title, avail);
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(3);
        spans.push(Span::styled(
            if is_current { "▍" } else { " " }.to_string(),
            if is_current { accent } else { dim },
        ));
        if indent > 0 {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        spans.push(Span::styled(
            label,
            if is_current { accent } else { dim },
        ));
        lines.push(Line::from(spans));
        let row_y = y.saturating_add(1 + (idx - first) as u16);
        ui.detail.action_marks.push(ActionHit {
            x,
            y: row_y,
            w: width as u16,
            kind: ActionKind::JumpLine(entry.line),
        });
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(x, y, width as u16, height as u16),
    );
    // 目录栏与正文之间的一列竖线，只占正文区高度。
    let rule_x = x.saturating_add(width as u16 + 1);
    let rule_lines = vec![Line::from(Span::styled("│".to_string(), dim)); height];
    frame.render_widget(Paragraph::new(rule_lines), Rect::new(rule_x, y, 1, height as u16));
}

fn build_top_bar(
    ui: &UiState,
    kind_tag: &str,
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
    let total_title_budget = if show_right {
        width.saturating_sub(left_used + right_w + 1)
    } else {
        width.saturating_sub(left_used)
    };

    // 类型微标：笔记、任务卡、清单、定时用同一枚强调色小徽章，类型一眼认得出；
    // 主标题强对比粗体，主次分明。
    let mut title_budget = total_title_budget;
    if !kind_tag.is_empty() {
        let badge = kind_tag.to_string();
        let badge_w = UnicodeWidthStr::width(badge.as_str());
        if total_title_budget > badge_w + 5 {
            spans.push(Span::styled(
                badge,
                Style::default()
                    .fg(ui.palette.ink)
                    .bg(ui.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
            left_used += badge_w + 1;
            title_budget = total_title_budget.saturating_sub(badge_w + 1);
        }
    }

    let shown_title = paint::fit(title, title_budget);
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

fn build_view(ui: &UiState, width: usize) -> DetailView {
    match ui.detail.open.as_ref() {
        Some(Target::Note(name)) => build_note_view(ui, name, width),
        Some(Target::Cron(target)) => build_cron_view(ui, target, width),
        Some(Target::Task(target)) => build_task_view(ui, target, width),
        Some(Target::ActiveTasks(focus)) => build_active_tasks_view(ui, *focus, width),
        None => DetailView {
            kind_tag: "",
            title: String::new(),
            summary: None,
            body: Vec::new(),
            toc: Vec::new(),
        },
    }
}

fn title_style(ui: &UiState) -> Style {
    Style::default()
        .fg(ui.palette.self_corner)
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
    let lines = detail_doc::render_markdown_lines(ui, text, width);
    // 面板注入的正文以小节标题开头时，标题和它上面那一行（折叠行/分区标题）之间
    // 留一行空白，不然标题就贴在上一行上了。
    if lines
        .first()
        .is_some_and(|line| line.spans.first().is_some_and(|span| span.content == "▍"))
    {
        pad_blank_rows(rows, 1);
    }
    for line in lines {
        rows.push(BodyRow::plain(line));
    }
}

/// 面板分区之间的空白行数：比正文里的小节标题（1 行）宽，用垂直间距表达
/// 「这是页面骨架，不是正文里作者写的小节」。
const SECTION_GAP: usize = 2;

/// 面板自己分区的序号：与笔记页章节同一套记号（▍01 / ▍02 …）。
#[derive(Default)]
struct SectionSerial(usize);

impl SectionSerial {
    fn next(&mut self) -> String {
        self.0 += 1;
        format!("{:02}", self.0)
    }
}

/// 把尾部的空白行补到 `blanks` 行（已多于它不动）。
fn pad_blank_rows(rows: &mut Vec<BodyRow>, blanks: usize) {
    if rows.is_empty() {
        return;
    }
    let mut have = 0usize;
    for row in rows.iter().rev() {
        if row.rendered.plain.is_empty() {
            have += 1;
        } else {
            break;
        }
    }
    for _ in have..blanks {
        rows.push(BodyRow::plain(RenderedLine::empty()));
    }
}

fn push_section(rows: &mut Vec<BodyRow>, text: &str, ui: &UiState) {
    pad_blank_rows(rows, 1);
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

/// 面板自己的章节：序号与笔记页章节同款（▍01 结论），两行空白把它压过正文里的小节标题；
/// 锚点行号就是标题行在正文里的位置（目录改左侧窄栏，不再占正文行）。
fn push_section_toc(
    rows: &mut Vec<BodyRow>,
    toc: &mut Vec<TocEntry>,
    text: &str,
    ui: &UiState,
    serial: &mut SectionSerial,
) {
    let no = serial.next();
    let title = text.to_string();
    pad_blank_rows(rows, SECTION_GAP);
    let accent = Style::default()
        .fg(ui.palette.accent)
        .add_modifier(Modifier::BOLD);
    rows.push(BodyRow::plain(RenderedLine::from_spans(vec![
        Span::styled("▍".to_string(), accent),
        Span::styled(format!("{no} "), accent),
        Span::styled(
            title.clone(),
            Style::default()
                .fg(ui.palette.self_corner)
                .add_modifier(Modifier::BOLD),
        ),
    ])));
    toc.push(TocEntry {
        level: 1,
        title: format!("{no} {title}"),
        line: rows.len() - 1,
    });
}

/// 折叠行 + 目录锚点：折叠行也是面板导航的一部分，目录里能看到自己身处哪一段。
/// `toc_title` 给目录里的短名：正文折叠行带字数/步数，目录栏窄，直接用会截断。
fn push_fold_row_toc(
    rows: &mut Vec<BodyRow>,
    toc: &mut Vec<TocEntry>,
    open: bool,
    label: String,
    toc_title: &str,
    action: ActionKind,
    ui: &UiState,
) {
    push_fold_row(rows, open, label, action, ui);
    toc.push(TocEntry {
        level: 1,
        title: toc_title.to_string(),
        line: rows.len() - 1,
    });
}

/// 沉底的工程字段折叠行：与其它折叠行同一套样式，目录里给它一个短锚点。
fn push_meta_fold(rows: &mut Vec<BodyRow>, toc: &mut Vec<TocEntry>, label: &str, ui: &UiState) {
    push_fold_row_toc(
        rows,
        toc,
        ui.detail.meta_open,
        format!("工程字段（{label}）"),
        "工程字段",
        ActionKind::ToggleMeta,
        ui,
    );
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
    let title = name.to_string();
    let mut rows = Vec::new();
    match ui.detail.note_result(name) {
        Some(Ok(text)) => {
            let doc = detail_doc::render_note_doc(ui, name, text, width);
            let summary = doc
                .frontmatter
                .summary_text()
                .map(|s| Line::from(Span::styled(s, dim_style(ui))));
            let toc = doc.toc;
            for line in doc.lines {
                rows.push(BodyRow::plain(line));
            }
            DetailView {
                kind_tag: "笔记",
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
                kind_tag: "笔记",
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
                kind_tag: "笔记",
                title,
                summary: None,
                body: rows,
                toc: Vec::new(),
            }
        }
    }
}

/// 任务说明短于此阈值且不与标题重复时直接展示；更长的任务书默认折叠，不抢首屏。
const TASK_GOAL_INLINE_LINES: usize = 3;
const TASK_GOAL_INLINE_WIDTH: usize = 160;

fn push_fold_row(
    rows: &mut Vec<BodyRow>,
    open: bool,
    label: String,
    action: ActionKind,
    ui: &UiState,
) {
    if !rows.is_empty() && !rows.last().is_some_and(|r| r.rendered.plain.is_empty()) {
        rows.push(BodyRow::plain(RenderedLine::empty()));
    }
    let marker = if open { "▾" } else { "▸" };
    rows.push(BodyRow::with_action(
        RenderedLine::from_spans(vec![
            Span::styled(format!("{marker} "), Style::default().fg(ui.palette.accent)),
            Span::styled(label, Style::default().fg(ui.palette.mist)),
        ]),
        action,
    ));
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
            kind_tag: "定时",
            title: target.to_string(),
            summary: None,
            body: rows,
            toc: Vec::new(),
        };
    };

    let title = display_or(&item.name, &item.id).to_string();
    let status = cron_status_text(item);
    let status_color = if !item.enabled {
        ui.palette.gold
    } else if cron_problem(item).is_some() {
        ui.palette.err
    } else {
        ui.palette.online
    };
    let schedule_label = cron_human_schedule(item);
    let next = if item.next_run > 0 {
        crate::ledger::format_ts(item.next_run as u64)
    } else {
        "未排期".to_string()
    };
    let mut tail_parts = Vec::new();
    if !schedule_label.is_empty() {
        tail_parts.push(schedule_label);
    }
    tail_parts.push(format!("下次 {next}"));
    let tail = format!(" · {}", tail_parts.join(" · "));
    let summary = Some(Line::from(vec![
        Span::styled(status.clone(), Style::default().fg(status_color)),
        Span::styled(
            paint::fit(
                &tail,
                width.saturating_sub(UnicodeWidthStr::width(status.as_str())),
            ),
            dim_style(ui),
        ),
    ]));

    let mut rows = Vec::new();
    let mut toc = Vec::new();
    let mut serial = SectionSerial::default();

    // 定时只负责触发：先给用户看它关联到哪件事，不在这里复述任务正文或步骤。
    push_section_toc(&mut rows, &mut toc, "触发对象", ui, &mut serial);
    let linked = item.runs.iter().rev().find_map(|run| {
        if run.task_id.is_empty() {
            return None;
        }
        let task = ui.task_records.iter().find(|task| task.id == run.task_id);
        Some((run.task_id.as_str(), task))
    });
    match linked {
        Some((task_id, Some(task))) => {
            let title = if task.title.trim().is_empty() {
                task_id
            } else {
                task.title.trim()
            };
            let shown = crate::clip_head(first_line(title), 48);
            let state = task_state_summary(ui, task);
            let spans = vec![
                Span::raw("  "),
                Span::styled(
                    shown,
                    Style::default()
                        .fg(ui.palette.mention)
                        .add_modifier(Modifier::UNDERLINED),
                ),
                Span::styled(format!(" · {state}"), dim_style(ui)),
            ];
            let links = vec![
                None,
                Some(DictLink {
                    kind: LinkKind::Task,
                    target: task_id.to_string(),
                }),
                None,
            ];
            for wrapped in wrap_spans_links_hanging(spans, links, width.max(1), 2) {
                rows.push(BodyRow::plain(RenderedLine::from_spans_links(
                    wrapped.spans,
                    wrapped.links,
                )));
            }
            if let Some(deferred) = task.deferred.as_ref() {
                if deferred.next_check_at_ms > 0 {
                    push_indented(
                        &mut rows,
                        &format!("下次自动检查 {}", crate::ledger::format_ts(deferred.next_check_at_ms)),
                        dim_style(ui),
                        2,
                        width,
                    );
                }
            }
            let summary = task_display_conclusion(task.conclusion.trim());
            if !summary.is_empty() {
                push_indented(
                    &mut rows,
                    &crate::clip_head(first_line(&summary), 120),
                    dim_style(ui),
                    2,
                    width,
                );
            }
        }
        Some((task_id, None)) => {
            let spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!("最近触发产生的事项 {task_id}"),
                    Style::default()
                        .fg(ui.palette.mention)
                        .add_modifier(Modifier::UNDERLINED),
                ),
            ];
            let links = vec![
                None,
                Some(DictLink {
                    kind: LinkKind::Task,
                    target: task_id.to_string(),
                }),
            ];
            for wrapped in wrap_spans_links_hanging(spans, links, width.max(1), 2) {
                rows.push(BodyRow::plain(RenderedLine::from_spans_links(
                    wrapped.spans,
                    wrapped.links,
                )));
            }
        }
        None => push_text(
            &mut rows,
            "按计划独立执行一次，不绑定长期事项。",
            body_style(ui),
            width,
        ),
    }

    // 下半段：最近运行记录紧随其后。
    push_section_toc(
        &mut rows,
        &mut toc,
        &format!("最近运行（{} 次）", item.runs.len()),
        ui,
        &mut serial,
    );
    if item.runs.is_empty() {
        push_text(&mut rows, "暂无运行记录", dim_style(ui), width);
    } else {
        for run in item.runs.iter().rev() {
            push_cron_run(&mut rows, ui, run, width);
        }
    }

    // 底部默认折叠：触发器的工程字段和原始说明，主视图只保留触发与最近运行。
    push_meta_fold(&mut rows, &mut toc, "触发说明 · 编号 · 计划 · 执行器", ui);
    if ui.detail.meta_open {
        let goal = item.goal.trim();
        if !goal.is_empty() {
            push_indented(&mut rows, "触发说明：", dim_style(ui), 2, width);
            push_markdown(ui, &mut rows, goal, width);
        }
        if !item.steps.is_empty() {
            push_indented(&mut rows, "原执行步骤：", dim_style(ui), 2, width);
            for (at, step) in item.steps.iter().enumerate() {
                let trimmed = step.trim();
                let text = if trimmed.starts_with(&format!("{}.", at + 1)) {
                    trimmed.to_string()
                } else {
                    format!("{}. {trimmed}", at + 1)
                };
                push_indented(&mut rows, &text, dim_style(ui), 4, width);
            }
        }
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
        kind_tag: "定时",
        title,
        summary,
        body: rows,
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
        let label = match ui.task_records.iter().find(|task| task.id == run.task_id) {
            Some(task) => {
                let title = if task.title.trim().is_empty() {
                    run.task_id.as_str()
                } else {
                    task.title.trim()
                };
                format!("{} · {}", crate::clip_head(first_line(title), 24), task_state_summary(ui, task))
            }
            None => format!("事项 {}", run.task_id),
        };
        spans.push(Span::styled(
            label,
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

/// 清单阅读宽度上限：与对话页 rumi 回复的宽屏上限一致。
const LIST_READ_WIDTH: usize = 96;

/// 清单条目标题：收成一行干净短标题。
/// 开头若是一段带引号的路径，路径只是素材，真正要做的事在引号之后，就改用后面那句；
/// 再取第一个句末标点前的那句，并去掉外层引号。是否超宽由调用方按行宽截断。
fn list_item_title(title: &str) -> String {
    let mut s = first_line(title).trim().to_string();
    let quotes = [('"', '"'), ('“', '”'), ('「', '」'), ('\'', '\'')];
    for (open, close) in quotes {
        if let Some(rest) = s.strip_prefix(open) {
            if let Some(close_at) = rest.find(close) {
                let quoted = &rest[..close_at];
                let tail = rest[close_at + close.len_utf8()..].trim();
                if quoted.contains('/') && !tail.is_empty() {
                    s = tail.to_string();
                }
                break;
            }
        }
    }
    let s = short_title_sentence(&s);
    s.trim_matches(|c| matches!(c, '"' | '“' | '”' | '「' | '」' | '\''))
        .trim()
        .to_string()
}

fn build_active_tasks_view(
    ui: &UiState,
    focus: super::StatusBadgeKind,
    width: usize,
) -> DetailView {
    let mut decisions: Vec<&Task> = Vec::new();
    let mut blocked_tasks: Vec<&Task> = Vec::new();
    let mut incomplete_tasks: Vec<&Task> = Vec::new();
    let mut interrupted_tasks: Vec<&Task> = Vec::new();
    let mut active_tasks: Vec<&Task> = Vec::new();
    for task in &ui.task_records {
        match super::status::classify_background_task(task) {
            Some(super::StatusBadgeKind::Decision) => decisions.push(task),
            Some(super::StatusBadgeKind::Attention) => {
                // 需要看看的每条都必须按同一原因落进一组，计数由分组长度算出；
                // 不允许底栏有数、点开清单却丢掉某类。
                match super::status::attention_reason(task) {
                    Some(super::status::AttentionReason::Blocked) => blocked_tasks.push(task),
                    Some(super::status::AttentionReason::Incomplete) => {
                        incomplete_tasks.push(task)
                    }
                    Some(super::status::AttentionReason::Interrupted) => {
                        interrupted_tasks.push(task)
                    }
                    None => {}
                }
            }
            Some(super::StatusBadgeKind::Active) => active_tasks.push(task),
            None => {}
        }
    }
    let decision_total = decisions.len();
    let attention_total =
        blocked_tasks.len() + incomplete_tasks.len() + interrupted_tasks.len();
    let active_total = active_tasks.len();

    let title = match focus {
        super::StatusBadgeKind::Decision => "等你决定".to_string(),
        super::StatusBadgeKind::Attention => "需要看看".to_string(),
        super::StatusBadgeKind::Active => "在办".to_string(),
    };

    let err_style = Style::default()
        .fg(ui.palette.err)
        .add_modifier(Modifier::BOLD);
    let mut summary_spans = Vec::new();
    let mut push_summary = |text: String, style: Style| {
        if !summary_spans.is_empty() {
            summary_spans.push(Span::styled(" · ", dim_style(ui)));
        }
        summary_spans.push(Span::styled(text, style));
    };
    if decision_total > 0 {
        push_summary(
            format!("等你决定 {}", decision_total),
            super::status::decision_style(ui),
        );
    }
    if attention_total > 0 {
        push_summary(format!("需要看看 {}", attention_total), err_style);
    }
    if active_total > 0 {
        push_summary(
            format!("在办 {}", active_total),
            Style::default().fg(ui.palette.summary),
        );
    }
    if summary_spans.is_empty() {
        summary_spans.push(Span::styled("当前没有在办的事", dim_style(ui)));
    }
    let summary = Some(Line::from(summary_spans));

    // 阅读宽度与对话页 rumi 回复同一上限：宽屏下不横拉满屏。
    let width = width.min(LIST_READ_WIDTH);

    let mut rows = Vec::new();
    // group 是本组分组头的名字：次级信息行不再复读它。
    let push_list = |rows: &mut Vec<BodyRow>, items: &[&Task], group: &str| {
        for (idx, task) in items.iter().enumerate() {
            if idx > 0 {
                rows.push(BodyRow::plain(RenderedLine::empty()));
            }
            let raw_title = if !task.title.trim().is_empty() {
                task.title.trim()
            } else if !task.goal.trim().is_empty() {
                task.goal.trim()
            } else {
                task.id.as_str()
            };
            // 与任务详情页同一套短标题：取目标句、去冗余前缀，再收成单行。
            let mut item_title = list_item_title(&task_goal_title(raw_title, task.goal.trim()));
            if item_title.is_empty() {
                item_title = task.id.clone();
            }
            let link = Some(DictLink {
                kind: LinkKind::Task,
                target: task.id.clone(),
            });
            // 高对比标题色的单行标题，不加下划线；点击仍靠标题上的任务链接跳详情。
            let (title_spans, title_links) = fit_spans_links_one_line(
                vec![
                    Span::styled("• ".to_string(), dim_style(ui)),
                    Span::styled(item_title, title_style(ui)),
                ],
                vec![None, link],
                width.max(1),
            );
            rows.push(BodyRow::plain(RenderedLine::from_spans_links(
                title_spans,
                title_links,
            )));

            // 次级信息行：主状态（与组名重复不写）→ 情况标签 → 耗时 → 进展。
            let (state_label, state_color) = task_state(ui, task);
            let mut meta_spans = vec![Span::raw("  ".to_string())];
            let mut meta_styles_used = false;
            let mut push_meta = |text: String, style: Style| {
                if meta_styles_used {
                    meta_spans.push(Span::styled(" · ", dim_style(ui)));
                }
                meta_spans.push(Span::styled(text, style));
                meta_styles_used = true;
            };
            if state_label != group {
                push_meta(state_label, Style::default().fg(state_color));
            }
            for label in task_situation_labels(task) {
                if label != group {
                    push_meta(label.to_string(), task_situation_style(ui, label));
                }
            }
            if let Some(dur) = active_task_elapsed(task) {
                push_meta(dur, dim_style(ui));
            }
            if !task.steps.is_empty() || !task.todos.is_empty() {
                let progress = first_line(&task_progress_summary(task)).to_string();
                if !progress.is_empty() {
                    push_meta(progress, dim_style(ui));
                }
            }
            if group == "上次中断" {
                let clean_result = strip_task_protocol(task.result.trim());
                let reason = first_line(&clean_result).to_string();
                if !reason.is_empty() {
                    push_meta(reason, Style::default().fg(ui.palette.err));
                }
            }
            if meta_styles_used {
                let meta_links = vec![None; meta_spans.len()];
                let (meta_spans, meta_links) =
                    fit_spans_links_one_line(meta_spans, meta_links, width.max(1));
                rows.push(BodyRow::plain(RenderedLine::from_spans_links(
                    meta_spans,
                    meta_links,
                )));
            }
        }
    };

    let show_decision = focus == super::StatusBadgeKind::Decision;
    let show_attention = focus == super::StatusBadgeKind::Attention;
    let show_active = focus == super::StatusBadgeKind::Active;
    let empty = (show_decision && decisions.is_empty())
        || (show_attention && attention_total == 0)
        || (show_active && active_tasks.is_empty());
    if empty {
        let msg = match focus {
            super::StatusBadgeKind::Decision => "当前没有等你决定的事。",
            super::StatusBadgeKind::Attention => "当前没有需要看看的事。",
            super::StatusBadgeKind::Active => "当前没有在办的事。",
        };
        push_text(&mut rows, msg, dim_style(ui), width);
    } else {
        if show_decision && !decisions.is_empty() {
            push_section(&mut rows, "等你决定", ui);
            push_list(&mut rows, &decisions, "等你决定");
        }
        if show_attention && !blocked_tasks.is_empty() {
            push_section(&mut rows, "受阻", ui);
            push_list(&mut rows, &blocked_tasks, "受阻");
        }
        if show_attention && !incomplete_tasks.is_empty() {
            push_section(&mut rows, "有一步没做成", ui);
            push_list(&mut rows, &incomplete_tasks, "有一步没做成");
        }
        if show_attention && !interrupted_tasks.is_empty() {
            push_section(&mut rows, "上次中断", ui);
            push_list(&mut rows, &interrupted_tasks, "上次中断");
        }
        if show_active && !active_tasks.is_empty() {
            push_section(&mut rows, "在办", ui);
            push_list(&mut rows, &active_tasks, "在办");
        }
    }

    DetailView {
        kind_tag: "清单",
        title,
        summary,
        body: rows,
        toc: Vec::new(),
    }
}

fn active_task_elapsed(task: &Task) -> Option<String> {
    if let Some(dur) = task_duration_label(task) {
        return Some(dur);
    }
    if task.created_ms > 0 {
        let now = rumi_core::protocol::now_ms();
        if now > task.created_ms {
            return Some(format_duration_ms(now - task.created_ms));
        }
    }
    None
}


/// 任务卡正文里的机制协议标记：只在展示时隐藏，不改账本里保存的原文。
const TASK_PROTOCOL_MARKERS: [&str; 3] = ["RUMI_SELFCHECK", "RUMI_CONCLUSION", "RUMI_COMMIT"];

fn earliest_task_protocol(text: &str) -> Option<(usize, usize)> {
    TASK_PROTOCOL_MARKERS
        .iter()
        .filter_map(|marker| text.find(marker).map(|idx| (idx, marker.len())))
        .min_by_key(|(idx, _)| *idx)
}

/// 从 `start` 处的开括号找到配对的闭括号末尾（忽略 JSON 字符串里的括号）。
fn task_protocol_balanced_end(src: &str, start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in src[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            continue;
        }
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(start + offset + ch.len_utf8());
            }
        }
    }
    None
}

fn task_protocol_skip_gap(text: &str, mut at: usize) -> usize {
    loop {
        let rest = &text[at..];
        let skipped = rest.trim_start_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, ':' | '：' | '`')
        });
        let next = at + (rest.len() - skipped.len());
        if next == at {
            return at;
        }
        at = next;
    }
}

fn task_protocol_payload_line_end(text: &str, marker_start: usize, marker_len: usize) -> usize {
    let mut at = marker_start + marker_len;
    at = task_protocol_skip_gap(text, at);
    for prefix in ["json", "todos"] {
        if text[at..].starts_with(prefix) {
            let after = at + prefix.len();
            if text[after..].starts_with(|ch: char| {
                ch.is_whitespace() || matches!(ch, ':' | '：' | '`' | '{' | '[')
            }) {
                at = task_protocol_skip_gap(text, after);
            }
        }
    }
    let payload_end = if text[at..].starts_with('{') {
        task_protocol_balanced_end(text, at, '{', '}').unwrap_or(text.len())
    } else if text[at..].starts_with('[') {
        task_protocol_balanced_end(text, at, '[', ']').unwrap_or(text.len())
    } else {
        text[at..]
            .find('\n')
            .map(|offset| at + offset)
            .unwrap_or(text.len())
    };
    text[payload_end..]
        .find('\n')
        .map(|offset| payload_end + offset + 1)
        .unwrap_or(text.len())
}

fn remove_trailing_opening_fence(out: &mut String) -> bool {
    let trimmed_len = out.trim_end().len();
    let line_start = out[..trimmed_len].rfind('\n').map(|idx| idx + 1).unwrap_or(0);
    let line = out[line_start..trimmed_len].trim();
    if line == "```" || line == "```json" {
        out.truncate(line_start);
        return true;
    }
    false
}

/// 隐藏回显中的 `RUMI_SELFCHECK` / `RUMI_CONCLUSION` / `RUMI_COMMIT` 协议块，保留正文。
/// 协议原文仍完整保存在账本里，这里只生成给人看的文本。
fn strip_task_protocol(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((idx, marker_len)) = earliest_task_protocol(rest) {
        let before = &rest[..idx];
        let line_start = before.rfind('\n').map(|pos| pos + 1).unwrap_or(0);
        let prefix = &before[line_start..];
        let trimmed_prefix = prefix.trim_start();
        let has_fence_on_marker_line = trimmed_prefix.starts_with("```");
        let opens_fence_above = if trimmed_prefix.is_empty() {
            remove_trailing_opening_fence(&mut out)
        } else {
            false
        };
        if has_fence_on_marker_line || trimmed_prefix.is_empty() {
            out.push_str(&before[..line_start]);
        } else {
            out.push_str(&before[..idx]);
        }
        let after = task_protocol_payload_line_end(rest, idx, marker_len);
        let mut remainder = &rest[after..];
        if has_fence_on_marker_line || opens_fence_above {
            let trimmed = remainder.trim_start_matches([' ', '\t']);
            if trimmed.starts_with("```") {
                let line_end = trimmed
                    .find('\n')
                    .map(|offset| offset + 1)
                    .unwrap_or(trimmed.len());
                let closing = trimmed[..line_end].trim();
                if closing.chars().all(|ch| ch == '`') {
                    let consumed = remainder.len() - trimmed.len() + line_end;
                    remainder = &remainder[consumed..];
                }
            }
        }
        if !out.is_empty()
            && !out.ends_with('\n')
            && !remainder.is_empty()
            && !remainder.starts_with('\n')
        {
            out.push('\n');
        }
        rest = remainder;
    }
    out.push_str(rest);
    let mut lines: Vec<&str> = Vec::new();
    let mut previous_blank = false;
    for line in out.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            if !previous_blank {
                lines.push("");
            }
            previous_blank = true;
        } else {
            lines.push(line);
            previous_blank = false;
        }
    }
    lines.join("\n").trim().to_string()
}

fn comparable_task_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 结论已经单独显示在顶部；详细经过里若原文又原样写了一遍，展示时去掉重复。
fn remove_duplicate_task_conclusion(text: &str, conclusion: &str) -> String {
    let wanted = comparable_task_text(conclusion);
    if wanted.is_empty() {
        return text.trim().to_string();
    }
    let without_paragraphs = text
        .split("\n\n")
        .filter(|paragraph| comparable_task_text(paragraph) != wanted)
        .collect::<Vec<_>>()
        .join("\n\n");
    without_paragraphs
        .lines()
        .filter(|line| comparable_task_text(line) != wanted)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn task_display_text(text: &str, conclusion: &str) -> String {
    let stripped = strip_task_protocol(text);
    remove_duplicate_task_conclusion(&stripped, conclusion)
}

fn task_display_conclusion(text: &str) -> String {
    strip_task_protocol(text)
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
            kind_tag: "任务",
            title: target.to_string(),
            summary: None,
            body: rows,
            toc: Vec::new(),
        };
    };

    // 1. 头部：清洗冗余前缀，绝不与副标题/正文三连复读。
    let raw_title = if task.title.trim().is_empty() {
        task.id.as_str()
    } else {
        task.title.trim()
    };
    let title = task_goal_title(raw_title, task.goal.trim());
    let (state_label, state_color) = task_state(ui, task);

    // 副标题：主状态（在办/等你决定/已结束）→ 具体情况标签 → 耗时/步数/设备。
    let mut meta_parts = Vec::new();
    if let Some(dur) = task_duration_label(task) {
        meta_parts.push(dur);
    }
    if !task.steps.is_empty() {
        meta_parts.push(format!("{} 步", task.steps.len()));
    } else if !task.todos.is_empty() {
        meta_parts.push(format!("{} 项", task.todos.len()));
    }
    if !task.execution_device.is_empty() {
        meta_parts.push(short_device_label(&task.execution_device));
    }
    let mut summary_spans = vec![Span::styled(
        state_label.clone(),
        Style::default().fg(state_color),
    )];
    for label in task_situation_labels(task) {
        summary_spans.push(Span::styled(" · ", dim_style(ui)));
        summary_spans.push(Span::styled(
            label.to_string(),
            task_situation_style(ui, label),
        ));
    }
    if !meta_parts.is_empty() {
        summary_spans.push(Span::styled(
            paint::fit(
                &format!(" · {}", meta_parts.join(" · ")),
                width.saturating_sub(UnicodeWidthStr::width(state_label.as_str()) + 4),
            ),
            dim_style(ui),
        ));
    }
    let summary = Some(Line::from(summary_spans));

    let mut rows = Vec::new();
    let mut toc = Vec::new();
    let mut serial = SectionSerial::default();
    if let Some(deferred) = task.deferred.as_ref() {
        push_section_toc(&mut rows, &mut toc, "自动复查", ui, &mut serial);
        let next = if deferred.next_check_at_ms > 0 {
            crate::ledger::format_ts(deferred.next_check_at_ms)
        } else {
            "未排期".to_string()
        };
        push_text(&mut rows, &format!("下次自动检查：{next}"), body_style(ui), width);
        let mut schedule = vec![format!("已复查 {} 次", deferred.attempts)];
        if deferred.max_checks > 0 {
            schedule.push(format!("最多 {} 次", deferred.max_checks));
        }
        if deferred.interval_ms > 0 {
            schedule.push(format!("大约每 {} 一次", format_duration_ms(deferred.interval_ms)));
        }
        if let Some(deadline) = deferred.deadline_ms {
            schedule.push(format!("最晚 {}", crate::ledger::format_ts(deadline)));
        }
        push_text(&mut rows, &schedule.join(" · "), dim_style(ui), width);
        let waiting = deferred.done_when.trim();
        if !waiting.is_empty() {
            push_text(
                &mut rows,
                &format!("在等：{}", crate::clip_head(first_line(waiting), 120)),
                dim_style(ui),
                width,
            );
        }
    }
    let status = TaskStatus::from_name(&task.status);
    let is_failed = matches!(task.status.as_str(), "failed" | "blocked");
    let is_terminal = matches!(status, Some(TaskStatus::Done))
        || matches!(task.status.as_str(), "failed" | "cancelled" | "stopped");
    let has_delivery = !task.delivery_result.trim().is_empty();
    let has_result = !task.result.trim().is_empty();
    // 2. 首屏主内容按状态倒排：已完成/失败先给结论，进行中先给一两行当前进展。
    // 给人看的是结论；同一篇交付不显示两遍；详细经过不占满首屏。
    if is_terminal || has_delivery || has_result {
        if task.await_owner {
            push_text(
                &mut rows,
                "当前等你决定",
                super::status::decision_style(ui),
                width,
            );
        }
        if is_failed && has_result {
            push_section_toc(&mut rows, &mut toc, "失败原因", ui, &mut serial);
            let reason = strip_task_protocol(task.result.trim());
            push_text(
                &mut rows,
                if reason.is_empty() { "暂无详细原因" } else { reason.as_str() },
                Style::default().fg(ui.palette.err),
                width,
            );
        } else if has_delivery || has_result {
            // 首屏只给卡上单独保存的结论；完整交付默认折叠，点开可看全文。
            let conclusion = task_display_conclusion(task.conclusion.trim());
            push_section_toc(&mut rows, &mut toc, "结论", ui, &mut serial);
            if conclusion.is_empty() {
                let note = if task.steps.iter().any(|step| {
                    matches!(step.status, StepStatus::Failed | StepStatus::Skipped)
                }) {
                    "还在办，有一步没做成。"
                } else {
                    "暂无单独写出的结论"
                };
                push_text(&mut rows, note, dim_style(ui), width);
            } else {
                push_markdown(ui, &mut rows, &conclusion, width);
            }
            // 协议字段只在账本里保留；卡片展示去机制字样，且不把结论在详细经过里复读。
            let delivery = task_display_text(task.delivery_result.trim(), &conclusion);
            let result = task_display_text(task.result.trim(), &conclusion);
            let has_display_delivery = !delivery.is_empty();
            let has_display_result = !result.is_empty();
            let near_dup = has_display_delivery
                && has_display_result
                && crate::ledger::task::result_near_duplicate(&result, &delivery);
            let mut full = String::new();
            if has_display_delivery {
                full.push_str(&delivery);
            } else if has_display_result {
                full.push_str(&result);
            }
            let show_result_too = has_display_delivery
                && has_display_result
                && !near_dup
                && result != delivery;
            if show_result_too {
                if !full.is_empty() {
                    full.push_str("\n\n");
                }
                full.push_str(&result);
            }
            if !full.trim().is_empty() {
                push_fold_row_toc(
                    &mut rows,
                    &mut toc,
                    ui.detail.receipt_open,
                    format!("详细经过（{} 字）", full.chars().count()),
                    "详细经过",
                    ActionKind::ToggleReceipt,
                    ui,
                );
                if ui.detail.receipt_open {
                    push_markdown(ui, &mut rows, full.trim(), width);
                }
            }
        } else {
            push_section_toc(&mut rows, &mut toc, "回执", ui, &mut serial);
            push_text(&mut rows, "暂无回执", dim_style(ui), width);
        }
    } else {
        push_section_toc(&mut rows, &mut toc, "当前进展", ui, &mut serial);
        if task.await_owner {
            push_text(
                &mut rows,
                "等你决定",
                super::status::decision_style(ui),
                width,
            );
        }
        let progress = task_progress_summary(task);
        push_text(&mut rows, &progress, body_style(ui), width);
    }

    // 3. 任务说明：与标题完全重复则不复读；短目标直接展示，长任务书默认折叠。
    let raw_goal = task.goal.trim();
    if !raw_goal.is_empty() && !goal_duplicates_title(&title, raw_goal) {
        let goal_lines = raw_goal.lines().count();
        let goal_width = UnicodeWidthStr::width(raw_goal);
        let is_long_prompt =
            goal_lines > TASK_GOAL_INLINE_LINES || goal_width > TASK_GOAL_INLINE_WIDTH;
        if is_long_prompt {
            push_fold_row_toc(
                &mut rows,
                &mut toc,
                ui.detail.prompt_open,
                format!("任务说明（{goal_lines} 行）"),
                "任务说明",
                ActionKind::TogglePrompt,
                ui,
            );
            if ui.detail.prompt_open {
                push_markdown(ui, &mut rows, raw_goal, width);
            }
        } else {
            push_section_toc(&mut rows, &mut toc, "任务说明", ui, &mut serial);
            push_markdown(ui, &mut rows, raw_goal, width);
        }
    }

    // 4. 工具调用/步骤流水：默认折叠成一行摘要，展开时压成紧凑单行（去重执行器与冗长路径）。
    let shared_step_agent = shared_step_executor(&task.steps);
    if !task.steps.is_empty() {
        let steps_label = match steps_total_duration_ms(&task.steps) {
            Some(ms) => format!(
                "执行过程（{} 步 · {}）",
                task.steps.len(),
                format_duration_ms(ms)
            ),
            None => format!("执行过程（{} 步）", task.steps.len()),
        };
        push_fold_row_toc(
            &mut rows,
            &mut toc,
            ui.detail.steps_open,
            steps_label,
            "执行过程",
            ActionKind::ToggleSteps,
            ui,
        );
        if ui.detail.steps_open {
            for (at, step) in task.steps.iter().enumerate() {
                push_step_compact(
                    &mut rows,
                    ui,
                    at,
                    step,
                    shared_step_agent.as_deref(),
                    &task.runner,
                    width,
                );
            }
        }
    } else if !task.todos.is_empty() {
        let done_count = task
            .todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Completed | TodoStatus::NoChange))
            .count();
        push_fold_row_toc(
            &mut rows,
            &mut toc,
            ui.detail.steps_open,
            format!("执行计划（{done_count}/{} 项）", task.todos.len()),
            "执行计划",
            ActionKind::ToggleSteps,
            ui,
        );
        if ui.detail.steps_open {
            for (at, todo) in task.todos.iter().enumerate() {
                push_todo(&mut rows, ui, at, todo, width);
            }
        }
    }

    if !task.scope_note.trim().is_empty() {
        push_section_toc(&mut rows, &mut toc, "范围与落点", ui, &mut serial);
        push_markdown(ui, &mut rows, task.scope_note.trim(), width);
    }
    if !task.no_go.is_empty() {
        push_section_toc(&mut rows, &mut toc, "禁止事项", ui, &mut serial);
        for item in &task.no_go {
            push_indented(
                &mut rows,
                &format!("· {}", item.trim()),
                body_style(ui),
                2,
                width,
            );
        }
    }

    // 5. 区分真正的 URL 链接与本地命令（如 llm --resume）：只有真 URL 进「相关链接」，
    //    本地命令统一收进底部默认折叠的工程字段。
    let mut url_links = Vec::new();
    let mut local_refs = Vec::new();
    for link in &task.external_links {
        if link.open.starts_with("http://") || link.open.starts_with("https://") {
            url_links.push(link);
        } else {
            local_refs.push(link);
        }
    }
    if !url_links.is_empty() {
        push_section_toc(&mut rows, &mut toc, "相关链接", ui, &mut serial);
        for link in url_links {
            let label = if link.label.is_empty() {
                link.r#ref.as_str()
            } else {
                link.label.as_str()
            };
            let shown = if label.is_empty() {
                crate::presentation::markdown::short_url_label(&link.open)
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
        }
    }

    // 6. 工程字段沉底默认折叠（卡号、执行器、设备、来源、时间、本地会话命令）。
    let mut fold_tags = vec!["卡号", "执行器"];
    if !local_refs.is_empty() {
        fold_tags.push("会话");
    }
    push_meta_fold(&mut rows, &mut toc, &fold_tags.join(" · "), ui);
    if ui.detail.meta_open {
        push_indented(
            &mut rows,
            &format!("卡号：{}", task.id),
            dim_style(ui),
            2,
            width,
        );
        let exec_display = if !task.runner.is_empty() {
            task.runner.as_str()
        } else {
            shared_step_agent.as_deref().unwrap_or("")
        };
        let mut run_parts = Vec::new();
        if !exec_display.is_empty() {
            run_parts.push(format!("执行器 {exec_display}"));
        }
        if let Some(step_agent) = shared_step_agent.as_deref() {
            if !exec_display.is_empty() && step_agent != exec_display {
                run_parts.push(format!("步骤执行器 {step_agent}"));
            }
        }
        if !task.execution_device.is_empty() {
            run_parts.push(format!("设备 {}", task.execution_device));
        }
        if !run_parts.is_empty() {
            push_indented(&mut rows, &run_parts.join(" · "), dim_style(ui), 2, width);
        }
        let mut origin_parts = Vec::new();
        if !task.source.is_empty() {
            origin_parts.push(format!("来源 {}", task.source));
        }
        if !task.cron.is_empty() {
            origin_parts.push(format!("定时 {}", task.cron));
        }
        if !origin_parts.is_empty() {
            push_indented(&mut rows, &origin_parts.join(" · "), dim_style(ui), 2, width);
        }
        let mut time_parts = Vec::new();
        if task.created_ms > 0 {
            time_parts.push(format!("创建 {}", crate::ledger::format_ts(task.created_ms)));
        }
        if task.updated_ms > 0 {
            time_parts.push(format!("更新 {}", crate::ledger::format_ts(task.updated_ms)));
        }
        if !time_parts.is_empty() {
            push_indented(&mut rows, &time_parts.join(" · "), dim_style(ui), 2, width);
        }
        for link in local_refs {
            let label = if link.label.is_empty() {
                link.r#ref.as_str()
            } else {
                link.label.as_str()
            };
            let text = join_nonempty(&[label, link.open.as_str()], "：");
            if !text.is_empty() {
                push_indented(&mut rows, &text, dim_style(ui), 2, width);
            }
        }
    }

    DetailView {
        kind_tag: "任务",
        title,
        summary,
        body: rows,
        toc,
    }
}

/// 清洗任务标题里的冗余前缀（「任务 · 」「目标：」等），取首行。
fn clean_task_title(raw: &str) -> String {
    let mut s = first_line(raw);
    loop {
        let next = s
            .strip_prefix("任务 · ")
            .or_else(|| s.strip_prefix("任务·"))
            .or_else(|| s.strip_prefix("目标："))
            .or_else(|| s.strip_prefix("目标:"))
            .or_else(|| s.strip_prefix("Goal:"))
            .or_else(|| s.strip_prefix("goal:"))
            .map(str::trim_start);
        match next {
            Some(stripped) if !stripped.is_empty() => s = stripped,
            _ => break,
        }
    }
    s.to_string()
}

/// 标题约束句判定：派单时常把「只读任务，不要修改任何文件…」这类约束写在任务书首行，
/// 账本标题取的正是首行，于是约束句顶替了真正的目标。
fn looks_like_constraint(line: &str) -> bool {
    let s = clean_task_title(line);
    const HEADS: [&str; 8] = [
        "只读",
        "不要",
        "不得",
        "禁止",
        "请勿",
        "勿",
        "注意",
        "约束",
    ];
    HEADS.iter().any(|h| s.starts_with(h))
        || s.contains("不要修改")
        || s.contains("不要改")
}

/// 从一行里取出「目标：」后面的内容；「目标」可以不在行首（如「本轮目标：…」）。
fn goal_marker_tail(line: &str) -> Option<&str> {
    let s = line.trim().trim_start_matches('#').trim();
    for marker in ["目标：", "目标:", "Goal:", "goal:", "GOAL:"] {
        if let Some(pos) = s.find(marker) {
            // 只接受出现在行首附近的标记，避免正文里顺嘴提到「目标：」。
            if s[..pos].chars().count() <= 6 {
                let tail = s[pos + marker.len()..].trim();
                if !tail.is_empty() {
                    return Some(tail);
                }
            }
        }
    }
    None
}

/// 目标句很长时截成一行干净短标题：优先取第一个句末标点前的那句。
fn short_title_sentence(text: &str) -> String {
    let s = first_line(text);
    let mut end = None;
    for (idx, ch) in s.char_indices() {
        if matches!(ch, '。' | '！' | '？' | '；') && idx > 0 {
            end = Some(idx);
            break;
        }
    }
    match end {
        Some(idx) => s[..idx].trim().to_string(),
        None => s.trim_end_matches(['。', '！', '？']).trim().to_string(),
    }
}

/// 任务详情标题：优先用任务书里「目标：」那句；没有显式目标时，
/// 若账本标题是约束/开场句，则改用任务书里第一条非约束内容；否则沿用清洗后的标题。
fn task_goal_title(raw_title: &str, goal: &str) -> String {
    for line in goal.lines() {
        if let Some(tail) = goal_marker_tail(line) {
            let t = short_title_sentence(tail);
            if !t.is_empty() {
                return t;
            }
        }
    }
    let cleaned = clean_task_title(raw_title);
    if looks_like_constraint(&cleaned) {
        for line in goal.lines() {
            let l = line.trim().trim_start_matches('#').trim();
            if l.is_empty() || looks_like_constraint(l) {
                continue;
            }
            let t = short_title_sentence(&clean_task_title(l));
            if !t.is_empty() {
                return t;
            }
        }
    }
    cleaned
}

/// 判断正文目标是否只是标题的复读（去掉前缀与空白后完全一致）。
fn goal_duplicates_title(clean_title: &str, raw_goal: &str) -> bool {
    let trimmed = raw_goal.trim();
    if trimmed.contains('\n') {
        return false;
    }
    clean_task_title(trimmed) == clean_title
}

fn task_duration_label(task: &Task) -> Option<String> {
    if task.created_ms > 0 && task.updated_ms > task.created_ms {
        return Some(format_duration_ms(task.updated_ms - task.created_ms));
    }
    steps_total_duration_ms(&task.steps).map(format_duration_ms)
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}s", ms / 1_000)
    } else if ms < 3_600_000 {
        let m = ms / 60_000;
        let s = (ms % 60_000) / 1_000;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else {
        let h = ms / 3_600_000;
        let m = (ms % 3_600_000) / 60_000;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    }
}

fn short_device_label(device: &str) -> String {
    let trimmed = device.trim();
    if let Some(rest) = trimmed.strip_prefix("briefguode") {
        if !rest.is_empty() {
            return rest.to_string();
        }
    }
    trimmed.to_string()
}

fn step_duration_ms(step: &TaskStep) -> Option<u64> {
    let stamped = if step.started_ms > 0 && step.ended_ms >= step.started_ms {
        Some(step.ended_ms - step.started_ms)
    } else {
        None
    };
    if let Some(ms) = stamped {
        if ms > 0 {
            return Some(ms);
        }
    }
    // 兼容执行器把耗时写在 summary 里，如 "完成 (86ms)" / "完成（27ms）"。
    summary_duration_ms(&step.summary).or(stamped)
}

/// 从步骤 summary 末尾的「(86ms)」「（27ms）」「（已截断，5ms）」里取毫秒数。
fn summary_duration_ms(summary: &str) -> Option<u64> {
    let s = summary.trim();
    let head = s.strip_suffix(')')
        .or_else(|| s.strip_suffix('）'))?
        .trim_end();
    let head = head.strip_suffix("ms")?.trim_end();
    let digits: String = head
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse::<u64>().ok()
}

/// 步骤 summary 是否只是「完成 (86ms)」「完成（27ms）」「失败（…）」这类状态样板。
fn is_status_boilerplate(summary: &str) -> bool {
    let s = summary.trim();
    let Some(open) = s.find(['(', '（']) else {
        return false;
    };
    let word = s[..open].trim();
    let closed = s.ends_with(')') || s.ends_with('）');
    closed
        && matches!(
            word,
            "完成" | "失败" | "未确认" | "进行中" | "已跳过" | "done" | "failed"
        )
}

fn steps_total_duration_ms(steps: &[TaskStep]) -> Option<u64> {
    let mut sum = 0u64;
    let mut any = false;
    for step in steps {
        if let Some(ms) = step_duration_ms(step) {
            sum = sum.saturating_add(ms);
            any = true;
        }
    }
    if any { Some(sum) } else { None }
}

/// 若所有带执行器的步骤共用同一个执行器，返回它以便收进工程字段，不再每条步骤重复打印。
fn shared_step_executor(steps: &[TaskStep]) -> Option<String> {
    let mut shared: Option<&str> = None;
    for step in steps {
        let a = step.agent.trim();
        if a.is_empty() {
            continue;
        }
        match shared {
            None => shared = Some(a),
            Some(prev) if prev == a => {}
            Some(_) => return None,
        }
    }
    shared.map(str::to_string)
}

/// 工具步骤标题只展示首行。
fn compact_step_title(raw: &str) -> String {
    first_line(raw).to_string()
}

/// 把命令里的绝对路径（/Users/…、/home/…、/tmp/…、~/…）缩成最后一段，避免详情里铺满机器路径。
fn shorten_abs_paths(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    let is_end = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | ';' | ')' | '）' | '(' | '（' | '|' | '&' | ',' | '，' | '<' | '>'
            )
    };
    while i < chars.len() {
        let boundary = i == 0
            || chars[i - 1].is_whitespace()
            || matches!(chars[i - 1], '"' | '\'' | '=' | '(' | '（' | ';' | ':' | '：');
        let starts = boundary
            && (chars[i] == '/'
                || (chars[i] == '~' && i + 1 < chars.len() && chars[i + 1] == '/'));
        if starts {
            let mut j = i;
            while j < chars.len() && !is_end(chars[j]) {
                j += 1;
            }
            let path: String = chars[i..j].iter().collect();
            let trimmed = path.trim_end_matches('/');
            let last = trimmed.rsplit('/').next().unwrap_or("");
            if path.matches('/').count() >= 2 && !last.is_empty() {
                out.push_str(last);
            } else if path == "/" {
                out.push('/');
            } else {
                out.push_str(trimmed.trim_start_matches('/'));
                if trimmed.is_empty() {
                    out.push('/');
                }
            }
            i = j;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 去掉「第 N 轮推理 → 」这类轮次前缀，只留后面的动作。
fn strip_round_prefix(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("第") {
        let rest = rest.trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let tail = rest[digits.len()..].trim_start();
            if tail.starts_with("轮推理") || tail.starts_with("轮思路") {
                return tail
                    .split_once('→')
                    .map(|(_, a)| a.trim())
                    .unwrap_or("");
            }
        }
    }
    t
}

/// 步骤的展示文本：去轮次前缀、去 worktree 样板、绝对路径缩成末段。
fn step_display_text(raw: &str) -> String {
    let base = compact_step_title(raw);
    let stripped = strip_round_prefix(&base);
    let text = shorten_abs_paths(stripped);
    let text = text.trim().to_string();
    if text.is_empty() {
        "推理".to_string()
    } else {
        text
    }
}

/// 当前进展里用的人话动作：只取动作名，不带命令与路径。
fn human_step_action(raw: &str) -> String {
    let base = compact_step_title(raw);
    let stripped = strip_round_prefix(&base).trim();
    if stripped.is_empty() {
        return "思考".to_string();
    }
    let first = stripped.split_whitespace().next().unwrap_or(stripped);
    if first.chars().any(|c| !c.is_ascii()) {
        // 中文动作名（执行命令 / 读取文件 / 检索代码 …）本身就是人话。
        return first
            .trim_end_matches(['：', ':'])
            .chars()
            .take(12)
            .collect();
    }
    let name = first.rsplit('/').next().unwrap_or(first);
    match name {
        "bash" | "sh" | "zsh" | "shell" => "执行命令".to_string(),
        "view" | "cat" | "head" | "tail" | "sed" | "read" => "查看文件".to_string(),
        "grep" | "rg" | "find" | "search" => "检索内容".to_string(),
        "edit" | "write" | "apply_patch" => "修改文件".to_string(),
        other => other.chars().take(16).collect(),
    }
}

/// 进行中任务的当前进展：一句人话，只说做到哪了，不贴原始命令、绝对路径和单步状态耗时。
fn task_progress_summary(task: &Task) -> String {
    if !task.steps.is_empty() {
        let total = task.steps.len();
        if let Some((idx, running)) = task
            .steps
            .iter()
            .enumerate()
            .find(|(_, s)| matches!(s.status, StepStatus::Running))
        {
            let action = human_step_action(&running.title);
            return format!("正在做第 {}/{total} 步：{action}", idx + 1);
        }
        if let Some(last) = task.steps.last() {
            let action = human_step_action(&last.title);
            if matches!(last.status, StepStatus::Failed) {
                return format!("已做到第 {total} 步，最近一步{action}失败");
            }
            return format!("已做到第 {total} 步，最近在{action}");
        }
    }
    if !task.todos.is_empty() {
        let total = task.todos.len();
        let done = task
            .todos
            .iter()
            .filter(|t| matches!(t.status, TodoStatus::Completed | TodoStatus::NoChange))
            .count();
        if let Some(cur) = task
            .todos
            .iter()
            .find(|t| matches!(t.status, TodoStatus::InProgress | TodoStatus::Pending))
        {
            return format!("已完成 {done}/{total} 项 · 当前：{}", first_line(&cur.title));
        }
        return format!("已完成 {done}/{total} 项");
    }
    "进行中，等待执行器回传进展…".to_string()
}

/// 把一行 spans 截到指定宽度内，超出部分截断并以省略号结尾，保证只占一行。
fn fit_spans_links_one_line(
    spans: Vec<Span<'static>>,
    links: Vec<Option<DictLink>>,
    width: usize,
) -> (Vec<Span<'static>>, Vec<Option<DictLink>>) {
    let total: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if total <= width {
        return (spans, links);
    }
    let budget = width.saturating_sub(1);
    let mut out_spans: Vec<Span<'static>> = Vec::new();
    let mut out_links: Vec<Option<DictLink>> = Vec::new();
    let mut used = 0usize;
    for (idx, span) in spans.into_iter().enumerate() {
        let link = links.get(idx).cloned().flatten();
        let w = UnicodeWidthStr::width(span.content.as_ref());
        if used + w <= budget {
            used += w;
            out_spans.push(span);
            out_links.push(link);
            continue;
        }
        let mut buf = String::new();
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw > budget {
                break;
            }
            buf.push(ch);
            used += cw;
        }
        if !buf.is_empty() {
            out_spans.push(Span::styled(buf, span.style));
            out_links.push(link);
        }
        break;
    }
    out_spans.push(Span::raw("…"));
    out_links.push(None);
    (out_spans, out_links)
}

/// 紧凑单行步骤：去掉每条重复的执行器与冗长 worktree 路径，状态与耗时跟在行尾。
fn push_step_compact(
    rows: &mut Vec<BodyRow>,
    ui: &UiState,
    at: usize,
    step: &TaskStep,
    shared_agent: Option<&str>,
    task_runner: &str,
    width: usize,
) {
    let n = if step.n == 0 { at + 1 } else { step.n as usize };
    let cmd = step_display_text(&step.title);
    let label = step_status_label(&step.status);
    let dur = step_duration_ms(step).map(format_duration_ms);

    let mut tail_parts = Vec::new();
    if !label.is_empty() {
        tail_parts.push(label.to_string());
    }
    if let Some(d) = dur {
        tail_parts.push(d);
    }
    let agent = step.agent.trim();
    if !agent.is_empty() && shared_agent != Some(agent) && agent != task_runner {
        tail_parts.push(agent.to_string());
    }

    let status_style = match step.status {
        StepStatus::Failed => Style::default().fg(ui.palette.err),
        StepStatus::Running => Style::default().fg(ui.palette.accent),
        _ => dim_style(ui),
    };

    let mut spans = vec![
        Span::raw("  "),
        Span::styled(format!("{n}. "), dim_style(ui)),
        Span::styled(cmd, body_style(ui)),
    ];
    let mut links = vec![None, None, None];
    if !tail_parts.is_empty() {
        spans.push(Span::styled(
            format!(" · {}", tail_parts.join(" ")),
            status_style,
        ));
        links.push(None);
    }
    // 失败步骤的原因接在同一行行尾；状态样板（完成（27ms）等）与模型自言自语一律不另起一行。
    let summary = step.summary.trim();
    if matches!(step.status, StepStatus::Failed)
        && !summary.is_empty()
        && summary != label
        && !is_status_boilerplate(summary)
    {
        let reason = shorten_abs_paths(first_line(summary));
        spans.push(Span::styled(
            format!(" · {reason}"),
            Style::default().fg(ui.palette.err),
        ));
        links.push(None);
    }
    // 每步固定一行：超宽直接截断加省略号，不再折到下一行。
    let (spans, links) = fit_spans_links_one_line(spans, links, width.max(1));
    rows.push(BodyRow::plain(RenderedLine::from_spans_links(spans, links)));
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

/// 定时任务的人类可读频率：优先用 item.human，缺省时将常见 5 段 cron 表达式转成人话。
fn cron_human_schedule(item: &CronItem) -> String {
    let human = item.human.trim();
    if !human.is_empty() {
        return human.to_string();
    }
    let expr = item.expr.trim();
    if expr.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() == 5 {
        let (min, hour, dom, mon, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
        if dom == "*" && mon == "*" && dow == "*" {
            if let Some(step) = min.strip_prefix("*/") {
                if hour == "*" && step.parse::<u32>().is_ok() {
                    return format!("每 {step} 分钟");
                }
            }
            if min == "0" {
                if let Some(step) = hour.strip_prefix("*/") {
                    if step.parse::<u32>().is_ok() {
                        return format!("每 {step} 小时");
                    }
                }
            }
            if let (Ok(h), Ok(m)) = (hour.parse::<u32>(), min.parse::<u32>()) {
                return format!("每天 {:02}:{:02}", h, m);
            }
        }
        if dom == "*" && mon == "*" && dow == "1-5" {
            if let (Ok(h), Ok(m)) = (hour.parse::<u32>(), min.parse::<u32>()) {
                return format!("工作日 {:02}:{:02}", h, m);
            }
        }
    }
    expr.to_string()
}

/// 对外只有三个主状态：在办 / 等你决定 / 已结束。
/// 账本状态不认识或为空时也归入「在办」，不把 unknown/error 等英文原样露给用户。
fn task_state(ui: &UiState, task: &Task) -> (String, Color) {
    let status = TaskStatus::from_name(&task.status);
    let label = match status {
        Some(status) => public_state_label(status, task.await_owner).to_string(),
        None if task.await_owner => "等你决定".to_string(),
        None => "在办".to_string(),
    };
    let color = if task.await_owner {
        ui.palette.gold
    } else if status == Some(TaskStatus::Done) {
        ui.palette.online
    } else {
        ui.palette.accent
    };
    (label, color)
}

/// 第二行用来说明主状态的具体情况：排队/正在做/会自动复查/受阻/有一步没做成/上次中断。
fn task_situation_labels(task: &Task) -> Vec<&'static str> {
    if matches!(TaskStatus::from_name(&task.status), Some(TaskStatus::Done)) {
        return Vec::new();
    }
    let active = super::status::is_active_execution(task);
    let deferred = task.deferred.is_some();
    let interrupted = super::status::is_interrupted(task);
    let blocked = task.blocked;
    let incomplete = super::status::has_failed_or_skipped_step(task);
    let mut labels = Vec::new();
    if active {
        labels.push("正在做");
    } else if deferred {
        labels.push("会自动复查");
    } else if interrupted {
        labels.push("上次中断");
    } else if !task.await_owner && !blocked && !incomplete {
        labels.push("排队中");
    }
    if deferred && !labels.contains(&"会自动复查") {
        labels.push("会自动复查");
    }
    if blocked {
        labels.push("受阻");
    }
    if incomplete {
        labels.push("有一步没做成");
    }
    if interrupted && !labels.contains(&"上次中断") {
        labels.push("上次中断");
    }
    labels
}

fn task_situation_style(ui: &UiState, label: &str) -> Style {
    match label {
        "受阻" | "有一步没做成" => Style::default().fg(ui.palette.gold),
        "上次中断" => Style::default()
            .fg(ui.palette.err)
            .add_modifier(Modifier::BOLD),
        "正在做" | "会自动复查" => Style::default().fg(ui.palette.accent),
        _ => dim_style(ui),
    }
}

/// 一行说明：主状态 + 具体情况标签，供关联任务摘要等窄位置复用。
fn task_state_summary(ui: &UiState, task: &Task) -> String {
    let mut parts = vec![task_state(ui, task).0];
    parts.extend(task_situation_labels(task).into_iter().map(str::to_string));
    parts.join(" · ")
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
        // 没有底栏：顶栏 1 行 + 分割线 1 行 + 头/正文间隔 1 行 + 正文 6 行。
        assert_eq!(ui.detail.view_h, 6);
        assert!(ui.detail.max_scroll > 0);
        let before = buffer_text(&terminal);
        assert!(before.contains("笔记P-决策板"), "{before}");
        assert!(before.contains("第1行内容"), "{before}");
        assert_eq!(ui.input, "正在输入");
        assert_eq!(ui.cursor, 4);

        ui.detail.scroll_by(5, false);
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(area)))
            .expect("draw");
        assert_eq!(ui.detail.scroll, 5);
        let after = buffer_text(&terminal);
        assert!(after.contains("笔记P-决策板"), "固定顶栏不随正文滚走：{after}");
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

        // 第一次 Esc 回退到上一篇并恢复滚动位置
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
    fn cron_detail_links_related_task_and_task_detail_shows_auto_review() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-auto",
            "job_id": "job-auto",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "跟进票据失败用例",
            "status": "doing",
            "result": "",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
            "deferred": {
                "next_check_at_ms": 1_796_562_208_000u64,
                "interval_ms": 900_000,
                "deadline_ms": 1_796_570_000_000u64,
                "max_checks": 5,
                "attempts": 1,
                "done_when": "AIDE 会话空闲且结果可验收"
            }
        }))
        .expect("task");
        assert_eq!(task_state(&ui, &task).0, "在办");
        assert_eq!(task_situation_labels(&task), vec!["会自动复查"]);
        ui.task_records.push(task);
        ui.cron_items.push(CronItem {
            id: "cron-1".into(),
            name: "票据跟进".into(),
            human: "每 15 分钟".into(),
            expr: "*/15 * * * *".into(),
            tz: "Asia/Shanghai".into(),
            enabled: true,
            goal: "这里不应占据 cron 首屏".into(),
            runs: vec![CronRunItem {
                status: "checked".into(),
                trigger: "schedule".into(),
                fired_at: 1_796_562_200_000,
                task_id: "card-auto".into(),
                reason: "已完成一次核对".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        open_cron(&mut ui, "票据跟进", None);
        let view = build_view(&ui, 80);
        assert_eq!(view.toc[0].title, "01 触发对象");
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("跟进票据失败用例 · 在办 · 会自动复查"), "{text}");
        assert!(text.contains("下次自动检查"), "{text}");
        assert!(!text.contains("这里不应占据 cron 首屏"), "{text}");
        assert!(view
            .body
            .iter()
            .flat_map(|row| row.rendered.links.iter().flatten())
            .any(|link| link.kind == LinkKind::Task && link.target == "card-auto"));

        open_task(&mut ui, "card-auto", None);
        let task_view = build_view(&ui, 80);
        let task_text: String = task_view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(task_view.toc.iter().any(|entry| entry.title.ends_with("自动复查")));
        assert!(task_text.contains("下次自动检查"), "{task_text}");
        assert!(task_text.contains("已复查 1 次 · 最多 5 次"), "{task_text}");
        assert!(task_text.contains("大约每 15"), "{task_text}");
        assert!(task_text.contains("在等：AIDE 会话空闲且结果可验收"), "{task_text}");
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
        assert_eq!(view.kind_tag, "定时");
        assert_eq!(view.title, "每日巡检");
        // 副标题直接包含状态与人类可读频率。
        let summary_text: String = view
            .summary
            .as_ref()
            .expect("应有副标题")
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(summary_text.contains("每天 03:00"), "{summary_text}");
        // 目录默认展开，锚点与正文里的章节一一对应。
        assert_eq!(
            view.toc
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["01 触发对象", "02 最近运行（1 次）", "工程字段"]
        );
        let collapsed: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(collapsed.starts_with("▍01 触发对象"), "{collapsed}");
        assert!(
            !collapsed.contains("目录"),
            "目录改走左侧窄栏，不再占正文行：{collapsed}"
        );
        assert!(collapsed.contains("最近触发产生的事项 card-9"), "{collapsed}");
        assert!(!collapsed.contains("巡检磁盘与进程"), "默认不展开触发说明：{collapsed}");
        assert!(!collapsed.contains("检查磁盘"), "默认不展开原执行步骤：{collapsed}");
        assert!(collapsed.contains("事项 card-9"), "{collapsed}");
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
        assert!(expanded.contains("巡检磁盘与进程"), "{expanded}");
        assert!(expanded.contains("检查磁盘"), "{expanded}");
    }

    #[test]
    fn task_detail_dedups_title_folds_steps_and_moves_local_commands_to_meta() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-1",
            "job_id": "job-1",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "execution_device": "briefguodeMac-Studio",
            "source": "chat",
            "title": "目标：简化 rumi TUI 中任务卡的信息密度",
            "status": "running",
            "result": "",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
            "goal": "目标：简化 rumi TUI 中任务卡的信息密度\n\n要求：\n1. 任务卡上的信息要集中。\n2. 不展示额外的操作按钮。\n3. 保持既有行为不回退。",
            "steps": [
                {
                    "n": 1,
                    "title": "bash cd /Users/briefguo/Documents/GitHub/rumi/.worktrees/1a2882442b1-2d8 && git log --oneline -5",
                    "status": "done",
                    "agent": "*/briefguodeMac-Studio/copilot",
                    "summary": "完成 (86ms)"
                },
                {
                    "n": 2,
                    "title": "view /Users/briefguo/Documents/GitHub/rumi/.worktrees/1a2882442b1-2d8/src/client/tui/detail.rs",
                    "status": "done",
                    "agent": "*/briefguodeMac-Studio/copilot",
                    "summary": "完成 (14ms)"
                }
            ],
            "external_links": [
                {"label": "LLM 会话", "ref": "llm", "open": "llm --resume 5eabcb2d-4c46"},
                {"label": "文档", "ref": "doc", "open": "https://example.com/spec"}
            ]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-1", None);

        let view = build_view(&ui, 80);
        assert_eq!(view.kind_tag, "任务");
        assert_eq!(view.title, "简化 rumi TUI 中任务卡的信息密度");
        let summary_text: String = view
            .summary
            .as_ref()
            .expect("应有副标题")
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(summary_text.contains("12s"), "{summary_text}");
        assert!(summary_text.contains("2 步"), "{summary_text}");
        assert!(
            !summary_text.contains("简化 rumi TUI"),
            "副标题绝不复读标题：{summary_text}"
        );

        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // 进行中首屏给当前进展，不把多行工具流水与长任务书摊满屏。
        assert!(text.contains("▍01 当前进展"), "{text}");
        assert!(text.contains("已做到第 2 步，最近在查看文件"), "{text}");
        assert!(!text.contains("git log"), "当前进展不贴原始命令：{text}");
        assert!(text.contains("▸ 任务说明（6 行）"), "{text}");
        // 折叠态（▸）下任务说明正文必须收起。
        assert!(!text.contains("任务卡上的信息要集中"), "{text}");
        assert!(text.contains("▸ 执行过程（2 步 · 100ms）"), "{text}");
        assert!(
            !text.contains("*/briefguodeMac-Studio/copilot"),
            "默认不重复印执行器：{text}"
        );
        // 真 URL 进相关链接，本地命令收进工程字段。
        assert!(text.contains("▍02 相关链接"), "{text}");
        assert!(text.contains("文档 ↗"), "{text}");
        assert!(
            !text.contains("llm --resume"),
            "本地命令默认折叠在工程字段内：{text}"
        );

        // 按 s 展开执行过程：单行紧凑，去掉 worktree 路径前缀和重复执行器。
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        let steps_expanded: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            steps_expanded.contains("git log --oneline -5") && steps_expanded.contains("完成 86ms"),
            "{steps_expanded}"
        );
        assert!(
            steps_expanded.contains("view ") && steps_expanded.contains("detail.rs") && steps_expanded.contains("完成 14ms"),
            "{steps_expanded}"
        );
        assert!(
            !steps_expanded.contains("*/briefguodeMac-Studio/copilot"),
            "{steps_expanded}"
        );

        // 按 i 展开工程字段：本地会话命令与卡号、执行器都在这里。
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        let meta_expanded: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(meta_expanded.contains("卡号：card-1"), "{meta_expanded}");
        assert!(
            meta_expanded.contains("LLM 会话：llm --resume 5eabcb2d-4c46"),
            "{meta_expanded}"
        );
    }

    #[test]
    fn task_detail_titles_by_goal_and_keeps_each_step_on_one_line() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-figma",
            "job_id": "job-figma",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "execution_device": "briefguodeMac-Studio",
            "source": "chat",
            "title": "只读任务，不要修改任何文件、不要注册、不要重启 hub。",
            "status": "running",
            "result": "",
            "created_ms": 1_000u64,
            "updated_ms": 24_000u64,
            "goal": "只读任务，不要修改任何文件、不要注册、不要重启 hub。\n\n目标：搞清楚 Mac Studio 上 figma 执行器的配置到底长什么样。为什么登记里没有探活命令。\n\n步骤：\n1. 列出目录。",
            "steps": [
                {
                    "n": 1,
                    "title": "第 1 轮推理 → 执行命令",
                    "status": "done",
                    "summary": "This is a read-only investigation task. Let me start."
                },
                {
                    "n": 2,
                    "title": "执行命令 ls -laR /Users/briefguo/.rumi/executors/ 2>&1 | head -100",
                    "status": "done",
                    "started_ms": 5_000u64,
                    "ended_ms": 5_000u64,
                    "summary": "完成（27ms）"
                }
            ]
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-figma", None);

        // 标题取任务书里「目标：」那句的第一句，而不是首行约束。
        let view = build_view(&ui, 100);
        assert_eq!(
            view.title,
            "搞清楚 Mac Studio 上 figma 执行器的配置到底长什么样"
        );

        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        // 当前进展是一句人话，不贴命令、路径，也不带与「正在做」打架的单步「完成 · 0ms」。
        assert!(text.contains("已做到第 2 步，最近在执行命令"), "{text}");
        assert!(!text.contains("ls -laR"), "{text}");
        assert!(!text.contains("/Users/"), "{text}");
        assert!(!text.contains("完成 · 0ms"), "{text}");
        // 默认折叠：▸ 任务说明下面不摊开正文。
        assert!(text.contains("▸ 任务说明（6 行）"), "{text}");
        assert!(!text.contains("列出目录"), "{text}");
        assert!(text.contains("▸ 执行过程"), "{text}");

        // 按 g 展开任务说明。
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        let opened: String = build_view(&ui, 100)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(opened.contains("▾ 任务说明（6 行）"), "{opened}");
        assert!(opened.contains("列出目录"), "{opened}");

        // 按 s 展开执行过程：每步一行，去掉轮次前缀、英文自言自语和另起一行的「完成（27ms）」。
        assert!(key(
            &mut ui,
            &KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            None,
            |_, _, _| {}
        ));
        let steps: Vec<String> = build_view(&ui, 100)
            .body
            .iter()
            .map(|r| r.rendered.plain.clone())
            .collect();
        let joined = steps.join("\n");
        assert!(
            steps.iter().any(|l| l.trim() == "1. 执行命令 · 完成"),
            "{joined}"
        );
        assert!(
            steps
                .iter()
                .any(|l| l.trim() == "2. 执行命令 ls -laR executors 2>&1 | head -100 · 完成 27ms"),
            "{joined}"
        );
        assert!(!joined.contains("轮推理"), "{joined}");
        assert!(!joined.contains("read-only investigation"), "{joined}");
        assert!(!joined.contains("完成（27ms）"), "{joined}");
        assert!(!joined.contains("/Users/"), "{joined}");
    }

    #[test]
    fn empty_receipt_stays_on_top_for_terminal_task() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-empty",
            "job_id": "job-empty",
            "scope": "room",
            "peer": null,
            "from": "mac",
            "runner": "rumi",
            "title": "巡检",
            "status": "done",
            "result": "",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "检查全部节点"
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-empty", None);
        let text: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let receipt = text.find("▍01 回执").expect("应有回执节");
        let none_text = text.find("暂无回执").expect("无回执时应明确写出暂无");
        let goal = text.find("▍02 任务说明").expect("应有任务说明节");
        assert!(receipt < none_text && none_text < goal, "{text}");
    }

    #[test]
    fn cron_human_schedule_formats_common_expressions() {
        let mut item = CronItem {
            expr: "0 */2 * * *".into(),
            ..Default::default()
        };
        assert_eq!(cron_human_schedule(&item), "每 2 小时");
        item.expr = "*/15 * * * *".into();
        assert_eq!(cron_human_schedule(&item), "每 15 分钟");
        item.expr = "30 9 * * 1-5".into();
        assert_eq!(cron_human_schedule(&item), "工作日 09:30");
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
        let view = build_view(&ui, 60);
        assert_eq!(view.toc.len(), 3);
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("目录"), "目录不再塞进正文：{text}");
        // 宽窗口下才画左侧目录窄栏，三个锚点可点。
        draw_panel(&mut ui, 120, 20);
        let jumps = ui
            .detail
            .action_marks
            .iter()
            .filter(|hit| matches!(hit.kind, ActionKind::JumpLine(_)))
            .count();
        assert_eq!(jumps, 3, "目录窄栏里的三个章节各一个锚点");
    }

    #[test]
    fn toc_sidebar_hides_on_narrow_and_highlights_current_section() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-长文");
        let mut body = String::new();
        for sec in 1..=4 {
            body.push_str(&format!("## 第{sec}节\n\n"));
            for line in 0..10 {
                body.push_str(&format!(
                    "- 关键词{sec}-{line}：这一条正文写得长一点，让正文区能滚动起来并触发侧栏高亮，顺便把行宽占满。\n"
                ));
            }
            body.push('\n');
        }
        ui.detail.seed_note("P-长文", &body);

        // 宽面板：目录是左侧窄栏，正文列宽收到 96 以内。
        let wide_area = Rect::new(0, 0, 160, 24);
        let mut wide = Terminal::new(TestBackend::new(160, 24)).expect("terminal");
        wide.draw(|frame| draw(frame, &mut ui, Some(wide_area)))
            .expect("draw");
        assert!(ui.detail.body_area.width <= READ_WIDTH_MAX as u16);
        let jumps: Vec<(u16, u16, usize)> = ui
            .detail
            .action_marks
            .iter()
            .filter_map(|hit| match hit.kind {
                ActionKind::JumpLine(line) => Some((hit.x, hit.y, line)),
                _ => None,
            })
            .collect();
        assert_eq!(jumps.len(), 4, "目录窄栏应有四个章节锚点：{jumps:?}");
        let sidebar_x = jumps[0].0;
        assert!(buffer_text(&wide).contains("目录"), "宽面板应画目录窄栏");
        // 开篇时高亮最早出现的章节。
        let cell = |terminal: &Terminal<TestBackend>, x: u16, y: u16| {
            terminal.backend().buffer()[(x, y)].symbol().to_string()
        };
        assert_eq!(cell(&wide, sidebar_x, jumps[0].1), "▍");

        // 滚到第三节：高亮应当换到第三节，别的章节仍无标记。
        ui.detail.scroll = jumps[2].2;
        wide.draw(|frame| draw(frame, &mut ui, Some(wide_area)))
            .expect("draw");
        let jumps_after: Vec<(u16, u16, usize)> = ui
            .detail
            .action_marks
            .iter()
            .filter_map(|hit| match hit.kind {
                ActionKind::JumpLine(line) => Some((hit.x, hit.y, line)),
                _ => None,
            })
            .collect();
        assert_eq!(cell(&wide, jumps_after[2].0, jumps_after[2].1), "▍");
        assert_ne!(cell(&wide, jumps_after[0].0, jumps_after[0].1), "▍");

        // 窄面板（100 列窗口下的 64 列面板）：目录隐藏，不挤占正文。
        ui.detail.scroll = 0;
        let narrow_area = Rect::new(0, 0, 64, 24);
        let mut narrow = Terminal::new(TestBackend::new(64, 24)).expect("terminal");
        narrow
            .draw(|frame| draw(frame, &mut ui, Some(narrow_area)))
            .expect("draw");
        let jumps: Vec<_> = ui
            .detail
            .action_marks
            .iter()
            .filter(|hit| matches!(hit.kind, ActionKind::JumpLine(_)))
            .collect();
        assert!(jumps.is_empty(), "窄面板不画目录：{jumps:?}");
        assert_eq!(ui.detail.body_area.x, PAD_X, "正文回到面板左边距");
        assert_eq!(ui.detail.body_area.width, 64 - PAD_X - TEXT_RESERVE);
        assert!(!buffer_text(&narrow).contains("目录"), "窄面板正文里也不应出现目录块");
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
        draw_panel(&mut ui, 120, 12);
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
        assert_eq!(jumps.len(), 3, "触发对象、最近运行与工程字段各一个锚点：{jumps:?}");
        // 锚点行号必须正好落在对应章节标题上（目录进窄栏后不再偏移）。
        let view = build_view(&ui, 86);
        let titles = [
            "触发对象",
            "最近运行（1 次）",
            "工程字段（触发说明 · 编号 · 计划 · 执行器）",
        ];
        for ((_, _, line), title) in jumps.iter().zip(titles) {
            let row = &view.body[*line];
            assert!(
                row.rendered.plain.contains(title),
                "锚点 {line} 应指向「{title}」，实际是 {:?}",
                row.rendered.plain
            );
        }
        let (x, y, line) = jumps[1];
        assert!(click_action(&mut ui, None, x, y), "点击目录锚点应命中");
        assert_eq!(ui.detail.scroll, line.min(ui.detail.max_scroll));
    }

    #[test]
    fn panel_bottom_has_no_action_hints_and_no_search_bar() {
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
            // 底栏落在面板最底一行；上方与正文区隔着 1 行留白。
            let y = 11u16;
            let mut out = String::new();
            if body.y.saturating_add(body.height) <= y {
                for x in body.x..body.x.saturating_add(body.width) {
                    out.push_str(buffer[(x, y)].symbol());
                }
            }
            out.trim_end().to_string()
        }

        let mut ui = state::bare("tester");
        open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行\n\n第二行");
        // 没有底栏也没有任何操作提示：面板最底一行是正文留白。
        let idle = bottom_line(&mut ui);
        assert!(idle.is_empty(), "面板最底一行应留白：{idle:?}");

        // 详情页不再有搜索快捷指令：输入框空时 / 与 n/N 都不进搜索、不被面板接管。
        for ch in ['/', 'n', 'N'] {
            assert!(!key(
                &mut ui,
                &KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                None,
                |_, _, _| {}
            ), "{ch} 不该再被详情面板接管");
        }
        assert!(
            !key(
                &mut ui,
                &KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
                None,
                |_, _, _| {}
            ),
            "Ctrl+F 也不再进详情搜索"
        );
        let after = bottom_line(&mut ui);
        assert!(after.is_empty(), "面板最底一行仍应留白：{after:?}");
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
        // 原始触发说明收在工程字段里，展开后其中的链接仍可点。
        ui.detail.meta_open = true;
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
        ui.detail.meta_open = true;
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
            "conclusion": "已修复并通过测试",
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

    #[test]
    fn active_tasks_list_renders_items_with_clickable_task_links() {
        let mut ui = super::super::state::bare("tester");
        ui.task_records = vec![
            Task {
                id: "card-run-1".into(),
                job_id: "job-run-1".into(),
                jobs: Vec::new(),
                scope: rumi_core::protocol::Scope::Room,
                from: "mac".into(),
                runner: rumi_core::protocol::RUMI.into(),
                execution_device: "briefguodeMac-Studio".into(),
                context_bytes: None,
                title: "推进 GPOS 结算会话收口".into(),
                status: "inflight".into(),
                await_owner: false,
                blocked: false,
                paused: false,
                result: String::new(),
                delivery_result: String::new(),
                conclusion: String::new(),
                created_ms: 1_000,
                updated_ms: 16_000,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: "simple".into(),
                source: "slash".into(),
                cursor: 0,
                steps: Vec::new(),
                goal: String::new(),
                scope_note: String::new(),
                no_go: Vec::new(),
                cron: String::new(),
                deferred: None,
                external_links: Vec::new(),
            },
            Task {
                id: "card-err-1".into(),
                job_id: "job-err-1".into(),
                jobs: Vec::new(),
                scope: rumi_core::protocol::Scope::Room,
                from: "mac".into(),
                runner: rumi_core::protocol::RUMI.into(),
                execution_device: String::new(),
                context_bytes: None,
                title: "核对异常卡".into(),
                status: "todo".into(),
                await_owner: false,
                blocked: false,
                paused: false,
                result: "执行端失联".into(),
                delivery_result: String::new(),
                conclusion: String::new(),
                created_ms: 2_000,
                updated_ms: 5_000,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: "simple".into(),
                source: "slash".into(),
                cursor: 0,
                steps: Vec::new(),
                goal: String::new(),
                scope_note: String::new(),
                no_go: Vec::new(),
                cron: String::new(),
                external_links: Vec::new(),
                deferred: None,
            },
        ];
        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Active);
        let view = build_view(&ui, 72);
        assert_eq!(view.kind_tag, "清单");
        assert_eq!(view.title, "在办");
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("
");
        assert!(text.contains("推进 GPOS 结算会话收口"), "{text}");
        // 在办清单只列正常在办的卡；中断卡归需要看看。
        assert!(!text.contains("核对异常卡"), "{text}");
        assert!(text.contains("15s"), "{text}");
        let targets: Vec<&str> = view
            .body
            .iter()
            .flat_map(|r| r.rendered.links.iter().flatten())
            .filter(|l| l.kind == LinkKind::Task)
            .map(|l| l.target.as_str())
            .collect();
        assert!(targets.contains(&"card-run-1"));
        assert!(!targets.contains(&"card-err-1"));

        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Attention);
        let view = build_view(&ui, 72);
        assert_eq!(view.title, "需要看看");
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("
");
        assert!(text.contains("核对异常卡"), "{text}");
        assert!(!text.contains("推进 GPOS 结算会话收口"), "{text}");
    }


    #[test]
    fn active_tasks_list_marks_awaiting_decision_in_gold() {
        let mut ui = super::super::state::bare("tester");
        let pending: Task = serde_json::from_value(serde_json::json!({
            "id": "card-wait-1",
            "job_id": "job-wait-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "等你定导出方案",
            "status": "todo",
            "await_owner": true,
            "result": "两个方案需要你决定",
            "source": "slash",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
        }))
        .expect("卡");
        ui.task_records = vec![pending];
        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Decision);
        let view = build_view(&ui, 72);
        assert_eq!(view.title, "等你决定");
        let summary = view.summary.as_ref().expect("summary");
        let pending_span = summary
            .spans
            .iter()
            .find(|span| span.content.contains("等你决定 1"))
            .expect("等你决定计数");
        assert_eq!(pending_span.style.fg, Some(ui.palette.gold));
        assert!(pending_span.style.add_modifier.contains(Modifier::BOLD));
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("等你决定"), "{text}");
        assert!(text.contains("等你定导出方案"), "{text}");
        assert!(!text.contains("待拍板") && !text.contains("等你拍板"), "{text}");
    }

    /// 三组各自只列自己那一桶：等你决定、需要看看（受阻/有一步没做成/上次中断）、在办。
    /// 在办里没有活跃执行的 doing 归上次中断；在跑且有失败步骤的仍进需要看看。
    #[test]
    fn task_lists_separate_decisions_attention_and_active() {
        let mut ui = super::super::state::bare("tester");
        let awaited: Task = serde_json::from_value(serde_json::json!({
            "id": "card-await-1",
            "job_id": "job-await-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "等你定是否继续",
            "status": "todo",
            "await_owner": true,
            "result": "执行端失联；未自动排队（执行者未接通或已回排队 2 次），接上后续跑",
            "source": "slash",
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("等你决定卡");
        let blocked: Task = serde_json::from_value(serde_json::json!({
            "id": "card-blocked-1",
            "job_id": "job-blocked-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "补生产凭据",
            "status": "inflight",
            "blocked": true,
            "conclusion": "受阻：缺少生产接口凭据",
            "result": "受阻",
            "source": "slash",
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("受阻卡");
        let stalled: Task = serde_json::from_value(serde_json::json!({
            "id": "card-stalled-1",
            "job_id": "job-stalled-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "停着等重来",
            "status": "todo",
            "result": "仍有失败步骤",
            "source": "slash",
            "steps": [{"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}],
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("停着的卡");
        let running_failed: Task = serde_json::from_value(serde_json::json!({
            "id": "card-running-failed-1",
            "job_id": "job-running-failed-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "在跑且有过失败步骤",
            "status": "inflight",
            "result": "",
            "source": "slash",
            "steps": [{"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}],
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("在跑且有失败步骤的卡");
        let running_ok: Task = serde_json::from_value(serde_json::json!({
            "id": "card-running-ok-1",
            "job_id": "job-running-ok-1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "正常在跑的卡",
            "status": "inflight",
            "result": "",
            "source": "slash",
            "created_ms": 1,
            "updated_ms": 2,
        }))
        .expect("正常在跑的卡");
        ui.task_records = vec![awaited, blocked, stalled, running_failed, running_ok];

        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Decision);
        let view = build_view(&ui, 100);
        assert_eq!(view.title, "等你决定");
        let summary = view
            .summary
            .as_ref()
            .expect("summary")
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(summary.contains("等你决定 1"), "{summary}");
        assert!(summary.contains("需要看看 3"), "{summary}");
        assert!(summary.contains("在办 1"), "{summary}");
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("等你定是否继续"), "{text}");
        assert!(!text.contains("补生产凭据"), "{text}");
        assert!(!text.contains("正常在跑的卡"), "{text}");

        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Attention);
        let view = build_view(&ui, 100);
        assert_eq!(view.title, "需要看看");
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("受阻"), "{text}");
        assert!(text.contains("有一步没做成"), "{text}");
        assert!(text.contains("补生产凭据"), "{text}");
        assert!(text.contains("停着等重来"), "{text}");
        assert!(text.contains("在跑且有过失败步骤"), "{text}");
        assert!(!text.contains("等你定是否继续"), "{text}");
        assert!(!text.contains("正常在跑的卡"), "{text}");

        open_active_tasks(&mut ui, super::super::StatusBadgeKind::Active);
        let view = build_view(&ui, 100);
        assert_eq!(view.title, "在办");
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("正常在跑的卡"), "{text}");
        assert!(text.contains("正在做"), "{text}");
        assert!(!text.contains("补生产凭据"), "{text}");
        assert!(!text.contains("停着等重来"), "{text}");
    }

    /// 三枚徽标的计数必须和点开后的清单条数一一对应：等你决定 / 需要看看（受阻+有一步没做成+上次中断）/ 在办。
    /// 不允许出现「底栏有数、点开清单空」。
    #[test]
    fn active_task_counts_match_listed_items() {
        fn task_json_extra(id: &str, status: &str) -> serde_json::Value {
            serde_json::json!({
                "id": id,
                "job_id": id,
                "scope": "room",
                "from": "mac",
                "runner": "rumi",
                "title": id,
                "status": status,
                "result": "",
                "source": "slash",
                "created_ms": 1,
                "updated_ms": 2,
            })
        }
        let mut ui = super::super::state::bare("tester");
        let mut awaited = task_json_extra("card-await", "todo");
        awaited["await_owner"] = serde_json::json!(true);
        let mut blocked = task_json_extra("card-blocked", "inflight");
        blocked["blocked"] = serde_json::json!(true);
        let mut stalled = task_json_extra("card-stalled", "todo");
        stalled["steps"] = serde_json::json!([
            {"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}
        ]);
        let mut rig_failed = task_json_extra("card-rig", "todo");
        rig_failed["result"] = serde_json::json!("Rig loop 失败：ProviderResponseError 502");
        let mut chat = task_json_extra("card-chat", "inflight");
        chat["source"] = serde_json::json!("chat");
        let records = vec![
            awaited,
            blocked,
            stalled,
            rig_failed,
            task_json_extra("card-running", "inflight"),
            task_json_extra("card-done", "done"),
            chat,
        ];
        ui.task_records = records
            .into_iter()
            .map(|json| serde_json::from_value(json).expect("卡"))
            .collect();

        let cases = [
            (super::super::StatusBadgeKind::Decision, "等你决定", 1usize),
            (super::super::StatusBadgeKind::Attention, "需要看看", 3usize),
            (super::super::StatusBadgeKind::Active, "在办", 1usize),
        ];
        for (kind, badge, expected) in cases {
            open_active_tasks(&mut ui, kind);
            let view = build_view(&ui, 100);
            let summary = view
                .summary
                .as_ref()
                .expect("summary")
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            let needle = format!("{badge} ");
            let at = summary
                .find(&needle)
                .unwrap_or_else(|| panic!("缺 {needle}：{summary}"));
            let count: usize = summary[at + needle.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or_else(|_| panic!("读不出 {needle} 的数：{summary}"));
            assert_eq!(count, expected, "{badge} 计数：{summary}");
            let listed = view
                .body
                .iter()
                .flat_map(|row| row.rendered.links.iter().flatten())
                .filter(|link| link.kind == LinkKind::Task)
                .count();
            assert_eq!(count, listed, "{badge} 计数与清单条数不一致：{summary}");
        }
    }

    #[test]
    fn task_detail_marks_awaiting_decision_in_gold() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-wait-2",
            "job_id": "job-wait-2",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "等你确认交付",
            "status": "running",
            "await_owner": true,
            "result": "需要你拍板",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
            "source": "slash",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-wait-2", None);
        let view = build_view(&ui, 80);
        let spans: Vec<_> = view.body.iter().flat_map(|r| r.rendered.spans.iter()).collect();
        let pending = spans
            .iter()
            .find(|span| span.content.contains("当前等你决定"))
            .expect("等你决定标识");
        assert_eq!(pending.style.fg, Some(ui.palette.gold));
        assert!(pending.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn task_detail_toc_anchors_sections_and_folds_and_scrolls_there() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-toc",
            "job_id": "card-toc",
            "scope": "room",
            "from": "mac",
            "runner": "mac",
            "execution_device": "Mac-Studio",
            "source": "chat",
            "title": "把 R- 参考资料并进索引",
            "status": "done",
            "conclusion": "已并进索引。",
            "goal": "把 R- 参考资料并进常驻索引，与 A- 共用目录段。",
            "result": "## 实际交付物\n\n- 改了 `src/prompts.rs`\n- 补了单测\n",
            "steps": [
                {"n": 1, "title": "bash cargo test prompts", "status": "done", "summary": "完成 (3.2s)"}
            ],
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-toc", None);

        // 面板自己的章节与折叠行都进目录：与笔记、cron 同一套导航。
        let view = build_view(&ui, 80);
        assert_eq!(
            view.toc
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["01 结论", "详细经过", "02 任务说明", "执行过程", "工程字段"]
        );
        let text: String = view
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("▍01 结论"), "{text}");

        // 展开回执：回执里作者写的小节标题是二级，不编号、不多留空白，
        // 不与面板章节「▍01 结论」混成同一层。
        ui.detail.receipt_open = true;
        let expanded: String = build_view(&ui, 80)
            .body
            .iter()
            .map(|r| r.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(expanded.contains("▍实际交付物"), "{expanded}");
        assert!(!expanded.contains("01 实际交付物"), "{expanded}");
        ui.detail.receipt_open = false;

        // 宽面板：目录走左侧窄栏，每个锚点可点。
        draw_panel(&mut ui, 120, 20);
        let jumps: Vec<(u16, u16, usize)> = ui
            .detail
            .action_marks
            .iter()
            .filter_map(|hit| match hit.kind {
                ActionKind::JumpLine(line) => Some((hit.x, hit.y, line)),
                _ => None,
            })
            .collect();
        assert_eq!(jumps.len(), 5, "五个锚点：{jumps:?}");
        // 锚点行号必须落在对应的标题/折叠行上。
        let anchors: Vec<usize> = view.toc.iter().map(|entry| entry.line).collect();
        assert!(
            anchors.windows(2).all(|w| w[0] < w[1]),
            "锚点递增：{anchors:?}"
        );
        assert_ne!(ui.detail.action_marks.len(), 0);

        // 窄面板：目录隐藏，不挤占正文。
        draw_panel(&mut ui, 64, 20);
        let jumps: Vec<_> = ui
            .detail
            .action_marks
            .iter()
            .filter(|hit| matches!(hit.kind, ActionKind::JumpLine(_)))
            .collect();
        assert!(jumps.is_empty(), "窄面板不画目录：{jumps:?}");
        assert_eq!(ui.detail.body_area.x, PAD_X, "正文回到面板左边距");
    }

    #[test]
    fn detail_top_bar_marks_kind_with_the_same_badge_across_panels() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-badge",
            "job_id": "card-badge",
            "scope": "room",
            "from": "mac",
            "runner": "mac",
            "source": "chat",
            "title": "看一行",
            "status": "done",
            "result": "",
            "created_ms": 1,
            "updated_ms": 2,
            "goal": "看一行"
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-badge", None);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("terminal");
        let area = Rect::new(0, 0, 80, 12);
        terminal
            .draw(|frame| draw(frame, &mut ui, Some(area)))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // 顶栏第一行里「任务」两个字落在强调色微标上，与笔记徽章同一枚样式。
        let badge = (0..80)
            .map(|x| &buffer[(x, 1)])
            .find(|cell| cell.symbol() == "任")
            .expect("顶栏应有类型微标");
        assert_eq!(badge.bg, ui.palette.accent);
        assert_eq!(badge.fg, ui.palette.ink);
        assert!(badge.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn task_state_only_uses_three_user_words_and_situations_live_in_second_line() {
        let ui = state::bare("tester");
        let make = |status: &str, blocked: bool, step: &str, deferred: bool| -> Task {
            let mut value = serde_json::json!({
                "id": "card-state", "job_id": "card-state", "scope": "room",
                "from": "mac", "runner": "rumi", "title": "状态展示",
                "status": status, "blocked": blocked,
                "result": "", "steps": [{"n": 1, "title": "一步", "status": step}],
                "created_ms": 1, "updated_ms": 2
            });
            if deferred {
                value["deferred"] = serde_json::json!({
                    "next_check_at_ms": 10, "interval_ms": 1000, "attempts": 1
                });
            }
            serde_json::from_value(value).expect("task")
        };
        assert_eq!(task_state(&ui, &make("inflight", true, "pending", false)).0, "在办");
        assert_eq!(task_state(&ui, &make("inflight", false, "failed", false)).0, "在办");
        assert_eq!(task_state(&ui, &make("done", true, "skipped", false)).0, "已结束");
        assert_eq!(task_state(&ui, &make("todo", false, "pending", false)).0, "在办");
        assert_eq!(task_state(&ui, &make("error", false, "pending", false)).0, "在办");
        assert_eq!(task_state(&ui, &make("unknown-raw", false, "pending", false)).0, "在办");
        let mut waiting = make("todo", false, "pending", false);
        waiting.await_owner = true;
        assert_eq!(task_state(&ui, &waiting).0, "等你决定");
        assert!(task_situation_labels(&waiting).is_empty());

        assert_eq!(
            task_situation_labels(&make("inflight", false, "pending", false)),
            vec!["正在做"]
        );
        assert_eq!(
            task_situation_labels(&make("doing", false, "pending", false)),
            vec!["上次中断"]
        );
        assert_eq!(
            task_situation_labels(&make("doing", false, "pending", true)),
            vec!["会自动复查"]
        );
        assert_eq!(
            task_situation_labels(&make("todo", false, "pending", false)),
            vec!["排队中"]
        );
        assert_eq!(
            task_situation_labels(&make("todo", true, "pending", false)),
            vec!["受阻"]
        );
        assert_eq!(
            task_situation_labels(&make("inflight", false, "failed", false)),
            vec!["正在做", "有一步没做成"]
        );
        assert_eq!(
            task_situation_labels(&make("inflight", true, "failed", false)),
            vec!["正在做", "受阻", "有一步没做成"]
        );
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

    #[test]
    fn task_protocol_blocks_are_hidden_but_prose_survives() {
        let raw = "正文第一段。\n\nRUMI_SELFCHECK {\"todos\":[{\"summary\":\"含 } 的字符串\"}]}（本卡无 steps）\n```RUMI_CONCLUSION\n{\"text\":\"已修复并通过测试\"}\n```\n中间一句。\nRUMI_COMMIT {\"sha\":\"abc1234\",\"message\":\"fix {x}\"}\nRUMI_CONCLUSION: 已修复并通过测试\n\n正文结尾。";
        let shown = strip_task_protocol(raw);
        assert!(shown.contains("正文第一段。"), "{shown}");
        assert!(shown.contains("中间一句。"), "{shown}");
        assert!(shown.contains("正文结尾。"), "{shown}");
        for forbidden in ["RUMI_SELFCHECK", "RUMI_CONCLUSION", "RUMI_COMMIT", "abc1234", "含 }", "```"] {
            assert!(!shown.contains(forbidden), "不应展示 {forbidden}: {shown}");
        }
        assert!(!shown.contains("\\n\\n\\n"), "隐藏协议块后不应留下大片空行: {shown:?}");
    }

    #[test]
    fn task_display_avoids_repeating_conclusion_in_detail_body() {
        let conclusion = "已修复并通过测试";
        let raw = "详细经过第一段。\n\n已修复并通过测试\n\nRUMI_CONCLUSION {\"text\":\"已修复并通过测试\"}";
        let shown = task_display_text(raw, conclusion);
        assert_eq!(shown, "详细经过第一段。");
        // 正文里只是正常提到相近内容，不做无依据的删改。
        let prose = "核对后确认已修复并通过测试，并补了回归。";
        assert_eq!(task_display_text(prose, conclusion), prose);
    }

    #[test]
    fn task_card_shows_conclusion_once_and_hides_protocol_fields() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-display",
            "job_id": "job-display",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "修复任务卡展示",
            "status": "done",
            "conclusion": "已修复并通过测试",
            "result": "详细经过正文第一段。\n\n已修复并通过测试\n\nRUMI_SELFCHECK {\"todos\":[{\"n\":1,\"status\":\"completed\"}]}\nRUMI_CONCLUSION {\"text\":\"已修复并通过测试\"}",
            "created_ms": 1,
            "updated_ms": 2
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-display", None);
        ui.detail.receipt_open = true;
        let view = build_task_view(&ui, "card-display", 100);
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("已修复并通过测试").count(), 1, "{text}");
        assert!(text.contains("详细经过正文第一段。"), "{text}");
        assert!(!text.contains("RUMI_SELFCHECK"), "{text}");
        assert!(!text.contains("RUMI_CONCLUSION"), "{text}");
        assert!(!text.contains("status"), "{text}");
    }

    #[test]
    fn failed_task_detail_hides_protocol_fields_from_reason() {
        let mut ui = state::bare("tester");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card-fail-display",
            "job_id": "job-fail-display",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "构建失败的任务",
            "status": "failed",
            "result": "构建失败：缺少依赖。\nRUMI_SELFCHECK {\"blocked\":{\"reason\":\"构建失败\",\"evidence\":\"cargo build\"}}",
            "created_ms": 1,
            "updated_ms": 2
        }))
        .expect("task");
        ui.detail.apply_task_detail(&task);
        open_task(&mut ui, "card-fail-display", None);
        let view = build_task_view(&ui, "card-fail-display", 100);
        let text: String = view
            .body
            .iter()
            .map(|row| row.rendered.plain.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("构建失败：缺少依赖。"), "{text}");
        assert!(!text.contains("RUMI_SELFCHECK"), "{text}");
        assert!(!text.contains("cargo build"), "{text}");
    }
}
