//! Mulling 页（原 Tasks 页）：左栏任务 / 笔记 / 定时，右侧共用详情。
//! - 列表筛选与导航；
//! - 详情与抽屉渲染；
//! - 操作提交与状态回写。

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode, MouseEventKind,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Tabs};
use ratatui::Frame;
use std::collections::{BTreeSet, HashMap};
use tokio::sync::mpsc;

use rumi_core::protocol::{ClientMsg, Phase, Scope, StepStatus, Task, TaskAction, TaskStep, RUMI};

use crate::presentation::links::{DictLink, LinkKind};

use super::{paint, Kind, UiState};

#[derive(Default)]
pub(super) struct State {
    pub(super) cron: super::cron::State,
    records: Vec<Task>,
    /// Cron 预约行（只读，不混进 records）。
    bookings: Vec<Task>,
    pub page: Page,
    pending_filter: super::task_view::Filter,
    pending_bar: Rect,
    selected: Option<String>,
    reassign: Option<ReassignForm>,
    delete_confirm: Option<String>,
    offset: usize,
    list_max: usize,
    pub(super) detail_scroll: usize,
    pub(super) detail_max: usize,
    expanded_goal: Option<String>,
    goal_toggle: bool,
    expanded_thinking: Option<String>,
    thinking_toggle: bool,
    /// Alt 按住中：值是选中的卡 id，松开即清（要终端上报单独 Alt 才有值）。
    detail_alt_hold: Option<String>,
    /// 终端上报不了单独 Alt 时的退化开关：`alt+h` 按一次展开、再按一次收起。
    detail_alt_pin: Option<String>,
    /// 事件只读面板：事件只在本机读、只在 TUI 里看，不进协议也不进 rumi_task。
    events: Option<EventsPane>,
    tabs: [Rect; 2],
    page_area: Rect,
    list: Rect,
    pub(super) detail: Rect,
    pane_mode: PaneMode,
    pub(super) focus: ListFocus,
    pub(super) notes: super::notes::State,
    pub(super) hits: Vec<(Rect, Action)>,
    external_links: Vec<(Rect, String)>,
    answers: HashMap<(String, String), AnswerDraft>,
    /// 最近删除：hub 只在用户翻这一档时下发，平时为空。
    deleted: Vec<Task>,
    last_answer: Option<rumi_core::protocol::TaskAnswer>,
    withdrawing: bool,
    pub(super) answer_focus: Option<(String, String, usize)>,
    /// 详情页底部追问行的草稿：只在这一页用，常驻且默认聚焦。
    pub(super) followup: Option<super::task_followup::Draft>,
    /// 卡上没有运行体时攒着的追问：静默窗口到了合一次带上输入重启。
    pub(super) restart: Option<super::task_followup::Restart>,
    /// 详情按需拉回来的完整记录：已结束的卡在列表快照里只有摘要。
    details: HashMap<String, Task>,
    /// 已经按哪一版（updated_ms）请求过详情，免得每一帧都重发。
    detail_requests: HashMap<String, u64>,
    detail_cache: Option<DetailLayoutCache>,
    detail_cache_hits: u64,
    detail_cache_full_builds: u64,
    detail_cache_incremental_appends: u64,
}

fn external_link_style(palette: &crate::client::theme::Palette, base: Style) -> Style {
    base.fg(palette.mention).add_modifier(Modifier::UNDERLINED)
}

pub(super) fn screen_links(ui: &UiState, area: Rect) -> Vec<(Rect, String)> {
    if ui.tasks.page != Page::Tasks || ui.tasks.reassign.is_some() {
        return Vec::new();
    }
    ui.tasks
        .external_links
        .iter()
        .filter_map(|(rect, uri)| {
            let rect = rect.intersection(area);
            (!rect.is_empty()).then(|| (rect, uri.clone()))
        })
        .collect()
}

fn mark_external_spans(
    links: &mut Vec<(Rect, String)>,
    hits: &mut Vec<(Rect, Action)>,
    line: &Line<'_>,
    area: Rect,
    open: &str,
) {
    let native_url =
        super::term_links::is_external_url(open) && !open.trim().chars().any(char::is_control);
    let mut x = area.x;
    for span in &line.spans {
        let width =
            (span.width().min(u16::MAX as usize) as u16).min(area.right().saturating_sub(x));
        if width > 0 && span.style.add_modifier.contains(Modifier::UNDERLINED) {
            let rect = Rect::new(x, area.y, width, 1);
            hits.push((rect, Action::ExternalLink(open.to_string())));
            if native_url {
                links.push((rect, open.trim().to_string()));
            }
        }
        x = x.saturating_add(width);
    }
}

struct ReassignForm {
    task_id: String,
    candidates: Vec<String>,
    choice: usize,
}

#[derive(Default, Clone)]
struct AnswerDraft {
    choice: Option<String>,
    text: String,
    cursor: usize,
    submission: Option<rumi_core::protocol::TaskAnswer>,
    sent_ms: Option<u64>,
    accepted: bool,
    error: String,
}

const ANSWER_WAIT_MS: u64 = 15_000;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    #[default]
    Current,
    Tasks,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListFocus {
    #[default]
    Tasks,
    Cron,
    Notes,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum PaneMode {
    ListOnly,
    #[default]
    Split,
    DetailOnly,
    DetailChat,
}

struct EventsPane {
    task_id: String,
    events: Vec<TaskStep>,
}

#[derive(Clone, PartialEq, Eq)]
struct DetailLayoutKey {
    task_id: String,
    width: usize,
    height: usize,
    palette: crate::client::theme::Palette,
    expanded_goal: bool,
    expanded_thinking: bool,
    /// 事件面板开着时详情整块替换，缓存也得跟着失效。
    events_open: bool,
    focus: Option<usize>,
    draft_choice: Option<String>,
    draft_text: String,
    draft_cursor: usize,
    draft_accepted: bool,
    draft_error: String,
    submit_phase: u8,
    question_id: Option<String>,
    question_option_ids: Vec<String>,
    question_allow_input: bool,
}

#[derive(Clone)]
struct DetailLayoutCache {
    key: DetailLayoutKey,
    detail: Vec<super::task_view::Detail>,
    title_lines: Vec<Line<'static>>,
    body_lines: Vec<Line<'static>>,
    answer_hits: Vec<(usize, usize, Action)>,
    focused_row: Option<usize>,
    goal_toggle: bool,
    thinking_toggle: bool,
}

#[derive(Clone)]
pub(super) enum Action {
    PendingFilter(super::task_view::Filter),
    NoteFilter(super::notes::Filter),
    NoteGroup(Option<String>),
    Select(String),
    AnswerChoice(usize),
    AnswerInput,
    AnswerSubmit,
    AnswerOpen,
    /// 详情页底部追问行：点一下回到输入态。
    FollowupInput,
    ReassignPick(usize),
    ReassignSubmit,
    ReassignCancel,
    ExternalLink(String),
    JumpNote(String),
    JumpTask(String),
    JumpCron(String),
    /// 笔记正文里的 AVG 式链接：按目标类型跳转或打开。
    DictLink(DictLink),
    /// 笔记正文与任务详情里列出的待决选项：点了直接作答（仍要 Enter 确认）。
    NoteAnswer(super::term_links::TermTarget),
    /// 定时详情 footer：停用/继续当前项。
    CronToggle,
}

/// 左栏约占内容宽度的比例，再夹在最小/最大列数之间。
const LIST_PERCENT: u16 = 38;
const LIST_MIN_COLS: u16 = 24;
const LIST_MAX_COLS: u16 = 56;
/// 列表与详情之间的空白列数。
const PANE_GAP: u16 = 3;
/// 「最近删除」这一档的组标题：标题行同时是分类标签的落点，没有标题就没有翻档入口。
const RECENTLY_DELETED: &str = "最近删除";
/// 详情至少保留的列数；空间不够时优先压缩列表。
const DETAIL_MIN_COLS: u16 = 36;
/// DetailChat 视图下右侧聊天区占比与最小宽度。
const CHAT_PERCENT: u16 = 36;
const CHAT_MIN_COLS: u16 = 80;
const DETAIL_CHAT_MIN_COLS: u16 = 120;
const NOTES_DETAIL_CHAT_DETAIL_MIN_COLS: u16 = 120;
const NOTES_DETAIL_CHAT_CHAT_MIN_COLS: u16 = 80;

/// 响应式断点档位：只按运行时终端宽度判定，没有开关、配置项或启动参数。
/// Compact（<80 列，手机 SSH 窄终端）改为上下堆叠；Regular 与 Wide 保持
/// 既有左右分栏布局不变（Wide 是回归基线）。高度不参与档位判定，只在
/// Compact 档内决定堆叠是否放得下两个可用面板（见 [`compact_stack`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Breakpoint {
    Compact,
    Regular,
    Wide,
}

const COMPACT_MAX_COLS: u16 = 80;
const WIDE_MIN_COLS: u16 = 160;

fn breakpoint(width: u16) -> Breakpoint {
    if width < COMPACT_MAX_COLS {
        Breakpoint::Compact
    } else if width < WIDE_MIN_COLS {
        Breakpoint::Regular
    } else {
        Breakpoint::Wide
    }
}

/// Compact 档 Split：列表在上方占的高度比例与上下限，详情在下方。
const COMPACT_LIST_PERCENT: u16 = 40;
const COMPACT_LIST_MIN_ROWS: u16 = 6;
const COMPACT_LIST_MAX_ROWS: u16 = 14;
/// 详情分到的最少行数（含详情列顶部固定的 1 行留白）。
const COMPACT_DETAIL_MIN_ROWS: u16 = 8;
/// Compact 档 DetailChat：详情在上方占的高度比例，对话在下方最少行数。
const COMPACT_DETAIL_CHAT_PERCENT: u16 = 50;
const COMPACT_CHAT_MIN_ROWS: u16 = 8;

/// Compact 档上下堆叠：上段按百分比取高并夹在 [top_min, top_max]，下段保底
/// bottom_min 行。高度放不下两段时返回 None，调用方退化为单栏（键位语义不变，
/// 左右键仍按原 PaneMode 循环切换）。
fn compact_stack(
    area: Rect,
    top_percent: u16,
    top_min: u16,
    top_max: u16,
    bottom_min: u16,
) -> Option<(Rect, Rect)> {
    if area.width == 0 || area.height < top_min.saturating_add(bottom_min) {
        return None;
    }
    let desired = (area.height as u32 * top_percent as u32 / 100) as u16;
    let top = desired.clamp(top_min, area.height - bottom_min).min(top_max);
    let top = Rect {
        height: top,
        ..area
    };
    let bottom = Rect {
        y: area.y + top.height,
        height: area.height - top.height,
        ..area
    };
    Some((top, bottom))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ListRow {
    Header(&'static str),
    Blank,
    Task(usize),
}

impl State {
    /// 筛选标签：活跃恒显示，已结束与最近删除有内容才出现，避免空标签占位。
    fn pending_filters(&self, records: &[&Task]) -> Vec<super::task_view::Filter> {
        use super::task_view::Filter;
        let mut tabs = vec![Filter::Active];
        if records
            .iter()
            .any(|task| Filter::Ended.matches(super::task_view::list_status(task)))
        {
            tabs.push(Filter::Ended);
        }
        if !self.deleted.is_empty() {
            tabs.push(Filter::Deleted);
        }
        tabs
    }

    /// 列表只呈现当前筛选档位的任务，筛选作用于整个列表而不是某一组。
    fn matches_pending(&self, task: &Task) -> bool {
        if self.pending_filter == super::task_view::Filter::Deleted {
            return self.deleted.iter().any(|deleted| deleted.id == task.id);
        }
        self.pending_filter
            .matches(super::task_view::list_status(task))
            && !self.deleted.iter().any(|deleted| deleted.id == task.id)
    }

    fn list_rows(&self, records: &[&Task]) -> Vec<ListRow> {
        use super::task_view::ListRow as Row;

        // 最近删除不按状态分组：它们已经不在任何状态流转里，按删除时间倒序一列看完。
        if self.pending_filter == super::task_view::Filter::Deleted {
            let mut out = vec![ListRow::Header(RECENTLY_DELETED)];
            out.extend(
                (0..records.len())
                    .filter(|index| self.matches_pending(records[*index]))
                    .map(ListRow::Task),
            );
            return out;
        }

        // 先按可见性筛出记录下标，再让 task_view 排分组，避免留下空分组标题。
        let visible: Vec<usize> = (0..records.len())
            .filter(|index| self.matches_pending(records[*index]))
            .collect();
        let statuses: Vec<&str> = visible
            .iter()
            .map(|index| super::task_view::list_status(records[*index]))
            .collect();
        let (rows, _) = super::task_view::list_rows(&statuses);
        let mut out = Vec::new();
        let mut next = 0;
        for row in rows {
            match row {
                Row::Header(name) => {
                    out.push(ListRow::Header(name));
                }
                Row::Blank => out.push(ListRow::Blank),
                Row::Task(_) => {
                    out.push(ListRow::Task(visible[next]));
                    next += 1;
                }
            }
        }
        out
    }

    pub fn sync(&mut self, records: Vec<Task>) {
        for task in &records {
            if let Some(confirmation) = &task.confirmation {
                let key = (task.id.clone(), confirmation.question.id.clone());
                let replaced = self.records.iter().any(|previous| {
                    previous.id == task.id
                        && previous.confirmation.as_ref().is_some_and(|previous| {
                            previous.question.id == confirmation.question.id
                                && previous.question.version != confirmation.question.version
                        })
                });
                if replaced {
                    self.answers.remove(&key);
                    if self
                        .answer_focus
                        .as_ref()
                        .is_some_and(|(id, question, _)| id == &key.0 && question == &key.1)
                    {
                        self.answer_focus = None;
                    }
                }
                if let Some(answer) = &confirmation.answer {
                    let draft = self
                        .answers
                        .entry((task.id.clone(), confirmation.question.id.clone()))
                        .or_default();
                    draft.choice = answer.choice.clone();
                    draft.text = answer.text.clone();
                    draft.submission = Some(answer.clone());
                    draft.accepted = true;
                    draft.sent_ms = None;
                    draft.error.clear();
                }
            }
        }
        if self
            .answer_focus
            .as_ref()
            .is_some_and(|(id, question_id, _)| {
                !records.iter().any(|task| {
                    &task.id == id
                        && task.confirmation.as_ref().is_some_and(|confirmation| {
                            &confirmation.question.id == question_id
                                && confirmation.answer.is_none()
                        })
                })
            })
        {
            self.answer_focus = None;
        }
        self.records = records;
        self.records.sort_by(Self::task_order);
        if self
            .selected
            .as_ref()
            .is_some_and(|id| !self.records.iter().any(|task| &task.id == id))
        {
            self.selected = None;
        }
        if self
            .delete_confirm
            .as_ref()
            .is_some_and(|id| !self.records.iter().any(|task| &task.id == id))
        {
            self.delete_confirm = None;
        }
    }

    pub(super) fn selected_task(&self) -> Option<&Task> {
        let id = self.selected.as_deref()?;
        let record = self
            .records
            .iter()
            .chain(&self.bookings)
            .find(|task| task.id == id);
        match (record, self.details.get(id)) {
            (Some(task), Some(detail))
                if task.steps.is_empty() && detail.updated_ms >= task.updated_ms =>
            {
                Some(detail)
            }
            _ => record,
        }
    }

    /// 选中卡按需拉回来的详情（没有就是 None）。渲染侧要自己持有，别让它借用着 `ui`。
    pub(super) fn selected_detail(&self) -> Option<Task> {
        self.details.get(self.selected.as_deref()?).cloned()
    }

    pub(super) fn apply_detail(&mut self, task: Task) {
        self.detail_requests.remove(&task.id);
        self.details.insert(task.id.clone(), task);
    }

    /// 详情按需：列表快照对已结束的卡只带摘要，选中时补一次完整记录。
    pub(super) fn request_detail(&mut self, net: &mpsc::Sender<ClientMsg>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(task) = self.records.iter().find(|task| task.id == id) else {
            return;
        };
        let updated = task.updated_ms;
        if !task.steps.is_empty() || self.detail_requests.get(&id) == Some(&updated) {
            return;
        }
        if self
            .details
            .get(&id)
            .is_some_and(|detail| detail.updated_ms >= updated)
        {
            return;
        }
        if net
            .try_send(ClientMsg::TaskDetail { id: id.clone() })
            .is_ok()
        {
            self.detail_requests.insert(id, updated);
        }
    }

    pub fn sync_crons(&mut self, items: Vec<rumi_core::protocol::CronItem>) {
        self.cron.sync(items);
        self.refresh_bookings(rumi_core::protocol::now_ms() as i64);
    }

    pub(super) fn refresh_bookings(&mut self, now: i64) {
        self.bookings = super::cron::bookings(&self.cron.items, now);
    }

    /// 列表要画的：真实任务 + 预约行，按分组稳定排序。
    fn shown(&self) -> Vec<Task> {
        if self.pending_filter == super::task_view::Filter::Deleted {
            let mut deleted = self.deleted.clone();
            deleted.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
            return deleted;
        }
        let mut all: Vec<Task> = self.records.iter().chain(&self.bookings).cloned().collect();
        all.sort_by(Self::task_order);
        all
    }

    /// hub 回的最近删除：只留当前档要看的那批，其它档不受影响。
    pub(super) fn set_deleted(&mut self, tasks: Vec<Task>) {
        self.deleted = tasks;
        if self.pending_filter != super::task_view::Filter::Deleted
            && !self.deleted.is_empty()
            && self
                .deleted
                .iter()
                .any(|task| Some(&task.id) == self.selected.as_ref())
        {
            // 选中的那条刚好被删了：换到别的档时别让它继续挂在选中位。
            self.selected = None;
        }
    }

    fn task_order(a: &Task, b: &Task) -> std::cmp::Ordering {
        let group = |task: &Task| super::task_view::group(super::task_view::list_status(task));
        group(a).cmp(&group(b)).then_with(|| {
            if group(a) == super::task_view::group("running") {
                b.priority
                    .cmp(&a.priority)
                    .then_with(|| a.created_ms.cmp(&b.created_ms))
                    .then_with(|| a.id.cmp(&b.id))
            } else {
                let queue = |task: &Task| match task.queue_order {
                    0 => u64::MAX,
                    order => order,
                };
                queue(a).cmp(&queue(b))
            }
        })
    }

    pub(super) fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub(super) fn records(&self) -> &[Task] {
        &self.records
    }

    /// 词条点击：写入或复用同一提交草稿。
    pub(super) fn begin_term_answer(
        &mut self,
        task_id: &str,
        question_id: &str,
        version: &str,
        option_id: &str,
    ) -> Result<rumi_core::protocol::TaskAnswer, String> {
        let key = (task_id.to_string(), question_id.to_string());
        let draft = self.answers.entry(key).or_default();
        if draft.accepted {
            return Err("该问题已处理".into());
        }
        if draft
            .sent_ms
            .is_some_and(|sent| rumi_core::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
        {
            if let Some(answer) = draft.submission.clone() {
                return Ok(answer);
            }
        }
        if let Some(answer) = draft.submission.clone() {
            if answer.version == version && answer.choice.as_deref() == Some(option_id) {
                return Ok(answer);
            }
            if draft.sent_ms.is_some() {
                return Err("回答结果未知，请稍后再试".into());
            }
        }
        draft.choice = Some(option_id.to_string());
        draft.error.clear();
        let answer = rumi_core::protocol::TaskAnswer {
            task_id: task_id.to_string(),
            question_id: question_id.to_string(),
            version: version.to_string(),
            submission_id: rumi_core::protocol::nid(),
            choice: Some(option_id.to_string()),
            text: String::new(),
        };
        draft.submission = Some(answer.clone());
        Ok(answer)
    }

    pub(super) fn mark_term_answer_sent(&mut self, task_id: &str, question_id: &str) {
        if let Some(draft) = self
            .answers
            .get_mut(&(task_id.to_string(), question_id.to_string()))
        {
            draft.sent_ms = Some(rumi_core::protocol::now_ms());
            draft.error.clear();
            self.last_answer = draft.submission.clone();
            self.withdrawing = false;
        }
    }

    pub(super) fn withdraw_receipt(
        &mut self,
        answer: &rumi_core::protocol::TaskAnswer,
        accepted: bool,
    ) -> bool {
        if self.last_answer.as_ref() != Some(answer) || !self.withdrawing {
            return false;
        }
        self.withdrawing = false;
        if accepted {
            self.last_answer = None;
        }
        true
    }

    pub(super) fn clear_term_answer_submission(&mut self, task_id: &str, question_id: &str) {
        if let Some(draft) = self
            .answers
            .get_mut(&(task_id.to_string(), question_id.to_string()))
        {
            draft.sent_ms = None;
            draft.submission = None;
            draft.error = "回答没发出去，请重试".into();
        }
    }

    pub(super) fn answer_receipt(
        &mut self,
        task_id: String,
        question_id: String,
        submission_id: String,
        accepted: bool,
        error: Option<String>,
    ) {
        let key = (task_id, question_id);
        let Some(draft) = self.answers.get_mut(&key) else {
            return;
        };
        if !draft
            .submission
            .as_ref()
            .is_some_and(|answer| answer.submission_id == submission_id)
        {
            return;
        }
        // 已收到权威成功后，较早的失败回执不能撤销成功。
        if draft.accepted {
            return;
        }
        draft.sent_ms = None;
        draft.accepted = accepted;
        draft.error = error.unwrap_or_default();
        if accepted
            && self
                .answer_focus
                .as_ref()
                .is_some_and(|(id, question_id, _)| id == &key.0 && question_id == &key.1)
        {
            self.answer_focus = None;
        }
        if !accepted {
            draft.submission = None;
            if draft.error.is_empty() {
                draft.error = "提交被拒绝，请刷新后重试".into();
            }
        }
    }

    pub(super) fn delete_confirm_for(&self, selected: &str) -> bool {
        self.delete_confirm.as_deref() == Some(selected)
    }
}

fn sanitize_detail_title(raw: &str, task: &Task) -> String {
    let mut parts = raw.split(" · ");
    let Some(first) = parts.next() else {
        return raw.to_string();
    };
    let result = task.result.trim();
    let runner = task.runner.trim();
    let mut out = vec![first.to_string()];
    for part in parts {
        let item = part.trim();
        if !result.is_empty() && item == result {
            continue;
        }
        if !runner.is_empty()
            && (item == format!("@{runner}") || item == format!("agent: {runner}"))
        {
            continue;
        }
        if item == "基础信息" {
            continue;
        }
        out.push(part.to_string());
    }
    if out.len() == 1 {
        out[0].clone()
    } else {
        out.join(" · ")
    }
}

/// 终态：已结束、不会再自己动的任务。blocked 仍等人，不算。
fn finished(status: &str) -> bool {
    matches!(
        status,
        "done"
            | "accepted"
            | "error"
            | "cancelled"
            | "canceled"
            | "stopped"
            | "cleared"
            | "not_executed"
    )
}

/// 列表行：选中=正文色加粗；未选未完成=mist；未选已完成=dim（同提示文字）。
fn row_style(palette: &crate::client::theme::Palette, selected: bool, status: &str) -> Style {
    if selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else if finished(status) {
        Style::default().fg(palette.dim)
    } else {
        Style::default().fg(palette.mist)
    }
}

/// 状态字符配色：待决=gold、运行中=accent、其余=dim；选中行跟随加粗。
fn glyph_style(palette: &crate::client::theme::Palette, status: &str, selected: bool) -> Style {
    let color = match super::task_view::group(status) {
        0 => palette.gold,
        1 => palette.accent,
        _ => palette.dim,
    };
    let style = Style::default().fg(color);
    if selected {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

fn submit_phase(draft: &AnswerDraft) -> u8 {
    if draft.accepted {
        1
    } else if draft
        .sent_ms
        .is_some_and(|sent| rumi_core::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
    {
        2
    } else if draft.submission.is_some() {
        3
    } else if !draft.error.is_empty() {
        4
    } else {
        0
    }
}

fn can_incremental_append_additions<'a>(
    cached: &'a [super::task_view::Detail],
    current: &'a [super::task_view::Detail],
) -> Option<&'a [super::task_view::Detail]> {
    if current.len() <= cached.len() {
        return None;
    }
    let stable_prefix =
        cached
            .iter()
            .zip(current.iter())
            .all(|(left, right)| match (left, right) {
                (super::task_view::Detail::Meta(left), super::task_view::Detail::Meta(right))
                    if left.starts_with("更新：") && right.starts_with("更新：") =>
                {
                    true
                }
                (
                    super::task_view::Detail::Addition {
                        source: left_source,
                        job_id: left_job_id,
                        round: left_round,
                        text: left_text,
                        ..
                    },
                    super::task_view::Detail::Addition {
                        source: right_source,
                        job_id: right_job_id,
                        round: right_round,
                        text: right_text,
                        ..
                    },
                ) => {
                    left_source == right_source
                        && left_job_id == right_job_id
                        && left_round == right_round
                        && left_text == right_text
                }
                _ => left == right,
            });
    if !stable_prefix {
        return None;
    }
    let appended = &current[cached.len()..];
    if appended
        .iter()
        .all(|line| matches!(line, super::task_view::Detail::Addition { .. }))
    {
        Some(appended)
    } else {
        None
    }
}

/// 「新增要求」正文的样式：追问句本体加粗，与详情页分区标题同源（mist + BOLD）。
/// `<< 来源` 那段前缀仍是 dim，加粗只落在追问原文上。
fn addition_style(palette: &super::theme::Palette) -> Style {
    Style::default()
        .fg(palette.mist)
        .add_modifier(Modifier::BOLD)
}

fn render_addition_lines(
    source: &str,
    text: &str,
    width: usize,
    style_dim: Style,
    style_text: Style,
) -> Vec<Line<'static>> {
    let prefix = format!("<< {source} ");
    let prefix_width = unicode_width::UnicodeWidthStr::width(prefix.as_str());
    let indent = if prefix_width < width {
        prefix_width
    } else {
        0
    };
    let mut out = Vec::new();
    for (row, text) in text
        .lines()
        .chain(text.is_empty().then_some(""))
        .enumerate()
    {
        let mut content = Vec::new();
        if indent == 0 && row == 0 {
            content.push(Span::styled(prefix.clone(), style_dim));
        }
        content.push(Span::styled(text.to_string(), style_text));
        for (wrapped_row, content) in
            paint::wrap_spans(content, width.saturating_sub(indent).max(1))
                .into_iter()
                .enumerate()
        {
            let mut spans = Vec::new();
            if indent > 0 {
                spans.push(Span::styled(
                    if row == 0 && wrapped_row == 0 {
                        prefix.clone()
                    } else {
                        " ".repeat(indent)
                    },
                    style_dim,
                ));
            }
            spans.extend(content);
            out.push(Line::from(spans));
        }
    }
    out
}

pub(super) fn set_page(ui: &mut UiState, page: Page) {
    if ui.tasks.page != page {
        ui.tasks.reassign = None;
    }
    ui.tasks.page = page;
    ui.tasks.delete_confirm = None;
    ui.tasks.detail_alt_hold = None;
    ui.tasks.detail_alt_pin = None;
    ui.selection_anchor = None;
    ui.selection_end = None;
    ui.transcript_size = (0, 0);
    ui.ask_marks.clear();
    ui.reply_marks.clear();
    ui.name_marks.clear();
    ui.link_marks.clear();
    ui.tasks.hits.clear();
}

pub(super) fn horizontal_pane_key(ui: &mut UiState, right: bool) {
    if note_focused(ui) && ui.tasks.notes.selected.is_some() {
        // Notes 两态：← 恒等到 DetailChat（左详情＋右对话），→ 恒等到 Split，幂等；无中间态。
        ui.tasks.pane_mode = if right {
            PaneMode::Split
        } else {
            PaneMode::DetailChat
        };
        return;
    }
    if note_focused(ui) {
        // Notes 段未选中：全屏详情不可达，残留态归位 Split；其余只在 ListOnly / Split 间循环。
        if ui.tasks.pane_mode == PaneMode::DetailOnly {
            ui.tasks.pane_mode = PaneMode::Split;
            return;
        }
        ui.tasks.pane_mode = match (ui.tasks.pane_mode, right) {
            (PaneMode::Split, false) => PaneMode::ListOnly,
            (PaneMode::ListOnly, true) => PaneMode::Split,
            (mode, _) => mode,
        };
        return;
    }
    if right {
        if ui.tasks.pane_mode == PaneMode::DetailOnly && can_open_detail_chat(ui) {
            ui.tasks.pane_mode = PaneMode::DetailChat;
            return;
        }
        cycle_pane_key(ui, true);
        return;
    }
    cycle_pane_key(ui, false);
}

pub(super) fn cycle_pane_key(ui: &mut UiState, right: bool) {
    ui.tasks.pane_mode = match (ui.tasks.pane_mode, right) {
        (PaneMode::Split, true) => PaneMode::DetailOnly,
        (PaneMode::Split, false) => PaneMode::ListOnly,
        (PaneMode::ListOnly, true) => PaneMode::Split,
        (PaneMode::DetailOnly, false) => PaneMode::Split,
        (PaneMode::DetailChat, _) => PaneMode::DetailOnly,
        (mode, _) => mode,
    };
}

pub(super) fn toggle(ui: &mut UiState) {
    set_page(
        ui,
        match ui.tasks.page {
            Page::Current => Page::Tasks,
            Page::Tasks => Page::Current,
        },
    );
}

/// Shift+Tab：反向切页。
pub(super) fn toggle_back(ui: &mut UiState) {
    set_page(
        ui,
        match ui.tasks.page {
            Page::Current => Page::Tasks,
            Page::Tasks => Page::Current,
        },
    );
}

/// 筛选行左侧分组名列的宽度：Tasks 与 Notes 共用，标签才能同列。
const FILTER_LABEL_COLS: u16 = 6;

pub(super) fn tab_style(ui: &UiState, selected: bool) -> Style {
    if selected {
        Style::default()
            .fg(ui.palette.ink)
            .bg(ui.palette.accent)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        Style::default().fg(ui.palette.dim)
    }
}

pub(super) fn layout(frame: &mut Frame, ui: &mut UiState, area: Rect) -> Option<Rect> {
    ui.tasks.hits.clear();
    ui.tasks.external_links.clear();
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(0),
        ])
        .split(area);
    let header = Rect {
        height: areas[0].height.min(1),
        ..areas[0]
    };
    let tab_titles = [" Current ", " Mulling "];
    let widths = tab_titles
        .iter()
        .map(|title| Line::from(*title).width() as u16)
        .collect::<Vec<_>>();
    ui.tasks.tabs = [
        Rect {
            width: widths[0].min(header.width),
            ..header
        },
        Rect {
            x: header.x + (widths[0].saturating_add(1)).min(header.width),
            width: header
                .width
                .saturating_sub(widths[0].saturating_add(1))
                .min(widths[1]),
            ..header
        },
    ];
    frame.render_widget(
        Tabs::new(tab_titles)
            .padding("", "")
            .divider(" ")
            .select(match ui.tasks.page {
                Page::Current => 0,
                Page::Tasks => 1,
            })
            .style(tab_style(ui, false))
            .highlight_style(tab_style(ui, true)),
        header,
    );
    let tabs_width = widths.iter().sum::<u16>() + 1;
    let version_area = Rect {
        x: header.x + tabs_width.min(header.width),
        width: header.width.saturating_sub(tabs_width),
        ..header
    };
    frame.render_widget(
        Paragraph::new(crate::build_title())
            .alignment(ratatui::layout::Alignment::Right)
            .style(Style::default().fg(ui.palette.dim)),
        version_area,
    );
    ui.tasks.page_area = areas[2];
    if ui.tasks.page == Page::Tasks {
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        ui.tasks
            .refresh_bookings(rumi_core::protocol::now_ms() as i64);
        let records: Vec<_> = ui
            .tasks
            .shown()
            .into_iter()
            .filter(|task| task.scope == Scope::Room)
            .collect();
        draw_tasks(frame, ui, areas[2], &records);
        if ui.tasks.reassign.is_some() {
            draw_reassign(frame, ui, areas[2]);
        } else if ui.tasks.answer_focus.is_some() {
            draw_answer_modal(frame, ui, areas[2]);
        }
        return None;
    }
    // 设备运行情况不再压在输入框上方：版本号下方竖排，一台设备一行，右对齐。
    // 首行占用原来的空行，多出来的行从对话正文里让出来。
    // 设备行在对话正文之上，滚动条不会盖到，右缘与版本号对齐。
    let device_width = areas[2].width;
    let device_lines = super::activity::pool_device_lines(ui, device_width);
    let top = areas[1].y;
    let rows = (device_lines.len() as u16).min(areas[2].bottom().saturating_sub(top));
    if rows == 0 {
        return Some(areas[2]);
    }
    frame.render_widget(
        Paragraph::new(device_lines),
        Rect {
            y: top,
            height: rows,
            width: device_width,
            ..areas[2]
        },
    );
    let work = Rect {
        y: top + rows,
        height: areas[2].bottom().saturating_sub(top + rows),
        ..areas[2]
    };
    ui.tasks.page_area = work;
    Some(work)
}

/// 后台 lane：定时、任务执行、agent 派发、执行器派单。这些条目单独排在任务页，
/// 与用户消息触发的交互 lane 不共用一个会话。
fn background_lane(task: &Task) -> bool {
    matches!(
        task.source.as_str(),
        "cron" | "agent" | "send" | "api" | "audit"
    )
}

fn task_live_status(ui: &UiState, job_id: &str) -> Option<String> {
    ui.bubbles
        .iter()
        .rev()
        .find(|bubble| {
            bubble.kind == Kind::Llm
                && bubble.job_id.as_deref() == Some(job_id)
                && matches!(
                    bubble.phase,
                    Phase::Thinking | Phase::Streaming | Phase::Note
                )
                && !bubble.status.trim().is_empty()
        })
        .map(|bubble| bubble.status.clone())
}

fn row_hit(ui: &mut UiState, area: Rect, row: u16, action: Action) {
    if row < area.height {
        ui.tasks.hits.push((
            Rect {
                y: area.y + row,
                height: 1,
                ..area
            },
            action,
        ));
    }
}

fn device_dimension_enabled(ui: &UiState) -> bool {
    if ui.linked_device_count > 1 {
        return true;
    }
    let devices: BTreeSet<String> = ui
        .devices
        .iter()
        .map(|seat| seat.device.trim().to_string())
        .chain(
            ui.tasks
                .records
                .iter()
                .map(|task| task.execution_device.trim().to_string()),
        )
        .chain(ui.tasks.records.iter().filter_map(|task| {
            rumi_core::protocol::device_agent_parts(&task.runner).map(|(_, device, _)| device)
        }))
        .filter(|device| !device.is_empty())
        .collect();
    devices.len() > 1
}

fn task_execution_name_device(ui: &UiState, task: &Task) -> Option<(String, String)> {
    let runner_parts = rumi_core::protocol::device_agent_parts(&task.runner);
    let runner_owner = runner_parts
        .as_ref()
        .map(|(owner, _, _)| owner.trim().to_string());
    let runner_device = runner_parts
        .as_ref()
        .map(|(_, device, _)| device.trim().to_string());
    let runner_agent = runner_parts
        .as_ref()
        .map(|(_, _, agent)| agent.trim().to_string());
    let device = task.execution_device.trim();
    let device = if !device.is_empty() {
        device.to_string()
    } else if let Some(runner_device) = runner_device {
        if runner_device.is_empty() {
            return None;
        }
        runner_device
    } else {
        return None;
    };
    let runner_is_wildcard = runner_owner.as_deref() == Some("*");
    let owner_from_runner = runner_owner.and_then(|owner| {
        if owner.is_empty() || owner == "*" {
            None
        } else {
            Some(owner)
        }
    });
    let owner_from_device = ui
        .devices
        .iter()
        .find(|seat| seat.device == device)
        .map(|seat| seat.name.clone())
        .filter(|name| !name.is_empty());
    let owner_from_backend = ui
        .backends
        .iter()
        .find(|backend| backend.name == task.runner)
        .map(|backend| backend.owner.trim().to_string())
        .filter(|owner| !owner.is_empty());
    let owner = owner_from_runner
        .or(owner_from_device)
        .or(owner_from_backend)
        .or_else(|| runner_agent.filter(|_| runner_is_wildcard))
        .unwrap_or_else(|| task.runner.clone());
    Some((owner, device))
}

fn show_task_execution_label(ui: &UiState, task: &Task) -> bool {
    rumi_core::protocol::is_device_agent_target(&task.runner)
        || (device_dimension_enabled(ui) && !task.execution_device.is_empty())
}

fn task_execution_label(ui: &UiState, task: &Task) -> Option<String> {
    if !show_task_execution_label(ui, task) {
        return None;
    }
    let (owner, device) = task_execution_name_device(ui, task)?;
    Some(format!("{owner}({device})"))
}

pub(super) fn tab_start(titles: &[&str], selected: usize, available: usize) -> usize {
    let mut start = 0;
    let mut width = titles[..=selected]
        .iter()
        .map(|title| Line::from(*title).width() + 2)
        .sum::<usize>()
        + selected;
    while width > available && start < selected {
        width -= Line::from(titles[start]).width() + 3;
        start += 1;
    }
    start
}

/// 空列表要说清是「没数据」还是「没连上 hub」：任务与定时都由 hub 推，
/// 笔记读本地盘。以前一律写“暂无任务”，断线时看起来就像数据被删了。
pub(super) fn empty_hint(ui: &UiState, fallback: &str) -> String {
    if ui.conn_error.is_some() {
        "未连上 hub（任务与定时靠 hub 推）".to_string()
    } else {
        fallback.to_string()
    }
}

/// 详情栏空格大，多给一句原因和分线：哪个能看、哪个不能看。
pub(super) fn empty_detail(ui: &UiState, fallback: &str) -> String {
    match &ui.conn_error {
        Some(why) => format!("未连上 hub：{why}（笔记读本地盘，任务与定时需 hub）"),
        None => fallback.to_string(),
    }
}

/// 列表筛选行：左边一列固定宽度的分组名，右边一排可点标签。
/// Tasks 和 Notes 的筛选行都用「分类」作标题，共用同一套列宽和翻页行为。
pub(super) fn draw_filter_row(
    frame: &mut Frame,
    ui: &mut UiState,
    area: Rect,
    label: &str,
    titles: &[&str],
    selected: usize,
    action: &dyn Fn(usize) -> Action,
) {
    let indent = 2.min(area.width.saturating_sub(5));
    let label_width = FILTER_LABEL_COLS.min(area.width.saturating_sub(indent + 2));
    let label_area = Rect::new(area.x + indent, area.y, label_width, area.height);
    // 这一行盖在首个分组标题上，标题比标签长时尾巴会漏出来，先补齐成固定列宽。
    let used = Line::from(label).width();
    let mut label_text = label.to_string();
    if used < label_width as usize {
        label_text.push_str(&" ".repeat(label_width as usize - used));
    }
    frame.render_widget(
        Paragraph::new(label_text).style(Style::default().fg(ui.palette.dim)),
        label_area,
    );
    let gap = u16::from(area.right().saturating_sub(label_area.right()) > 2);
    let area = Rect::new(
        label_area.right() + gap,
        area.y,
        area.right().saturating_sub(label_area.right() + gap),
        area.height,
    );
    if area.is_empty() || titles.is_empty() {
        return;
    }
    // 两侧各留一列给翻页箭头：翻得了就画，翻不了留空，标签位置不随页数跳动。
    let tabs_area = if area.width >= 4 {
        Rect::new(area.x + 1, area.y, area.width - 2, 1)
    } else {
        area
    };
    let start = tab_start(titles, selected, tabs_area.width as usize);
    // 只画放得下的完整标签，剩下的交给 < >，不把字切开。
    let mut end = start;
    let mut used = 0usize;
    for (index, title) in titles.iter().enumerate().skip(start) {
        let step = Line::from(*title).width() + 2 + usize::from(index > start);
        if used + step > tabs_area.width as usize {
            break;
        }
        used += step;
        end = index + 1;
    }
    let end = end.max((start + 1).min(titles.len()));
    if tabs_area.width < area.width {
        for (x, glyph, target) in [
            (area.x, "<", (start > 0).then(|| start - 1)),
            (area.right() - 1, ">", (end < titles.len()).then_some(end)),
        ] {
            let Some(target) = target else { continue };
            let rect = Rect::new(x, area.y, 1, 1);
            frame.render_widget(Paragraph::new(glyph).style(tab_style(ui, false)), rect);
            ui.tasks.hits.push((rect, action(target)));
        }
    }
    frame.render_widget(
        Tabs::new(titles[start..end].iter().map(|title| format!(" {title} ")))
            .padding("", "")
            .divider(" ")
            .select(selected.saturating_sub(start))
            .style(tab_style(ui, false))
            .highlight_style(tab_style(ui, true)),
        tabs_area,
    );
    let mut x = tabs_area.x;
    for (position, title) in titles.iter().enumerate().take(end).skip(start) {
        let width = (Line::from(*title).width() + 2).min((tabs_area.right() - x) as usize) as u16;
        ui.tasks
            .hits
            .push((Rect::new(x, area.y, width, 1), action(position)));
        x = x.saturating_add(width).saturating_add(1);
    }
}

pub(super) fn begin_compose(ui: &mut UiState, runner: String) {
    if !ui.input.is_empty() || !ui.images.is_empty() {
        ui.toast = "current 有草稿，先发送或清空".into();
        return;
    }
    ui.input = if runner.is_empty() {
        String::new()
    } else {
        format!("@{runner} ")
    };
    ui.cursor = ui.input.chars().count();
    set_page(ui, Page::Current);
}

fn assignee_is_missing(task: &Task) -> bool {
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return false;
    }
    task.result.contains(crate::ledger::task::MISSING_ASSIGNEE)
        || crate::executor::is_archived_name(&crate::data_dir_or_default(), &task.runner)
}

fn missing_assignee_label(task: &Task) -> Option<String> {
    assignee_is_missing(task).then(|| crate::ledger::task::MISSING_ASSIGNEE.to_string())
}

fn reassign_candidates(ui: &UiState) -> Vec<String> {
    let mut names = vec![RUMI.to_string()];
    names.extend(super::agents::configured_executors());
    for device in &ui.devices {
        if device.device.trim().is_empty() {
            continue;
        }
        names.push(rumi_core::protocol::device_agent_target(
            &device.name,
            &device.device,
            RUMI,
        ));
    }
    for name in ui.agents.iter().chain(ui.peers.iter()) {
        let name = name.trim();
        if !name.is_empty() && !rumi_core::protocol::is_rumi(name) {
            names.push(name.to_string());
        }
    }
    let mut rest = names.split_off(1);
    rest.sort();
    rest.dedup();
    rest.retain(|name| name != RUMI);
    names.extend(rest);
    names
}

pub(super) fn begin_reassign(ui: &mut UiState) {
    ui.tasks.delete_confirm = None;
    let Some((task_id, status)) = ui
        .tasks
        .selected_task()
        .map(|task| (task.id.clone(), task.status.clone()))
    else {
        ui.toast = "先选中任务再改派".into();
        return;
    };
    if super::cron::is_booking(&task_id) {
        ui.toast = "预约行只读，不能改派".into();
        return;
    }
    if matches!(status.as_str(), "done" | "accepted" | "cleared") {
        ui.toast = "已完成的任务不能改派".into();
        return;
    }
    if matches!(status.as_str(), "inflight" | "running" | "tool-wait") {
        ui.toast = "请先停止任务再改派".into();
        return;
    }
    let candidates = reassign_candidates(ui);
    if candidates.is_empty() {
        ui.toast = "没有可指派的执行者".into();
        return;
    }
    ui.tasks.reassign = Some(ReassignForm {
        task_id,
        candidates,
        choice: 0,
    });
    ui.toast = "选择新的执行者，回车确认，Esc 取消".into();
}

pub(super) fn reassign_key(
    ui: &mut UiState,
    key: KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    let Some(form) = &mut ui.tasks.reassign else {
        return false;
    };
    if key.kind != KeyEventKind::Press {
        return true;
    }
    match key.code {
        KeyCode::Esc => ui.tasks.reassign = None,
        KeyCode::Enter => submit_reassign(ui, net),
        KeyCode::Up | KeyCode::BackTab => {
            form.choice = form.choice.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Tab => {
            if form.choice + 1 < form.candidates.len() {
                form.choice += 1;
            }
        }
        _ => {}
    }
    true
}

fn submit_reassign(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(form) = ui.tasks.reassign.as_ref() else {
        return;
    };
    let Some(runner) = form.candidates.get(form.choice).cloned() else {
        ui.toast = "请选择执行者".into();
        return;
    };
    let id = form.task_id.clone();
    let msg = ClientMsg::TaskReassign {
        id,
        runner: runner.clone(),
        note: None,
        from: None,
    };
    ui.toast = if net.is_some_and(|net| net.try_send(msg).is_ok()) {
        ui.tasks.reassign = None;
        format!("已发送改派请求：{runner}")
    } else {
        "改派请求没发出去，请检查连接".into()
    };
}

fn draw_answer_modal(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let Some((task_id, question_id, focus)) = ui.tasks.answer_focus.clone() else {
        return;
    };
    let Some(task) = ui.tasks.records.iter().find(|task| task.id == task_id) else {
        ui.tasks.answer_focus = None;
        return;
    };
    let Some(confirmation) = task
        .confirmation
        .as_ref()
        .filter(|c| c.question.id == question_id)
    else {
        ui.tasks.answer_focus = None;
        return;
    };
    ui.tasks.hits.clear();
    ui.transcript_size = (0, 0);
    ui.selectable_lines.clear();
    frame.render_widget(Clear, area);
    let width = area.width.min(84).max(1);
    let height = area
        .height
        .min((confirmation.question.options.len() as u16 + 8).max(10));
    let dialog = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let block = Block::default().borders(Borders::ALL).title("回答任务追问");
    let inner = block.inner(dialog);
    frame.render_widget(block, dialog);
    let question = &confirmation.question;
    let parts = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    let title = format!("{} · {}", task.title, question.title);
    frame.render_widget(
        Paragraph::new(vec![Line::raw(title), Line::raw(question.prompt.as_str())])
            .wrap(ratatui::widgets::Wrap { trim: true }),
        parts[0],
    );
    let key = (task_id.clone(), question_id.clone());
    let draft = ui.tasks.answers.get(&key).cloned().unwrap_or_default();
    let mut options = Vec::new();
    for (index, option) in question.options.iter().enumerate() {
        let selected = draft.choice.as_deref() == Some(option.id.as_str());
        let active = focus == index;
        let row = options.len() as u16;
        options.push(Line::styled(
            format!(
                "{} {}. {}",
                if selected { "●" } else { "○" },
                index + 1,
                option.label
            ),
            row_style(&ui.palette, active, ""),
        ));
        ui.tasks.hits.push((
            Rect::new(parts[1].x, parts[1].y + row, parts[1].width, 1),
            Action::AnswerChoice(index),
        ));
    }
    let input_index = question.options.len();
    if question.allow_input {
        let mut text = draft.text.clone();
        if draft.submission.is_none() {
            let byte = text
                .char_indices()
                .nth(draft.cursor)
                .map_or(text.len(), |(i, _)| i);
            text.insert_str(byte, "▏");
        }
        let row = options.len() as u16;
        options.push(Line::styled(
            format!("输入：{text}"),
            row_style(&ui.palette, focus == input_index, ""),
        ));
        ui.tasks.hits.push((
            Rect::new(parts[1].x, parts[1].y + row, parts[1].width, 1),
            Action::AnswerInput,
        ));
    }
    frame.render_widget(
        Paragraph::new(options).wrap(ratatui::widgets::Wrap { trim: true }),
        parts[1],
    );
    let submit = if draft.accepted {
        "已提交 · 回答已接收（不代表任务完成）".to_string()
    } else if draft
        .sent_ms
        .is_some_and(|sent| rumi_core::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
    {
        "提交中 · 等待回执".to_string()
    } else if draft.submission.is_some() {
        format!(
            "重试同一回答 · {}",
            if draft.error.is_empty() {
                "未收到回执，回答已保留"
            } else {
                &draft.error
            }
        )
    } else if !draft.error.is_empty() {
        format!("提交回答 · {}", draft.error)
    } else {
        "提交回答".to_string()
    };
    frame.render_widget(
        Paragraph::new(submit.clone()).style(Style::default().fg(if draft.error.is_empty() {
            ui.palette.accent
        } else {
            ui.palette.err
        })),
        parts[2],
    );
    ui.tasks.hits.push((parts[2], Action::AnswerSubmit));
}

fn draw_reassign(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let Some(form) = &ui.tasks.reassign else {
        return;
    };
    ui.tasks.hits.clear();
    ui.transcript_size = (0, 0);
    ui.selectable_lines.clear();
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title("改派任务 · 选择执行者");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(inner);
    frame.render_widget(Paragraph::new(format!("任务 {}", form.task_id)), parts[0]);
    let start = form
        .choice
        .min(form.candidates.len().saturating_sub(1))
        .saturating_sub(parts[1].height.saturating_sub(1) as usize);
    let mut lines = Vec::new();
    for (index, name) in form
        .candidates
        .iter()
        .enumerate()
        .skip(start)
        .take(parts[1].height as usize)
    {
        let selected = form.choice == index;
        lines.push(Line::styled(
            format!("{} {name}", if selected { "›" } else { " " }),
            row_style(&ui.palette, selected, ""),
        ));
        ui.tasks.hits.push((
            Rect::new(
                parts[1].x,
                parts[1].y + lines.len() as u16 - 1,
                parts[1].width,
                1,
            ),
            Action::ReassignPick(index),
        ));
    }
    frame.render_widget(Paragraph::new(lines), parts[1]);
    frame.render_widget(Paragraph::new("[改派]  [取消]"), parts[2]);
    let submit_width = 6.min(parts[2].width);
    ui.tasks.hits.push((
        Rect {
            width: submit_width,
            ..parts[2]
        },
        Action::ReassignSubmit,
    ));
    if parts[2].width > submit_width {
        ui.tasks.hits.push((
            Rect::new(
                parts[2].x + submit_width,
                parts[2].y,
                parts[2].width - submit_width,
                parts[2].height,
            ),
            Action::ReassignCancel,
        ));
    }
}

const SECTION_MIN: u16 = 6;
const EMPTY_SECTION: u16 = 2;
const SECTION_DIVIDER: u16 = 1;

pub(super) fn task_focused(ui: &UiState) -> bool {
    ui.tasks.page == Page::Tasks && ui.tasks.focus == ListFocus::Tasks
}

pub(super) fn cron_focused(ui: &UiState) -> bool {
    ui.tasks.page == Page::Tasks && ui.tasks.focus == ListFocus::Cron
}

pub(super) fn note_focused(ui: &UiState) -> bool {
    ui.tasks.page == Page::Tasks && ui.tasks.focus == ListFocus::Notes
}

pub(super) fn notes_detail_visible(ui: &UiState) -> bool {
    note_focused(ui) && ui.tasks.pane_mode != PaneMode::ListOnly
}

pub(super) fn notes_chat_mode(ui: &UiState) -> bool {
    ui.tasks.page == Page::Tasks
        && ui.tasks.pane_mode == PaneMode::DetailChat
        && (ui.tasks.focus != ListFocus::Notes || ui.tasks.notes.selected.is_some())
}

/// Notes 段的「详情＋对话」：输入框像 current 页一样进通栏底栏，
/// 对话列只留 conversation 正文，不再把输入框挤在对话列里。
pub(super) fn notes_detail_chat(ui: &UiState) -> bool {
    note_focused(ui)
        && ui.tasks.pane_mode == PaneMode::DetailChat
        && ui.tasks.notes.selected.is_some()
}

pub(super) fn detail_chat_input_active(ui: &UiState) -> bool {
    notes_chat_mode(ui)
        && ui.tasks.reassign.is_none()
        && ui.tasks.answer_focus.is_none()
        && !super::task_followup::focused(ui)
}

pub(super) fn leave_notes_chat(ui: &mut UiState) {
    if ui.tasks.pane_mode != PaneMode::DetailChat {
        return;
    }
    // Notes 段没有全屏详情中间态：直接回默认 Split；Tasks/Cron 保持原退出路径。
    ui.tasks.pane_mode = if note_focused(ui) {
        PaneMode::Split
    } else {
        PaneMode::DetailOnly
    };
}

pub(super) fn select_note(ui: &mut UiState, name: &str) {
    super::notes::refresh(&mut ui.tasks.notes);
    if !ui
        .tasks
        .notes
        .entries
        .iter()
        .any(|entry| super::notes::same_note(&entry.name, name))
    {
        ui.toast = "笔记不存在".into();
        return;
    }
    let stored = ui
        .tasks
        .notes
        .entries
        .iter()
        .find(|entry| super::notes::same_note(&entry.name, name))
        .map(|entry| entry.name.clone())
        .unwrap_or_else(|| name.to_string());
    ui.tasks.focus = ListFocus::Notes;
    ui.tasks.notes.reveal(&stored);
    ui.tasks.notes.selected = Some(stored);
    ui.tasks.detail_scroll = 0;
    ui.tasks.answer_focus = None;
    ui.tasks.delete_confirm = None;
}

pub(super) fn select_cron(ui: &mut UiState, id: &str) {
    if !ui.tasks.cron.items.iter().any(|item| item.id == id) {
        ui.toast = "找不到这条定时".into();
        return;
    }
    ui.tasks.focus = ListFocus::Cron;
    ui.tasks.cron.selected = Some(id.to_string());
    ui.tasks.cron.detail_scroll = 0;
    ui.tasks.answer_focus = None;
}

/// 笔记正文里的 AVG 式链接落地：任务 -> 任务卡，笔记 -> 笔记页，网址 -> 浏览器，
pub(super) fn follow_dict_link(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &DictLink,
) {
    match &link.kind {
        LinkKind::Url => {
            ui.toast = match super::term_links::open_in_browser(&link.target) {
                Ok(()) => format!("已打开 {}", link.target),
                Err(error) => error,
            };
        }
        LinkKind::External => {
            ui.toast = match super::term_links::open_registered_link(&link.target) {
                Ok(()) => format!("已打开 {}", link.target),
                Err(error) => error,
            };
        }
        LinkKind::Note | LinkKind::Task => follow_note_or_task(ui, net, &link.target),
        LinkKind::Cmd => ui.toast = format!("命令未执行：{}", link.target),
        LinkKind::ExecutorActionConfirm => {
            let sent = net.is_some_and(|net| {
                net.try_send(ClientMsg::ExecutorActionConfirm {
                    confirmation_id: link.target.clone(),
                })
                .is_ok()
            });
            ui.toast = if sent {
                "已提交确认，等待执行回执".into()
            } else {
                "确认未提交（未连接或队列已满）".into()
            };
        }
        LinkKind::Other(kind) => ui.toast = format!("不支持的链接类型：{kind}"),
    }
}

/// 先按任务 id、再按任务标题精确匹配，最后退到同名笔记。
fn follow_note_or_task(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, target: &str) {
    let wanted = target.trim();
    if wanted.is_empty() {
        ui.toast = "链接目标为空".into();
        return;
    }
    let hit = ui
        .tasks
        .records()
        .iter()
        .find(|task| matches_link_target(task, wanted))
        .map(|task| task.id.clone());
    if let Some(id) = hit {
        remember_note_link(ui, net, &id);
        select_task_row(ui, id);
        return;
    }
    super::notes::refresh_now(&mut ui.tasks.notes);
    if ui
        .tasks
        .notes
        .entries
        .iter()
        .any(|entry| super::notes::same_note(&entry.name, wanted))
    {
        select_note(ui, wanted);
        return;
    }
    ui.toast = format!("找不到目标：{wanted}");
}

/// 链接目标命中任务：先精确命中 id，再按标题整串匹配。
pub(super) fn matches_link_target(task: &Task, target: &str) -> bool {
    let wanted = target.trim();
    !wanted.is_empty() && (task.id == wanted || task.title.trim() == wanted)
}

/// 笔记里点开任务时，把这条关系登记成任务卡上的 kind=note 链接：
/// 任务卡随后出现「相关笔记」，笔记里这条链接也变成「已关联」的颜色。
/// 写盘失败只提示，不挡跳转。
fn remember_note_link(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, task_id: &str) {
    let Some(note) = super::notes::active_note(ui) else {
        return;
    };
    let note = crate::note_name::stem(&note).to_string();
    if ui
        .tasks
        .records
        .iter()
        .any(|task| task.id == task_id && super::notes::has_note_link(task, &note))
    {
        return;
    }
    match super::notes::link_note_to_task(&crate::data_dir_or_default(), task_id, &note) {
        Ok(()) => {
            super::notes::attach_note_link(&mut ui.tasks.records, task_id, &note);
            if let Some(net) = net {
                let _ = net.try_send(super::net_apply::tasks_request(ui));
            }
        }
        Err(error) => ui.toast = format!("关联笔记未写入：{error}"),
    }
}

pub(super) fn note_chat_sent(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    if !notes_chat_mode(ui)
        || ui.tasks.focus != ListFocus::Notes
        || ui.tasks.notes.selected.is_none()
    {
        return;
    }
    let Some(task_id) = ui.tasks.selected.clone() else {
        return;
    };
    remember_note_link(ui, net, &task_id);
}

fn select_task_row(ui: &mut UiState, id: String) {
    ui.tasks.focus = ListFocus::Tasks;
    ui.tasks.selected = Some(id);
    ui.tasks.detail_scroll = 0;
    ui.tasks.answer_focus = None;
    ui.tasks.delete_confirm = None;
    ui.tasks.expanded_goal = None;
    ui.tasks.goal_toggle = false;
    ui.tasks.expanded_thinking = None;
    ui.tasks.thinking_toggle = false;
    ui.tasks.detail_alt_hold = None;
    ui.tasks.detail_alt_pin = None;
    ui.tasks.events = None;
}

fn pending_task_refs<'a>(ui: &UiState, records: &'a [&Task]) -> Vec<&'a Task> {
    records
        .iter()
        .copied()
        .filter(|task| ui.tasks.matches_pending(task))
        .collect()
}

fn reconcile_mulling(ui: &mut UiState, records: &[&Task]) {
    let has_tasks = records.iter().any(|task| ui.tasks.matches_pending(task));
    let has_cron = !ui.tasks.cron.items.is_empty();
    let has_notes = !ui.tasks.notes.entries.is_empty();
    if ui.tasks.selected.as_ref().is_none_or(|id| {
        !records
            .iter()
            .any(|task| task.id == *id && ui.tasks.matches_pending(task))
    }) {
        ui.tasks.selected = records
            .iter()
            .find(|task| ui.tasks.matches_pending(task))
            .map(|task| task.id.clone());
        if ui.tasks.focus == ListFocus::Tasks {
            ui.tasks.detail_scroll = 0;
        }
    }
    let fallback = |prefer: ListFocus| {
        if prefer == ListFocus::Tasks && has_tasks
            || prefer == ListFocus::Cron && has_cron
            || prefer == ListFocus::Notes && has_notes
        {
            prefer
        } else if has_tasks {
            ListFocus::Tasks
        } else if has_notes {
            ListFocus::Notes
        } else {
            ListFocus::Cron
        }
    };
    ui.tasks.focus = match ui.tasks.focus {
        ListFocus::Tasks if has_tasks => ListFocus::Tasks,
        ListFocus::Cron if has_cron => ListFocus::Cron,
        ListFocus::Notes if has_notes => ListFocus::Notes,
        current => fallback(current),
    };
}

fn content_section_height(empty: bool, content_rows: usize) -> u16 {
    if empty {
        EMPTY_SECTION
    } else {
        1u16.saturating_add((content_rows as u16).max(1))
    }
}

/// 按内容所需高度，入参顺序即左栏渲染顺序：Notes / Tasks / Cron。
/// 总高未超出时不拉高任何一段，空白留在底部；超出时先压最高的一段，
/// 每段保底 min(内容, 6) 行，仍放不下再继续压到至少 1 行。
fn section_heights(total: u16, needed: [u16; 3]) -> [u16; 3] {
    let dividers = SECTION_DIVIDER.saturating_mul(2);
    let used = needed[0]
        .saturating_add(needed[1])
        .saturating_add(needed[2])
        .saturating_add(dividers);
    if used <= total {
        return needed;
    }
    let floors = needed.map(|height| height.min(SECTION_MIN));
    let mut heights = needed;
    let mut overflow = used - total;
    while overflow > 0 {
        let Some((index, _)) = heights
            .iter()
            .enumerate()
            .filter(|(index, height)| **height > floors[*index])
            .max_by_key(|(_, height)| *height)
        else {
            let Some((index, _)) = heights
                .iter()
                .enumerate()
                .filter(|(_, height)| **height > 1)
                .max_by_key(|(_, height)| *height)
            else {
                break;
            };
            heights[index] -= 1;
            overflow -= 1;
            continue;
        };
        heights[index] -= 1;
        overflow -= 1;
    }
    heights
}

fn split_left_sections(area: Rect, needed: [u16; 3]) -> [Rect; 3] {
    if area.height == 0 {
        return [Rect::default(); 3];
    }
    let heights = section_heights(area.height, needed);
    let mut y = area.y;
    let mut out = [Rect::default(); 3];
    for (index, height) in heights.into_iter().enumerate() {
        out[index] = Rect {
            y,
            height: height.min(area.bottom().saturating_sub(y)),
            ..area
        };
        y = y
            .saturating_add(out[index].height)
            .saturating_add(SECTION_DIVIDER);
        y = y.min(area.bottom());
    }
    out
}

fn draw_section_chrome(
    frame: &mut Frame,
    ui: &UiState,
    area: Rect,
    title: &str,
    focused: bool,
) -> Rect {
    if area.is_empty() {
        return area;
    }
    let style = if focused {
        Style::default()
            .fg(ui.palette.mist)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ui.palette.dim)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(format!("  {title}"), style))),
        Rect { height: 1, ..area },
    );
    Rect {
        x: area.x.saturating_add(2),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(1),
    }
}

fn draw_dividers(frame: &mut Frame, ui: &UiState, column: Rect, sections: &[Rect; 3]) {
    for pair in sections.windows(2) {
        let below = pair[0].bottom();
        if below < pair[1].y && below < column.bottom() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "─".repeat(column.width as usize),
                    Style::default().fg(ui.palette.dim),
                ))),
                Rect {
                    y: below,
                    height: 1,
                    ..column
                },
            );
        }
    }
}

fn list_column_width(total: u16) -> u16 {
    if total <= PANE_GAP {
        return total;
    }
    let remaining = total.saturating_sub(PANE_GAP);
    let desired = total.saturating_mul(LIST_PERCENT) / 100;
    let max_for_detail = remaining.saturating_sub(DETAIL_MIN_COLS.min(remaining.saturating_sub(1)));
    desired
        .clamp(LIST_MIN_COLS, LIST_MAX_COLS)
        .min(max_for_detail.max(1))
        .min(remaining)
}

fn can_open_detail_chat(ui: &UiState) -> bool {
    ui.tasks.page == Page::Tasks
        && matches!(
            ui.tasks.focus,
            ListFocus::Tasks | ListFocus::Cron | ListFocus::Notes
        )
}

fn split_detail_chat_columns(total: Rect) -> (Rect, Rect) {
    if total.is_empty() {
        return (Rect::default(), Rect::default());
    }
    let min_total = PANE_GAP
        .saturating_add(DETAIL_CHAT_MIN_COLS)
        .saturating_add(CHAT_MIN_COLS);
    if total.width < min_total {
        return (total, Rect::default());
    }
    let remaining = total.width.saturating_sub(PANE_GAP);
    let max_chat = remaining.saturating_sub(DETAIL_CHAT_MIN_COLS);
    let desired = remaining.saturating_mul(CHAT_PERCENT) / 100;
    let chat_width = desired.clamp(CHAT_MIN_COLS, max_chat);
    let gap = PANE_GAP.min(total.width.saturating_sub(chat_width));
    let left_width = total.width.saturating_sub(gap).saturating_sub(chat_width);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(left_width),
            Constraint::Length(gap),
            Constraint::Length(chat_width),
        ])
        .split(total);
    (columns[0], columns[2])
}

fn layout_task_columns(content: Rect, pane_mode: PaneMode, focus: ListFocus) -> (Rect, Rect, Rect) {
    let compact = breakpoint(content.width) == Breakpoint::Compact;
    let notes_detail_chat = pane_mode == PaneMode::DetailChat && focus == ListFocus::Notes;
    let (list_column, raw_detail_column) = match pane_mode {
        // 窄屏堆叠：列表在上、详情在下，各自独立滚动；高度不够时只画列表，
        // 右键仍切到 DetailOnly 全宽看详情。
        PaneMode::Split if compact => compact_stack(
            content,
            COMPACT_LIST_PERCENT,
            COMPACT_LIST_MIN_ROWS,
            COMPACT_LIST_MAX_ROWS,
            COMPACT_DETAIL_MIN_ROWS,
        )
        .unwrap_or((content, Rect::default())),
        PaneMode::Split => {
            let list_width = list_column_width(content.width);
            let gap = PANE_GAP.min(content.width.saturating_sub(list_width));
            let columns = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(list_width),
                    Constraint::Length(gap),
                    Constraint::Min(0),
                ])
                .split(content);
            (columns[0], columns[2])
        }
        PaneMode::ListOnly => (content, Rect::default()),
        PaneMode::DetailOnly => (Rect::default(), fullscreen_detail_column(content)),
        // DetailChat 不走全屏详情阅读宽上限，直接按外层全宽再做详情/对话分栏。
        PaneMode::DetailChat => (Rect::default(), content),
    };
    let raw_detail_column = Rect {
        y: raw_detail_column.y + raw_detail_column.height.min(1),
        height: raw_detail_column.height.saturating_sub(1),
        ..raw_detail_column
    };
    let (detail_column, chat_column) = if compact && pane_mode == PaneMode::DetailChat {
        // 窄屏 DetailChat（含 Notes）：详情在上、对话在下；放不下对话时只画详情，
        // 与宽屏放不下两栏时的退化口径一致。
        compact_stack(
            raw_detail_column,
            COMPACT_DETAIL_CHAT_PERCENT,
            COMPACT_DETAIL_MIN_ROWS,
            u16::MAX,
            COMPACT_CHAT_MIN_ROWS,
        )
        .unwrap_or((raw_detail_column, Rect::default()))
    } else if notes_detail_chat {
        split_notes_detail_chat_columns(raw_detail_column)
    } else if pane_mode == PaneMode::DetailChat {
        split_detail_chat_columns(raw_detail_column)
    } else {
        (raw_detail_column, Rect::default())
    };
    (list_column, detail_column, chat_column)
}

fn split_notes_detail_chat_columns(total: Rect) -> (Rect, Rect) {
    if total.is_empty() {
        return (Rect::default(), Rect::default());
    }
    let required = NOTES_DETAIL_CHAT_DETAIL_MIN_COLS + NOTES_DETAIL_CHAT_CHAT_MIN_COLS;
    let (detail_width, chat_width) = if total.width >= required {
        let desired = total.width.saturating_mul(CHAT_PERCENT) / 100;
        let max_chat = total
            .width
            .saturating_sub(NOTES_DETAIL_CHAT_DETAIL_MIN_COLS);
        let chat = desired.clamp(
            NOTES_DETAIL_CHAT_CHAT_MIN_COLS,
            max_chat.max(NOTES_DETAIL_CHAT_CHAT_MIN_COLS),
        );
        (total.width.saturating_sub(chat), chat)
    } else {
        // 小于 200 列时仍按 120/80 硬下限分栏，绘制时裁剪可见区域。
        (
            NOTES_DETAIL_CHAT_DETAIL_MIN_COLS,
            NOTES_DETAIL_CHAT_CHAT_MIN_COLS,
        )
    };
    let detail = Rect {
        x: total.x,
        y: total.y,
        width: detail_width,
        height: total.height,
    };
    let chat = Rect {
        x: detail.right(),
        y: total.y,
        width: chat_width,
        height: total.height,
    };
    (detail, chat)
}

fn draw_tasks(frame: &mut Frame, ui: &mut UiState, inner: Rect, records: &[Task]) {
    let previous_list = ui.tasks.list;
    ui.tasks.list = Rect::default();
    ui.tasks.detail = Rect::default();
    ui.tasks.pending_bar = Rect::default();
    if inner.is_empty() {
        return;
    }
    let records: Vec<_> = records.iter().collect();
    if !ui
        .tasks
        .pending_filters(&records)
        .contains(&ui.tasks.pending_filter)
    {
        ui.tasks.pending_filter = super::task_view::Filter::Active;
    }
    reconcile_mulling(ui, &records);
    if ui.tasks.focus == ListFocus::Notes
        && ui.tasks.notes.selected.is_none()
        && matches!(
            ui.tasks.pane_mode,
            PaneMode::DetailChat | PaneMode::DetailOnly
        )
    {
        // Notes 段没有全屏详情：取消选中后残留态归位默认 Split。
        ui.tasks.pane_mode = PaneMode::Split;
    } else if ui.tasks.pane_mode == PaneMode::DetailChat && !can_open_detail_chat(ui) {
        ui.tasks.pane_mode = PaneMode::DetailOnly;
    }
    let content = inner;
    let (list_column, detail_column, chat_column) =
        layout_task_columns(content, ui.tasks.pane_mode, ui.tasks.focus);
    let (detail_column, chat_column) =
        if ui.tasks.focus == ListFocus::Notes && ui.tasks.pane_mode == PaneMode::DetailChat {
            (
                detail_column.intersection(content),
                chat_column.intersection(content),
            )
        } else {
            (detail_column, chat_column)
        };
    let tasks_empty = pending_task_refs(ui, &records).is_empty();
    let cron_empty = ui.tasks.cron.items.is_empty();
    let notes_empty = ui.tasks.notes.entries.is_empty();
    // 顺序即左栏渲染顺序：Notes / Tasks / Cron。
    let notes_rows = if notes_empty {
        0
    } else {
        // 分类标签 / 分组 / 搜索框 / 截断提示各占几行由 notes 自己算，这里不重复推导。
        ui.tasks.notes.visible_len().max(1) + ui.tasks.notes.header_rows()
    };
    let (sections, rows) = if list_column.is_empty() {
        ([Rect::default(); 3], Vec::new())
    } else {
        let rows = ui.tasks.list_rows(&records);
        let needed = [
            content_section_height(notes_empty, notes_rows),
            content_section_height(tasks_empty, rows.len()),
            content_section_height(
                cron_empty,
                super::cron::list_row_count(&ui.tasks.cron.items),
            ),
        ];
        (split_left_sections(list_column, needed), rows)
    };
    if !list_column.is_empty() {
        draw_dividers(frame, ui, list_column, &sections);
    }
    let task_section = sections[1];
    if !task_section.is_empty() {
        let list_area = draw_section_chrome(
            frame,
            ui,
            task_section,
            "Tasks",
            ui.tasks.focus == ListFocus::Tasks,
        );
        ui.tasks.list = list_area;
        if list_area.height > 1
            && (previous_list.width != list_area.width || previous_list.height != list_area.height)
        {
            if let Some(selected_row) = rows.iter().position(|row| {
                matches!(row, ListRow::Task(index) if Some(&records[*index].id) == ui.tasks.selected.as_ref())
            }) {
                if selected_row <= ui.tasks.offset {
                    ui.tasks.offset = selected_row.saturating_sub(1);
                } else if selected_row >= ui.tasks.offset + list_area.height as usize {
                    ui.tasks.offset = selected_row.saturating_sub(list_area.height as usize - 1);
                }
            }
        }
        ui.tasks.list_max = rows.len().saturating_sub(list_area.height as usize);
        ui.tasks.offset = ui.tasks.offset.min(ui.tasks.list_max);
        let mut lines = Vec::new();
        let mut pending_tabs = Vec::new();
        let pending_filters = ui.tasks.pending_filters(&records);
        for (i, row) in rows
            .iter()
            .skip(ui.tasks.offset)
            .take(list_area.height as usize)
            .enumerate()
        {
            let row = if i == 0 {
                rows[..=ui.tasks.offset]
                    .iter()
                    .rev()
                    .find(|row| matches!(row, ListRow::Header(_)))
                    .unwrap_or(row)
            } else {
                row
            };
            let task = match row {
                ListRow::Blank => {
                    lines.push(Line::default());
                    continue;
                }
                ListRow::Header(name) => {
                    if pending_tabs.is_empty() {
                        pending_tabs.push(Rect::new(
                            list_area.x,
                            list_area.y + i as u16,
                            list_area.width.saturating_sub(paint::SCROLLBAR_RESERVE),
                            1,
                        ));
                        // 兜底渲染首行标题，即使 secondary tabs 空间不足也不让首行空着。
                        lines.push(Line::from(Span::styled(
                            format!("  {name}"),
                            Style::default().fg(ui.palette.dim),
                        )));
                        continue;
                    }
                    let mut spans = vec![Span::styled(
                        format!("  {name}"),
                        Style::default().fg(ui.palette.dim),
                    )];
                    if *name == super::task_view::GROUPS[super::task_view::group("blocked")] {
                        let count = records
                            .iter()
                            .filter(|task| {
                                super::task_view::group(super::task_view::list_status(task))
                                    == super::task_view::group("blocked")
                            })
                            .count();
                        spans.push(Span::styled(
                            format!(" {count}"),
                            Style::default().fg(ui.palette.dim),
                        ));
                    }
                    if *name == super::task_view::GROUPS[super::task_view::group("inflight")] {
                        spans.push(Span::raw(" "));
                        spans.extend(super::activity::pool_spans(ui));
                    }
                    lines.push(Line::from(spans));
                    continue;
                }
                ListRow::Task(index) => records[*index],
            };
            let selected =
                ui.tasks.focus == ListFocus::Tasks && Some(&task.id) == ui.tasks.selected.as_ref();
            let mark = if selected { "› " } else { "  " };
            let glyph = super::task_view::list_glyph(super::task_view::list_status(task));
            let width = list_area.width.saturating_sub(paint::SCROLLBAR_RESERVE) as usize;
            let mut suffix = Vec::new();
            if background_lane(task) {
                suffix.push("后台".to_string());
            }
            if task.status == "blocked" && super::task_view::pending_confirmation(task).is_none() {
                suffix.push("阻塞".to_string());
            }
            // 排队序号放在标题之后，正文起点才能与 Cron / Notes 同列。
            if task.queue_order > 0 {
                suffix.push(format!("#{}", task.queue_order));
            }
            if let Some(executor) = task_execution_label(ui, task) {
                suffix.push(executor);
            }
            if let Some(missing) = missing_assignee_label(task) {
                suffix.push(missing);
            }
            if let Some(link) = task.external_links.first() {
                suffix.push(super::task_view::external_link_label(link));
            }
            let row_body = if suffix.is_empty() {
                crate::heading_line(&task.title)
            } else {
                format!(
                    "{} · {}",
                    crate::heading_line(&task.title),
                    suffix.join(" · ")
                )
            };
            let style = row_style(&ui.palette, selected, &task.status);
            let glyph_style = glyph_style(&ui.palette, &task.status, selected);
            let mut lead = vec![
                Span::styled(mark, style),
                Span::styled(format!("{glyph} "), glyph_style),
            ];
            if let Some(link) = task.external_links.first() {
                let label = super::task_view::external_link_label(link);
                let marker = format!(" · {label}");
                if let Some(head) = row_body.strip_suffix(marker.as_str()) {
                    lead.push(Span::styled(head.to_string(), style));
                    lead.push(Span::styled(" · ", style));
                    lead.push(Span::styled(label, external_link_style(&ui.palette, style)));
                    let line = Line::from(lead);
                    mark_external_spans(
                        &mut ui.tasks.external_links,
                        &mut ui.tasks.hits,
                        &line,
                        Rect::new(list_area.x, list_area.y + i as u16, width as u16, 1),
                        &link.open,
                    );
                    row_hit(ui, list_area, i as u16, Action::Select(task.id.clone()));
                    lines.push(line);
                    continue;
                }
            }
            row_hit(ui, list_area, i as u16, Action::Select(task.id.clone()));
            lead.push(Span::styled(row_body, style));
            lines.push(Line::from(lead));
        }
        let list_len = rows.len();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                width: list_area.width.saturating_sub(paint::SCROLLBAR_RESERVE),
                ..list_area
            },
        );
        for area in pending_tabs {
            ui.tasks.pending_bar = area;
            let titles: Vec<_> = pending_filters
                .iter()
                .map(|filter| filter.label())
                .collect();
            let selected = pending_filters
                .iter()
                .position(|filter| *filter == ui.tasks.pending_filter)
                .unwrap_or(0);
            draw_filter_row(frame, ui, area, "分类", &titles, selected, &|index| {
                Action::PendingFilter(pending_filters[index])
            });
        }
        paint::scrollbar(frame, list_area, list_len, ui.tasks.offset, &ui.palette);
        if tasks_empty && !list_area.is_empty() {
            frame.render_widget(
                Paragraph::new(empty_hint(ui, "暂无任务"))
                    .style(Style::default().fg(ui.palette.dim)),
                list_area,
            );
        }
    } else {
        ui.tasks.list = Rect::default();
        ui.tasks.list_max = 0;
        ui.tasks.offset = 0;
    }
    if !sections[0].is_empty() {
        let notes_list = draw_section_chrome(
            frame,
            ui,
            sections[0],
            "Notes",
            ui.tasks.focus == ListFocus::Notes,
        );
        super::notes::draw_list(frame, ui, notes_list, ui.tasks.focus == ListFocus::Notes);
    }
    if !sections[2].is_empty() {
        let cron_list = draw_section_chrome(
            frame,
            ui,
            sections[2],
            "Cron",
            ui.tasks.focus == ListFocus::Cron,
        );
        super::cron::draw_list(frame, ui, cron_list, ui.tasks.focus == ListFocus::Cron);
    }
    ui.tasks.detail = detail_column;
    if !detail_column.is_empty() {
        match ui.tasks.focus {
            ListFocus::Notes => {
                let related = ui.tasks.records().to_vec();
                super::notes::draw_detail(frame, ui, detail_column, &related);
                if !chat_column.is_empty() {
                    super::frame::draw_detail_chat(frame, ui, chat_column);
                }
                return;
            }
            ListFocus::Cron => {
                super::cron::draw_detail(frame, ui, detail_column);
                if !chat_column.is_empty() {
                    super::frame::draw_detail_chat(frame, ui, chat_column);
                }
                return;
            }
            ListFocus::Tasks => {}
        }
    }
    let selected = records
        .iter()
        .find(|task| Some(&task.id) == ui.tasks.selected.as_ref())
        .copied();
    let cached = ui.tasks.selected_detail();
    let Some(task) = selected.map(|task| match &cached {
        Some(detail) if task.steps.is_empty() && detail.updated_ms >= task.updated_ms => detail,
        _ => task,
    }) else {
        ui.tasks.detail = detail_column;
        ui.tasks.detail_max = 0;
        ui.tasks.goal_toggle = false;
        ui.tasks.expanded_goal = None;
        ui.tasks.thinking_toggle = false;
        ui.tasks.expanded_thinking = None;
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        if !detail_column.is_empty() {
            let empty = if tasks_empty && cron_empty && notes_empty {
                "暂无内容".to_string()
            } else {
                empty_hint(ui, "暂无任务")
            };
            frame.render_widget(
                Paragraph::new(empty).style(Style::default().fg(ui.palette.dim)),
                paint::detail_inner(detail_column),
            );
        }
        if !chat_column.is_empty() {
            super::frame::draw_detail_chat(frame, ui, chat_column);
        }
        return;
    };
    if ui.tasks.expanded_goal.as_ref() != Some(&task.id) {
        ui.tasks.expanded_goal = None;
    }
    if ui.tasks.expanded_thinking.as_ref() != Some(&task.id) {
        ui.tasks.expanded_thinking = None;
    }
    // Alt 展开态跟着卡走：换了卡就收起，不留死状态。
    if ui.tasks.detail_alt_hold.as_ref() != Some(&task.id) {
        ui.tasks.detail_alt_hold = None;
    }
    if ui.tasks.detail_alt_pin.as_ref() != Some(&task.id) {
        ui.tasks.detail_alt_pin = None;
    }
    let updated = crate::ledger::format_ts(task.updated_ms);
    let live = task_live_status(ui, &task.job_id)
        .or_else(|| {
            (task.status == "queued"
                && rumi_core::protocol::is_device_agent_target(&task.runner)
                && !task.result.is_empty())
            .then(|| task.result.clone())
        })
        .or_else(|| {
            missing_assignee_label(task).or_else(|| {
                task.result
                    .contains(crate::ledger::task::MISSING_ASSIGNEE)
                    .then(|| task.result.clone())
            })
        });
    let mut task_display = (*task).clone();
    if let Some(confirmation) = &mut task_display.confirmation {
        if let Some(draft) = ui
            .tasks
            .answers
            .get(&(task.id.clone(), confirmation.question.id.clone()))
            .filter(|draft| draft.accepted)
        {
            confirmation.answer = draft.submission.clone();
        }
    }
    let mut detail = super::task_view::detail(
        &task_display,
        &task_display.steps,
        live.as_deref(),
        &updated,
    );
    let mut top_fields: Vec<super::task_view::Detail> = Vec::new();
    // 后台 lane 的条目用独立会话，不占聊天上下文，这里标出来。
    if background_lane(task) {
        top_fields.push(super::task_view::Detail::Meta(
            "会话：后台 lane（独立会话，不写聊天历史）".into(),
        ));
    }
    if live.as_deref().map_or(true, |text| {
        !text.contains(crate::ledger::task::MISSING_ASSIGNEE)
    }) {
        if let Some(missing) = missing_assignee_label(task) {
            top_fields.push(super::task_view::Detail::Meta(missing));
        }
    }
    if !task.cron.is_empty() && !super::cron::is_booking(&task.id) {
        let name = ui
            .tasks
            .cron
            .name_of(&task.cron)
            .unwrap_or(&task.cron)
            .to_string();
        top_fields.push(super::task_view::Detail::Meta(format!("来自定时：{name}")));
    }
    if !top_fields.is_empty() {
        let at = detail
            .iter()
            .position(|row| matches!(row, super::task_view::Detail::Title(_)))
            .map_or(0, |index| index + 1);
        detail.splice(at..at, top_fields);
    }

    let events_open = ui
        .tasks
        .events
        .as_ref()
        .is_some_and(|pane| pane.task_id == task.id);
    if events_open {
        let events = ui
            .tasks
            .events
            .as_ref()
            .map(|pane| pane.events.clone())
            .unwrap_or_default();
        detail = super::task_view::events_detail(&events);
    }

    if detail_column.is_empty() {
        ui.tasks.detail = Rect::default();
        ui.tasks.detail_max = 0;
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        if !chat_column.is_empty() {
            super::frame::draw_detail_chat(frame, ui, chat_column);
        }
        return;
    }
    let draft = task
        .confirmation
        .as_ref()
        .map(|confirmation| {
            ui.tasks
                .answers
                .get(&(task.id.clone(), confirmation.question.id.clone()))
                .cloned()
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let question = task
        .confirmation
        .as_ref()
        .map(|confirmation| &confirmation.question);
    // 底部只留真动作（回答/重试回答）。展示态切换与导航不再占这一行：
    // 展开推理走 t、回对话走 tab，状态栏都有提示。没有动作时连 footer 行都不切。
    let mut controls: Vec<(Action, &'static str)> = Vec::new();
    let answering = ui
        .tasks
        .answer_focus
        .as_ref()
        .is_some_and(|(id, question_id, _)| {
            question.is_some_and(|q| id == &task.id && question_id == &q.id)
        });
    let pending = task
        .confirmation
        .as_ref()
        .is_some_and(|c| c.answer.is_none());
    if pending && !answering {
        controls.push((Action::AnswerOpen, "回答"));
        if draft.submission.is_some() && !draft.accepted {
            controls.push((Action::AnswerSubmit, "重试回答"));
        }
    }
    // 底部追问底栏：行数跟着草稿折行与控件走，多行向上撑开、底部不动。
    // 草稿在这里补齐：有选中卡就有一行占位，按 i 才进输入。
    super::task_followup::ensure(ui);
    let followup_cols = paint::detail_inner(detail_column).width.max(1);
    let band = super::task_followup::band_rows(ui, followup_cols, !controls.is_empty());
    let (column, followup_strip) = super::task_followup::reserve(detail_column, band);
    // 四行都切出来时，可点控件改由底栏自己画，footer 不再单切一行；
    // 区域太矮切不出底栏就退回今天的口径：正文优先，控件仍占正文底部一行。
    let shell = super::detail::Shell::open(
        frame,
        column,
        followup_strip.is_none() && !controls.is_empty(),
    );
    let footer = shell.footer;
    let detail_area = shell.body;
    let width = detail_area.width.max(1) as usize;
    let expanded = ui.tasks.expanded_goal.as_ref() == Some(&task.id);
    let expanded_thinking = ui.tasks.expanded_thinking.as_ref() == Some(&task.id);
    let focus = ui
        .tasks
        .answer_focus
        .as_ref()
        .and_then(|(id, question_id, focus)| {
            (id == &task.id && question.is_some_and(|q| question_id == &q.id)).then_some(*focus)
        });
    let key = DetailLayoutKey {
        task_id: task.id.clone(),
        width,
        height: detail_area.height as usize,
        palette: ui.palette,
        expanded_goal: expanded,
        expanded_thinking,
        events_open,
        focus,
        draft_choice: draft.choice.clone(),
        draft_text: draft.text.clone(),
        draft_cursor: draft.cursor,
        draft_accepted: draft.accepted,
        draft_error: draft.error.clone(),
        submit_phase: submit_phase(&draft),
        question_id: question.map(|q| q.id.clone()),
        question_option_ids: question
            .map(|q| q.options.iter().map(|option| option.id.clone()).collect())
            .unwrap_or_default(),
        question_allow_input: question.is_some_and(|q| q.allow_input),
    };
    let mut title_lines: Vec<Line<'static>> = Vec::new();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut answer_hits: Vec<(usize, usize, Action)> = Vec::new();
    let mut focused_row: Option<usize> = None;
    let mut goal_toggle = false;
    let mut thinking_toggle = false;
    let mut cache_used = false;
    if let Some(cache) = ui.tasks.detail_cache.as_mut() {
        if cache.key == key && cache.detail == detail {
            ui.tasks.detail_cache_hits = ui.tasks.detail_cache_hits.saturating_add(1);
            title_lines = cache.title_lines.clone();
            lines = cache.body_lines.clone();
            answer_hits = cache.answer_hits.clone();
            focused_row = cache.focused_row;
            goal_toggle = cache.goal_toggle;
            thinking_toggle = cache.thinking_toggle;
            cache_used = true;
        } else if cache.key == key {
            if let Some(appended) = can_incremental_append_additions(&cache.detail, &detail) {
                for row in appended {
                    if let super::task_view::Detail::Addition { source, text, .. } = row {
                        cache.body_lines.extend(render_addition_lines(
                            source,
                            text,
                            width,
                            Style::default().fg(ui.palette.dim),
                            addition_style(&ui.palette),
                        ));
                    }
                }
                cache.detail = detail.clone();
                ui.tasks.detail_cache_incremental_appends =
                    ui.tasks.detail_cache_incremental_appends.saturating_add(1);
                title_lines = cache.title_lines.clone();
                lines = cache.body_lines.clone();
                answer_hits = cache.answer_hits.clone();
                focused_row = cache.focused_row;
                goal_toggle = cache.goal_toggle;
                thinking_toggle = cache.thinking_toggle;
                cache_used = true;
            }
        }
    }
    if !cache_used {
        ui.tasks.detail_cache_full_builds = ui.tasks.detail_cache_full_builds.saturating_add(1);
        let mut all_lines: Vec<Line<'static>> = Vec::new();
        let mut all_answer_hits = Vec::new();
        let mut all_focused_row = None;
        let goal_last = detail
            .iter()
            .rposition(|row| matches!(row, super::task_view::Detail::Goal(_)));
        let mut title_end = 0;
        let mut goal_start = 0;
        let mut goal_end = 0;
        let step_rows: Vec<usize> = detail
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                matches!(line, super::task_view::Detail::Step(..)).then_some(index)
            })
            .collect();
        let step_last: std::collections::HashSet<usize> =
            step_rows.last().copied().into_iter().collect();
        let active_step_row = detail
            .iter()
            .rposition(|row| matches!(row, super::task_view::Detail::Step(StepStatus::Running, _)))
            .map(|running| {
                let mut active = running;
                for (index, row) in detail.iter().enumerate().skip(running + 1) {
                    match row {
                        super::task_view::Detail::Step(..) => break,
                        super::task_view::Detail::Progress(_) => active = index,
                        super::task_view::Detail::Meta(text)
                            if text.starts_with("  ")
                                && crate::ledger::step_summary::is_action(text) =>
                        {
                            active = index;
                        }
                        super::task_view::Detail::Meta(_)
                        | super::task_view::Detail::Body(_)
                        | super::task_view::Detail::AnswerSubmit => {}
                        _ => break,
                    }
                }
                active
            });
        let number_width = detail
            .iter()
            .filter_map(|row| match row {
                super::task_view::Detail::Step(_, text) => text
                    .split_once(". ")
                    .and_then(|(prefix, _)| prefix.split_once(' '))
                    .map(|(_, number)| number.trim().len()),
                _ => None,
            })
            .max()
            .unwrap_or(2)
            .max(2);
        let dot_column = 4 + number_width;
        const THINKING_PREVIEW_ROWS: usize = 2;
        let mut in_steps = false;
        let mut current_step_last = false;
        let mut current_step_running = false;
        let mut current_step_thinking = false;
        let mut thinking_rows_in_step = 0usize;
        for (index, line) in detail.iter().enumerate() {
            use super::task_view::Detail;
            if matches!(line, Detail::Head(_))
                && matches!(detail.get(index + 1), Some(Detail::Title(_)))
            {
                continue;
            }
            if let Detail::Addition { source, text, .. } = line {
                all_lines.extend(render_addition_lines(
                    source,
                    text,
                    width,
                    Style::default().fg(ui.palette.dim),
                    addition_style(&ui.palette),
                ));
                continue;
            }
            if let Detail::AnswerOption {
                index,
                label,
                cost,
                is_default,
            } = line
            {
                let start = all_lines.len();
                let confirmation = task.confirmation.as_ref().filter(|c| c.is_pending());
                let option = confirmation.and_then(|c| c.question.options.get(*index));
                let selected =
                    option.is_some_and(|option| draft.choice.as_deref() == Some(option.id.as_str()));
                let marker = if selected {
                    "● "
                } else if *is_default {
                    "▸ "
                } else {
                    "· "
                };
                let mut spans = Vec::new();
                if in_steps {
                    let lead = if current_step_last { "  " } else { "│ " };
                    spans.push(Span::styled(
                        format!("{lead}{}", " ".repeat(dot_column - 2)),
                        Style::default().fg(ui.palette.dim),
                    ));
                } else {
                    spans.push(Span::raw("  "));
                }
                spans.push(Span::styled(
                    format!("{marker}{label}"),
                    super::term_links::option_style(ui, false, *is_default),
                ));
                if !cost.is_empty() {
                    spans.push(Span::styled(
                        format!("（{cost}）"),
                        Style::default().fg(ui.palette.dim),
                    ));
                }
                all_lines.extend(
                    paint::wrap_spans(spans, width.max(1))
                        .into_iter()
                        .map(Line::from),
                );
                if let (Some(confirmation), Some(option)) = (confirmation, option) {
                    all_answer_hits.push((
                        start,
                        all_lines.len(),
                        Action::NoteAnswer(super::term_links::TermTarget {
                            task_id: task.id.clone(),
                            question_id: confirmation.question.id.clone(),
                            version: confirmation.question.version.clone(),
                            kind: super::term_links::TermKind::Option,
                            option_id: Some(option.id.clone()),
                            explanation_id: None,
                            task_title: task.title.clone(),
                            question_title: confirmation.question.title.clone(),
                        }),
                    ));
                }
                continue;
            }
            if let Detail::Goal(text) | Detail::Markdown(text) | Detail::Result(text) = line {
                for line in super::markdown::paint_markdown(
                    ui,
                    text,
                    Style::default().fg(ui.palette.mist),
                    width.max(1),
                ) {
                    if line.spans.is_empty() {
                        all_lines.push(Line::default());
                        continue;
                    }
                    for row in super::paint::wrap_spans_hanging(line.spans, width.max(1), line.hang)
                    {
                        all_lines.push(Line::from(row));
                    }
                }
                continue;
            }
            // 详情行不再自带动作（Choice/AnswerInput 两行已随未接上的作答入口删除），
            // 显式标注类型：没有赋值点时推断不出第二个分量。
            let action: Option<(Action, usize)> = None;
            let rendered;
            let (text, mut style) = match line {
                Detail::StepsStart => {
                    in_steps = true;
                    continue;
                }
                Detail::Blank => {
                    current_step_thinking = false;
                    thinking_rows_in_step = 0;
                    all_lines.push(Line::default());
                    continue;
                }
                Detail::Step(status, t) => (
                    t,
                    match status {
                        StepStatus::Done | StepStatus::Skipped => {
                            Style::default().fg(ui.palette.dim)
                        }
                        StepStatus::Running => Style::default(),
                        StepStatus::Pending => Style::default().fg(ui.palette.mist),
                        StepStatus::Failed => Style::default().fg(ui.palette.err),
                    },
                ),
                Detail::Head(t) => (
                    t,
                    Style::default()
                        .fg(ui.palette.mist)
                        .add_modifier(Modifier::BOLD),
                ),
                Detail::Body(t) => (t, Style::default()),
                Detail::Title(t) => {
                    rendered = sanitize_detail_title(t, task);
                    (&rendered, Style::default().add_modifier(Modifier::BOLD))
                }
                Detail::Goal(_)
                | Detail::Markdown(_)
                | Detail::Result(_)
                | Detail::Addition { .. }
                | Detail::AnswerOption { .. } => {
                    unreachable!()
                }
                Detail::Progress(t) => (t, Style::default().fg(ui.palette.summary)),
                Detail::Meta(t) => (t, Style::default().fg(ui.palette.dim)),
                Detail::AnswerSubmit => {
                    // 正文只留状态，不留按钮：作答入口统一在底部操作区。
                    let waiting = draft.sent_ms.is_some_and(|sent| {
                        rumi_core::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS
                    });
                    let failed = !draft.error.is_empty();
                    if draft.accepted {
                        rendered = "已提交 · 回答已接收（不代表任务完成）".to_string();
                    } else if waiting {
                        rendered = "提交中 · 等待回执".to_string();
                    } else if draft.submission.is_some() {
                        rendered = if failed {
                            format!("提交失败：{}", draft.error)
                        } else {
                            "未收到回执，回答已保留".to_string()
                        };
                    } else if failed {
                        rendered = format!("提交失败：{}", draft.error);
                    } else {
                        continue;
                    }
                    (
                        &rendered,
                        Style::default().fg(if failed {
                            ui.palette.err
                        } else {
                            ui.palette.dim
                        }),
                    )
                }
            };
            if active_step_row == Some(index) {
                style = style.fg(ui.palette.accent);
            }
            match line {
                Detail::Head(_) => {
                    in_steps = false;
                    current_step_last = false;
                    current_step_running = false;
                    current_step_thinking = false;
                    thinking_rows_in_step = 0;
                }
                Detail::Step(status, step_text) => {
                    in_steps = true;
                    current_step_last = step_last.contains(&index);
                    current_step_running = *status == StepStatus::Running;
                    current_step_thinking = is_thinking_step(step_text);
                    thinking_rows_in_step = 0;
                }
                _ => {}
            }
            let mut text = text.to_string();
            if in_steps {
                match line {
                    Detail::Step(..) => {
                        let lead = if current_step_last { "└ " } else { "├ " };
                        if let Some((prefix, body)) = text.split_once(". ") {
                            if let Some((mark, number)) = prefix.split_once(' ') {
                                text = format!("{mark} {:>number_width$}. {body}", number.trim());
                            }
                        }
                        text = format!("{lead}{text}");
                    }
                    Detail::Meta(_) | Detail::Progress(_) | Detail::Body(_)
                        if text.starts_with("  ") =>
                    {
                        let lead = if current_step_last { "  " } else { "│ " };
                        let body = text.strip_prefix("  ").unwrap();
                        text = format!(
                            "{lead}{}  {}",
                            " ".repeat(dot_column - 2),
                            body.strip_prefix("· ").unwrap_or(body)
                        );
                    }
                    Detail::AnswerSubmit => {
                        let lead = if current_step_last { "  " } else { "│ " };
                        text = format!("{lead}{}  {text}", " ".repeat(dot_column - 2));
                    }
                    _ => {}
                }
            }
            let step_content = in_steps
                && matches!(
                    line,
                    Detail::Step(..) | Detail::Meta(_) | Detail::Progress(_) | Detail::Body(_)
                );
            if matches!(line, Detail::Step(..))
                || (in_steps
                    && matches!(line, Detail::Meta(t) if crate::ledger::step_summary::is_action(t)))
            {
                text = crate::ledger::step_summary::elide(&text, width);
            }
            let start = all_lines.len();
            let indent = match line {
                Detail::Step(..) => text.split_once(". ").map_or(0, |(prefix, _)| {
                    unicode_width::UnicodeWidthStr::width(prefix) + 2
                }),
                Detail::Body(t)
                    if !in_steps && (t.starts_with("[ ]: ") || t.starts_with("[x]: ")) =>
                {
                    5
                }
                Detail::Meta(t) | Detail::Progress(t) | Detail::Body(t)
                    if in_steps && t.starts_with("  ") =>
                {
                    dot_column + 2
                }
                Detail::AnswerSubmit if in_steps => dot_column + 2,
                _ => 0,
            };
            let indent = indent.min(width.saturating_sub(1));
            if let Some((_, index)) = &action {
                if focus.is_some_and(|focused| *index == focused) {
                    style = style.add_modifier(Modifier::REVERSED);
                    all_focused_row = Some(all_lines.len());
                }
            }
            let rendered_lines =
                text.lines()
                    .chain((text.is_empty() && matches!(line, Detail::Title(_))).then_some(""))
                    .enumerate()
                    .flat_map(|(row, t)| {
                        let styled = |text: &str| vec![Span::styled(text.to_string(), style)];
                        let mut spans = Vec::new();
                        if row == 0 && matches!(line, Detail::Title(_)) {
                            if let Some(Detail::Head(header)) =
                                index.checked_sub(1).and_then(|i| detail.get(i))
                            {
                                spans.push(Span::styled(
                                    format!("{header} "),
                                    Style::default()
                                        .fg(ui.palette.mist)
                                        .add_modifier(Modifier::BOLD),
                                ));
                            }
                        }
                        if indent == 0 {
                            spans.extend(styled(t));
                            return paint::wrap_spans(spans, width);
                        }
                        let (prefix, body) = if row == 0 {
                            let byte = t
                                .char_indices()
                                .find(|(byte, _)| {
                                    unicode_width::UnicodeWidthStr::width(&t[..*byte]) >= indent
                                })
                                .map_or(t.len(), |(byte, _)| byte);
                            (&t[..byte], &t[byte..])
                        } else {
                            ("", t)
                        };
                        let mut continuation =
                            format!(
                                "{}{}",
                                if in_steps && !current_step_last {
                                    "│ "
                                } else {
                                    ""
                                },
                                " ".repeat(indent.saturating_sub(
                                    if in_steps && !current_step_last { 2 } else { 0 }
                                ))
                            );
                        if (step_content || (in_steps && action.is_some())) && indent >= 2 {
                            continuation.truncate(continuation.len() - 2);
                            continuation.push_str("  ");
                        }
                        let connector_style = if current_step_running {
                            Style::default().fg(ui.palette.accent)
                        } else {
                            Style::default().fg(ui.palette.dim)
                        };
                        paint::wrap_spans(styled(body), width.saturating_sub(indent).max(1))
                            .into_iter()
                            .enumerate()
                            .map(|(wrapped_row, content)| {
                                let head = if row == 0 && wrapped_row == 0 {
                                    prefix
                                } else {
                                    continuation.as_str()
                                };
                                let mut spans = if in_steps {
                                    styled_step_prefix(head, style, connector_style)
                                } else {
                                    vec![Span::styled(head.to_string(), style)]
                                };
                                spans.extend(content);
                                spans
                            })
                            .collect()
                    })
                    .map(Line::from)
                    .collect::<Vec<_>>();
            let is_thinking_body = in_steps
                && current_step_thinking
                && matches!(line, Detail::Meta(_) | Detail::Progress(_));
            if is_thinking_body {
                let total = thinking_rows_in_step + rendered_lines.len();
                // 运行中的推理全文展开：task 里要能看完整的推断过程。
                // 折行提示只属于已结束的推理步，运行中不给折叠入口。
                if total > THINKING_PREVIEW_ROWS && !current_step_running {
                    thinking_toggle = true;
                }
                if expanded_thinking || current_step_running {
                    thinking_rows_in_step = total;
                    all_lines.extend(rendered_lines);
                } else {
                    let keep = THINKING_PREVIEW_ROWS.saturating_sub(thinking_rows_in_step);
                    thinking_rows_in_step += rendered_lines.len().min(keep);
                    all_lines.extend(rendered_lines.into_iter().take(keep));
                }
            } else {
                all_lines.extend(rendered_lines);
            }
            if matches!(line, Detail::Title(_)) {
                title_end = all_lines.len();
                goal_start = title_end;
            }
            if Some(index) == goal_last {
                goal_end = all_lines.len();
            }
            if let Some((action, _)) = action {
                all_answer_hits.push((start, all_lines.len(), action));
            }
        }
        let _goal_rows = goal_end.saturating_sub(goal_start);
        let title_height = title_end.min(detail_area.height as usize);
        let body_area = Rect {
            y: detail_area.y + title_height as u16,
            height: detail_area.height.saturating_sub(title_height as u16),
            ..detail_area
        };
        let _ = expanded;
        let _ = body_area;
        let _ = goal_start;
        let _ = goal_end;
        goal_toggle = false;
        let mut built_title = all_lines;
        let built_body = built_title.split_off(title_end);
        let built_hits = all_answer_hits
            .into_iter()
            .filter_map(|(start, end, action)| {
                let start = start.saturating_sub(title_end);
                let end = end.saturating_sub(title_end);
                (start < end).then_some((start, end, action))
            })
            .collect::<Vec<_>>();
        let built_focus = all_focused_row.map(|row| row.saturating_sub(title_end));
        let cache = DetailLayoutCache {
            key: key.clone(),
            detail: detail.clone(),
            title_lines: built_title,
            body_lines: built_body,
            answer_hits: built_hits,
            focused_row: built_focus,
            goal_toggle,
            thinking_toggle,
        };
        title_lines = cache.title_lines.clone();
        lines = cache.body_lines.clone();
        answer_hits = cache.answer_hits.clone();
        focused_row = cache.focused_row;
        ui.tasks.detail_cache = Some(cache);
    }
    ui.tasks.goal_toggle = goal_toggle;
    ui.tasks.thinking_toggle = thinking_toggle;
    let mut meta = if events_open {
        format!("{} · 更新 {updated} · {}", task.from, task.id)
    } else {
        let priority = super::task_view::priority_meta(task.priority);
        format!("{priority}· {} 更新 {updated} · {}", task.from, task.id)
    };
    let context = crate::ledger::context::label(task.context_bytes);
    if !context.is_empty() {
        meta.push(' ');
        meta.push_str(&context);
    }
    let dim = Style::default().fg(ui.palette.dim);
    title_lines.extend(
        paint::wrap_spans(vec![Span::styled(meta, dim)], width)
            .into_iter()
            .map(Line::from),
    );
    ui.tasks.detail = detail_column;
    let note_line_start = lines.len();
    let linked = super::notes::linked_notes(task);
    if !linked.is_empty() {
        lines.push(Line::default());
        lines.push(super::detail::section_header("相关笔记", &ui.palette));
        for link in &linked {
            lines.push(Line::from(Span::styled(
                format!("› {}", super::notes::note_label(link)),
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::UNDERLINED),
            )));
        }
    }
    let inline_hits = inline_link_hits(ui, &lines, note_line_start, shell.body.width as usize);
    let mut scroll = ui.tasks.detail_scroll;
    let painted = shell.paint(frame, ui, &mut scroll, title_lines, lines, focused_row);
    ui.tasks.detail_scroll = scroll;
    if let Some(footer) = footer {
        super::detail::footer_controls(frame, ui, footer, &controls);
    }
    if let Some(strip) = followup_strip {
        // 详情列底栏：空一行 → 上线 → 追问输入 → 下线 → 可点控件。
        // 两条线与输入行都套 `detail_inner`，跟正文左右同宽（线不再顶到列两头）；
        // 整条带先 Clear 一遍，留白那几列才不会留着上一帧的线。
        frame.render_widget(Clear, strip);
        let rows = super::task_followup::rows(
            strip,
            super::task_followup::input_rows(ui, followup_cols),
            !controls.is_empty(),
        );
        super::detail::rule(frame, ui, paint::detail_inner(rows.rule_top));
        super::task_followup::draw(frame, ui, rows.input, followup_cols);
        super::detail::rule(frame, ui, paint::detail_inner(rows.rule_bottom));
        if !controls.is_empty() {
            super::detail::footer_controls(
                frame,
                ui,
                paint::detail_inner(rows.controls),
                &controls,
            );
        }
        ui.tasks.hits.push((rows.input, Action::FollowupInput));
    }
    let height = painted.body.height as usize;
    for (start, end, action) in answer_hits {
        let start = start.max(painted.start);
        let end = end.min(painted.start.saturating_add(height));
        if start < end {
            let y = start - painted.start;
            ui.tasks.hits.push((
                Rect {
                    x: painted.body.x,
                    y: painted.body.y + y as u16,
                    width: painted.body.width,
                    height: (end - start) as u16,
                },
                action,
            ));
        }
    }
    for (line, sub, col, cells, link) in inline_hits {
        let Some(&first) = painted.row_of.get(line) else {
            continue;
        };
        let row = first.saturating_add(sub);
        if row < painted.start || row >= painted.start.saturating_add(height) {
            continue;
        }
        let y = (row - painted.start) as u16;
        ui.tasks.hits.push((
            Rect {
                x: painted.body.x.saturating_add(col),
                y: painted.body.y.saturating_add(y),
                width: cells,
                height: 1,
            },
            Action::DictLink(link),
        ));
    }
    if !linked.is_empty() {
        let mut row = note_line_start + 2; // skip blank + header
        for link in &linked {
            if let Some(&first) = painted.row_of.get(row) {
                if first >= painted.start && first < painted.start.saturating_add(height) {
                    let y = first - painted.start;
                    ui.tasks.hits.push((
                        Rect {
                            x: painted.body.x,
                            y: painted.body.y + y as u16,
                            width: painted.body.width,
                            height: 1,
                        },
                        Action::JumpNote(link.r#ref.clone()),
                    ));
                }
            }
            row += 1;
        }
    }
    if !chat_column.is_empty() {
        super::frame::draw_detail_chat(frame, ui, chat_column);
    }
}

/// 详情正文的行内可点链接：只扫 `limit` 之前的正文行（底部「相关笔记」整行另有命中），
/// 按与 `Shell::paint` 相同的折行口径预先算出每一行的折行序号与列区间，
/// 回传 (正文行号, 折行序号, 列, 宽, 链接) 供点击命中换算。
fn inline_link_hits(
    ui: &UiState,
    lines: &[Line<'static>],
    limit: usize,
    width: usize,
) -> Vec<(usize, usize, u16, u16, DictLink)> {
    let mut hits = Vec::new();
    if !ui.note_links || width == 0 {
        return hits;
    }
    for (index, line) in lines.iter().take(limit).enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut links: Vec<Option<DictLink>> = Vec::new();
        for span in &line.spans {
            let (parts, part_links) =
                super::markdown::linked_plain_spans(ui, span.content.as_ref(), span.style);
            spans.extend(parts);
            links.extend(part_links);
        }
        if links.iter().all(Option::is_none) {
            continue;
        }
        for (sub, row) in paint::wrap_spans_links_hanging(spans, links, width, 0)
            .iter()
            .enumerate()
        {
            for (col, cells, link) in super::notes::link_cells(row) {
                hits.push((index, sub, col, cells, link));
            }
        }
    }
    hits
}

fn is_thinking_step(step_text: &str) -> bool {
    step_text.contains("轮推理") || step_text.contains("轮思路")
}

fn styled_step_prefix(prefix: &str, style: Style, connector_style: Style) -> Vec<Span<'static>> {
    for connector in ["├ ", "└ ", "│ "] {
        if let Some(rest) = prefix.strip_prefix(connector) {
            let mut spans = vec![Span::styled(connector.to_string(), connector_style)];
            if !rest.is_empty() {
                spans.push(Span::styled(rest.to_string(), style));
            }
            return spans;
        }
    }
    vec![Span::styled(prefix.to_string(), style)]
}

fn fullscreen_detail_column(content: Rect) -> Rect {
    if content.width < 48 {
        return content;
    }
    let gutter = (content.width / 24).clamp(2, 8);
    let usable = content.width.saturating_sub(gutter.saturating_mul(2));
    let width = usable.min(132).max(24);
    let x = content.x + (content.width.saturating_sub(width)) / 2;
    Rect {
        x,
        width,
        ..content
    }
}

fn answer_key(ui: &UiState) -> Option<(String, String)> {
    let task = ui.tasks.selected_task()?;
    let confirmation = task.confirmation.as_ref()?;
    let key = (task.id.clone(), confirmation.question.id.clone());
    if confirmation.answer.is_some()
        || ui
            .tasks
            .answers
            .get(&key)
            .is_some_and(|draft| draft.accepted)
    {
        return None;
    }
    Some(key)
}

fn focus_answer(ui: &mut UiState, index: usize) {
    let Some(key) = answer_key(ui) else { return };
    if ui
        .tasks
        .selected_task()
        .is_some_and(|task| !crate::ledger::control::same_requester_identity(&task.from, &ui.name))
    {
        ui.toast = "只能由原任务提出人回答".into();
        return;
    }
    ui.tasks.answers.entry(key.clone()).or_default();
    ui.tasks.answer_focus = Some((key.0, key.1, index));
}

fn choose_answer(ui: &mut UiState, index: usize) {
    let Some(key) = answer_key(ui) else { return };
    if ui
        .tasks
        .selected_task()
        .is_some_and(|task| !crate::ledger::control::same_requester_identity(&task.from, &ui.name))
    {
        return;
    }
    let choice = ui
        .tasks
        .selected_task()
        .and_then(|task| task.confirmation.as_ref())
        .and_then(|confirmation| confirmation.question.options.get(index))
        .map(|option| option.id.clone());
    let draft = ui.tasks.answers.entry(key).or_default();
    if draft.submission.is_none() && !draft.accepted {
        draft.choice = choice;
        draft.error.clear();
    }
}

fn submit_answer(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    submit_answer_inner(ui, net, false);
}

pub(super) fn submit_confirmed_answer(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    target: &super::term_links::TermTarget,
    text: &str,
) -> Result<(), String> {
    let key = (target.task_id.clone(), target.question_id.clone());
    if answer_key(ui).as_ref() != Some(&key)
        || !ui
            .tasks
            .answers
            .get(&key)
            .is_some_and(|draft| draft.choice == target.option_id && draft.text == text)
    {
        return Err("回答已变更，请重新确认".into());
    }
    submit_answer_inner(ui, net, true);
    let draft = &ui.tasks.answers[&key];
    if draft.sent_ms.is_some() {
        Ok(())
    } else {
        Err(if draft.error.is_empty() {
            "回答未提交，请重新确认".into()
        } else {
            draft.error.clone()
        })
    }
}

fn submit_answer_inner(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, confirmed: bool) {
    super::term_links::sync(ui);
    let Some(key) = answer_key(ui) else { return };
    let Some(task) = ui.tasks.selected_task() else {
        return;
    };
    if !crate::ledger::control::same_requester_identity(&task.from, &ui.name) {
        ui.toast = "只能由原任务提出人回答".into();
        return;
    }
    let confirmation = task.confirmation.as_ref().unwrap();
    let question = confirmation.question.clone();
    if confirmation.answer.is_some() {
        ui.toast = "本次问题已经提交".into();
        return;
    }
    if task.status != "blocked" {
        ui.toast = "任务不处于待决状态".into();
        return;
    }
    if let Err(message) = super::term_links::check_queue(ui, &key.0, &key.1, &question.version) {
        ui.toast = message;
        return;
    }
    let draft = ui.tasks.answers.entry(key.clone()).or_default();
    if draft.accepted
        || draft
            .sent_ms
            .is_some_and(|sent| rumi_core::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
    {
        return;
    }
    if draft.submission.is_none() {
        if draft.choice.is_none() && draft.text.trim().is_empty() {
            draft.error = "请选择选项或输入回答".into();
            return;
        }
        if draft.text.len() > 16_000 || (!question.allow_input && !draft.text.is_empty()) {
            draft.error = "回答不允许文本或超过16000字节".into();
            return;
        }
    }
    let choice = draft.choice.clone();
    let text = draft.text.clone();
    if !confirmed
        && choice.as_ref().is_some_and(|option_id| {
            super::term_links::confirm_option(ui, &key.0, option_id, Some(text.clone()))
        })
    {
        return;
    }
    let draft = ui.tasks.answers.entry(key.clone()).or_default();
    if draft.submission.is_none() {
        draft.submission = Some(rumi_core::protocol::TaskAnswer {
            task_id: key.0,
            question_id: key.1,
            version: question.version,
            submission_id: rumi_core::protocol::nid(),
            choice: draft.choice.clone(),
            text: draft.text.clone(),
        });
    }
    let answer = draft.submission.as_ref().unwrap().clone();
    match net {
        Some(net)
            if net
                .try_send(ClientMsg::TaskAnswer {
                    answer: answer.clone(),
                    from: None,
                })
                .is_ok() =>
        {
            draft.sent_ms = Some(rumi_core::protocol::now_ms());
            draft.error.clear();
            ui.tasks.last_answer = Some(answer);
            ui.tasks.withdrawing = false;
            ui.tasks.answer_focus = None;
        }
        _ => {
            draft.sent_ms = None;
            draft.error = "回答没发出去，输入已保留，请重试".into();
        }
    }
}

pub(super) fn withdraw_key(
    ui: &mut UiState,
    key: KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    if key.code != KeyCode::Char('u')
        || !key.modifiers.is_empty()
        || !ui.input.is_empty()
        || !ui.images.is_empty()
        || (ui.tasks.page == Page::Tasks && ui.tasks.focus != ListFocus::Tasks)
        || ui.tasks.answer_focus.is_some()
    {
        return false;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    let Some(answer) = ui.tasks.last_answer.clone() else {
        ui.toast = "没有可撤回的上一次回复".into();
        return true;
    };
    let target = ui
        .tasks
        .records
        .iter()
        .find(|task| task.id == answer.task_id)
        .map(|task| {
            format!(
                "{}·{}",
                task.title,
                task.confirmation
                    .as_ref()
                    .map_or(answer.question_id.as_str(), |c| c.question.title.as_str())
            )
        })
        .unwrap_or_else(|| format!("{}·{}", answer.task_id, answer.question_id));
    match net {
        Some(net)
            if net
                .try_send(ClientMsg::TaskAnswerWithdraw { answer })
                .is_ok() =>
        {
            ui.tasks.withdrawing = true;
            ui.toast = format!("回复对象：{target} · 正在撤回；已执行时将拒绝");
        }
        _ => ui.toast = "撤回未送达，上一次回复已保留，请重试".into(),
    }
    true
}

pub(super) fn answer_paste(ui: &mut UiState, text: &str) {
    let Some((id, question_id, index)) = ui.tasks.answer_focus.clone() else {
        return;
    };
    let allow_input = ui
        .tasks
        .selected_task()
        .and_then(|task| task.confirmation.as_ref())
        .is_some_and(|confirmation| {
            confirmation.question.id == question_id
                && confirmation.answer.is_none()
                && confirmation.question.allow_input
                && index == confirmation.question.options.len()
        });
    if !allow_input {
        return;
    }
    let draft = ui.tasks.answers.entry((id, question_id)).or_default();
    if draft.submission.is_some() || draft.accepted {
        return;
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if draft.text.len() + text.len() > 16_000 {
        draft.error = "回答最多16000字节，粘贴未写入".into();
        return;
    }
    let byte = draft
        .text
        .char_indices()
        .nth(draft.cursor)
        .map_or(draft.text.len(), |(i, _)| i);
    draft.text.insert_str(byte, &text);
    draft.cursor += text.chars().count();
    draft.error.clear();
}

/// 确认回答的自由输入行聚焦时，给出草稿文本供复制；焦点在选项行则没有可复制的输入。
pub(super) fn answer_copy_text(ui: &UiState) -> Option<String> {
    let (id, question_id, index) = ui.tasks.answer_focus.clone()?;
    let confirmation = ui
        .tasks
        .selected_task()
        .and_then(|task| task.confirmation.as_ref())
        .filter(|confirmation| confirmation.question.id == question_id)?;
    if !confirmation.question.allow_input || index != confirmation.question.options.len() {
        return None;
    }
    Some(
        ui.tasks
            .answers
            .get(&(id, question_id))
            .map(|draft| draft.text.clone())
            .unwrap_or_default(),
    )
}

/// 确认区有独立键盘焦点和草稿，不复用聊天输入。
pub(super) fn answer_key_event(
    ui: &mut UiState,
    key: KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    if ui.tasks.answer_focus.is_none() {
        if !notes_chat_mode(ui)
            && key.code == KeyCode::Char('i')
            && key.modifiers.is_empty()
            && ui
                .tasks
                .selected_task()
                .is_some_and(|task| task.confirmation.is_some())
        {
            focus_answer(ui, 0);
            return true;
        }
        return false;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    if key.code == KeyCode::Esc {
        ui.tasks.answer_focus = None;
        return true;
    }
    let Some((id, question_id, index)) = ui.tasks.answer_focus.clone() else {
        return true;
    };
    let Some(question) = ui
        .tasks
        .selected_task()
        .and_then(|task| task.confirmation.as_ref())
        .map(|confirmation| confirmation.question.clone())
        .filter(|question| question.id == question_id)
    else {
        ui.tasks.answer_focus = None;
        return true;
    };
    let submit = question.options.len() + usize::from(question.allow_input);
    match key.code {
        KeyCode::Up | KeyCode::BackTab => {
            let next = if index == 0 { submit } else { index - 1 };
            ui.tasks.answer_focus = Some((id, question_id, next));
        }
        KeyCode::Down | KeyCode::Tab => {
            ui.tasks.answer_focus = Some((id, question_id, (index + 1) % (submit + 1)));
        }
        KeyCode::Enter => {
            if index < question.options.len() {
                choose_answer(ui, index);
                ui.tasks.answer_focus = Some((id, question_id, submit));
            } else {
                submit_answer(ui, net);
            }
        }
        KeyCode::Char(' ') if index < question.options.len() => choose_answer(ui, index),
        KeyCode::Char(c)
            if question.allow_input
                && index == question.options.len()
                && !key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            answer_paste(ui, &c.to_string());
        }
        KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
            if question.allow_input && index == question.options.len() =>
        {
            let draft = ui.tasks.answers.entry((id, question_id)).or_default();
            if draft.submission.is_some() || draft.accepted {
                return true;
            }
            let mut chars: Vec<char> = draft.text.chars().collect();
            match key.code {
                KeyCode::Backspace if draft.cursor > 0 => {
                    draft.cursor -= 1;
                    chars.remove(draft.cursor);
                }
                KeyCode::Delete if draft.cursor < chars.len() => {
                    chars.remove(draft.cursor);
                }
                KeyCode::Left => draft.cursor = draft.cursor.saturating_sub(1),
                KeyCode::Right => draft.cursor = (draft.cursor + 1).min(chars.len()),
                KeyCode::Home => draft.cursor = 0,
                KeyCode::End => draft.cursor = chars.len(),
                _ => {}
            }
            draft.text = chars.into_iter().collect();
            draft.error.clear();
        }
        _ => {}
    }
    true
}

fn send_control(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    id: String,
    action: TaskAction,
) {
    ui.toast = match net {
        Some(net)
            if net
                .try_send(ClientMsg::TaskControl {
                    id,
                    action,
                    text: None,
                    from: None,
                })
                .is_ok() =>
        {
            format!("已发送{}请求", crate::ledger::control::verb(action))
        }
        _ => "任务操作没发出去，请检查连接".into(),
    };
}

/// 空格：暂停/继续切换。
pub(super) fn toggle_key(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(task) = ui.tasks.selected_task() else {
        ui.toast = "先选中任务".into();
        return;
    };
    match super::task_view::toggle_action(task) {
        Ok(action) => send_control(ui, net, task.id.clone(), action),
        Err((_, reason)) => ui.toast = reason.into(),
    }
}
/// d：确认后向 Hub 请求删除；列表以 Hub 回推为准。
pub(super) fn delete_key(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(task) = ui.tasks.selected_task() else {
        ui.tasks.delete_confirm = None;
        ui.toast = "先选中任务再删除".into();
        return;
    };
    let (id, status) = (task.id.clone(), task.status.clone());
    if super::cron::is_booking(&id) {
        ui.tasks.delete_confirm = None;
        ui.toast = "预约行只读，到定时页删除".into();
        return;
    }
    if !ui.tasks.delete_confirm_for(&id) {
        ui.tasks.delete_confirm = Some(id);
        ui.toast = "再按一次 d 删除当前任务".into();
        return;
    }
    ui.tasks.delete_confirm = None;
    if let Err(reason) = crate::ledger::control::check(TaskAction::Delete, &status, false) {
        ui.toast = reason.into();
        return;
    }
    send_control(ui, net, id, TaskAction::Delete);
}

/// Mulling 中任务段 Enter：预约行或定时来源的任务 → 跳到定时段。返回 true = 已处理。
pub(super) fn enter_key(ui: &mut UiState) -> bool {
    if let Some(link) = selected_task_link(ui) {
        open_task_link(ui, &link);
        return true;
    }
    let Some(cron) = ui
        .tasks
        .selected_task()
        .map(|task| task.cron.clone())
        .filter(|c| !c.is_empty())
    else {
        return false;
    };
    super::cron::open(ui, Some(&cron));
    true
}

pub(super) fn open_external_in_terminal_key(ui: &mut UiState) {
    let Some(link) = selected_task_link(ui) else {
        ui.toast = "任务没有外部链接".into();
        return;
    };
    open_task_link(ui, &link);
}

fn selected_task_link(ui: &UiState) -> Option<rumi_core::protocol::TaskExternalLink> {
    ui.tasks
        .selected_task()
        .and_then(|task| task.external_links.first())
        .cloned()
}

fn open_task_link(ui: &mut UiState, link: &rumi_core::protocol::TaskExternalLink) {
    open_external_reference(ui, &link.open);
}

fn open_external_reference(ui: &mut UiState, value: &str) {
    let value = value.trim();
    let known_command = ["llm --resume ", "rumi task show "].iter().any(|prefix| {
        value.strip_prefix(prefix).is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    });
    if !(super::term_links::is_external_url(value) || known_command) {
        ui.toast = "外链没有可打开的网址或本地任务引用".into();
    } else if let Err(error) = super::term_links::open_task_external(ui, value) {
        ui.toast = error;
    }
}

/// 跳到 Mulling 的任务段并选中任务（定时详情 Enter）。
pub(super) fn open_task(ui: &mut UiState, id: &str) {
    set_page(ui, Page::Tasks);
    let task = ui.tasks.records.iter().find(|task| task.id == id);
    ui.tasks.pending_filter = if task.is_some_and(|task| super::task_view::ended(&task.status)) {
        super::task_view::Filter::Ended
    } else {
        super::task_view::Filter::Active
    };
    ui.tasks.focus = ListFocus::Tasks;
    ui.tasks.selected = Some(id.to_string());
    if task.is_none() {
        ui.toast = "任务记录已清理".into();
    }
}

pub(super) fn toggle_goal(ui: &mut UiState) {
    if !ui.tasks.goal_toggle {
        return;
    }
    ui.tasks.expanded_goal = if ui.tasks.expanded_goal == ui.tasks.selected {
        None
    } else {
        ui.tasks.selected.clone()
    };
    ui.tasks.detail_scroll = 0;
}

/// 事件只读面板开关：事件只在本机日志里读，只给 TUI 看。
pub(super) fn toggle_events(ui: &mut UiState) {
    let Some(id) = ui.tasks.selected.clone() else {
        return;
    };
    toggle_events_at(ui, &crate::data_dir_or_default(), &id);
}

fn toggle_events_at(ui: &mut UiState, data: &std::path::Path, id: &str) {
    if ui
        .tasks
        .events
        .as_ref()
        .is_some_and(|pane| pane.task_id == id)
    {
        ui.tasks.events = None;
        ui.tasks.detail_scroll = 0;
        ui.tasks.hits.clear();
        return;
    }
    let events = task_events(data, id);
    if events.is_empty() {
        ui.tasks.events = None;
        ui.toast = "本机没有这条任务的事件记录".into();
        return;
    }
    ui.tasks.events = Some(EventsPane {
        task_id: id.to_string(),
        events,
    });
    ui.tasks.detail_scroll = 0;
    ui.tasks.hits.clear();
}

/// 本机任务日志里的 events；进程外不暴露，所以不经过协议。
///
/// 卡片只留最近一段窗口，更早的整条事件在侧车文件里，读的时候拼回去——
/// 看到的事件流和压缩前完全一致。
fn task_events(data: &std::path::Path, id: &str) -> Vec<TaskStep> {
    let Some(record) = crate::ledger::task::projected(data, id) else {
        return Vec::new();
    };
    if record.events_archived == 0 {
        return record.events;
    }
    let mut all = crate::ledger::task::archived_events(data, id);
    all.extend(record.events);
    all
}

pub(super) fn events_open(ui: &UiState) -> bool {
    ui.tasks
        .events
        .as_ref()
        .is_some_and(|pane| Some(&pane.task_id) == ui.tasks.selected.as_ref())
}

pub(super) fn toggle_thinking(ui: &mut UiState) {
    if !ui.tasks.thinking_toggle {
        return;
    }
    ui.tasks.expanded_thinking = if ui.tasks.expanded_thinking == ui.tasks.selected {
        None
    } else {
        ui.tasks.selected.clone()
    };
    ui.tasks.hits.clear();
}

/// 详情页底栏「更多操作」：终端上报单独 Alt 时按住展开、松开收起；
/// 上报不了单独 Alt 的终端（CSI-u 未生效）用 `alt+h` 按一次切换、再按一次收起。
pub(super) fn alt_hints_key(ui: &mut UiState, key: KeyEvent) -> bool {
    let Some(id) = ui.tasks.selected.clone() else {
        return false;
    };
    match key.code {
        KeyCode::Modifier(ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt) => {
            match key.kind {
                KeyEventKind::Press => ui.tasks.detail_alt_hold = Some(id),
                KeyEventKind::Release => ui.tasks.detail_alt_hold = None,
                KeyEventKind::Repeat => {}
            }
            true
        }
        KeyCode::Char('h' | 'H') if key.modifiers.contains(KeyModifiers::ALT) => {
            // 单独 Alt 已经能上报时按按住语义走：不再让 alt+h 把展开态钉住。
            if key.kind == KeyEventKind::Press && ui.tasks.detail_alt_hold.is_none() {
                let pinned = ui.tasks.detail_alt_pin.as_ref() == Some(&id);
                ui.tasks.detail_alt_pin = (!pinned).then_some(id);
                ui.toast = if pinned {
                    "底栏操作已收起（alt+h 再展开）".into()
                } else {
                    "底栏操作已展开（alt+h 再收起）".into()
                };
            }
            true
        }
        _ => false,
    }
}

/// 底栏「更多操作」是否展开：按住单独 Alt，或 alt+h 钉住（终端上报不了单独 Alt 时用）。
pub(super) fn detail_alt_full(ui: &UiState) -> bool {
    let Some(id) = ui.tasks.selected.as_deref() else {
        return false;
    };
    ui.tasks.detail_alt_hold.as_deref() == Some(id)
        || ui.tasks.detail_alt_pin.as_deref() == Some(id)
}

fn set_note_filter(ui: &mut UiState, filter: super::notes::Filter) {
    if ui.tasks.notes.filter == filter {
        return;
    }
    ui.tasks.notes.set_filter(filter);
    ui.tasks.detail_scroll = 0;
    ui.tasks.hits.clear();
    ui.toast = format!(
        "笔记 · {}（f/F 切分类 · g/G 切分组 · / 搜索）",
        filter.label()
    );
}

/// 笔记二级筛选：在当前分类里按域词（文件名第二个词）再收一层。
fn set_note_group(ui: &mut UiState, group: Option<String>) {
    ui.tasks.notes.set_group(group);
    ui.tasks.detail_scroll = 0;
    ui.tasks.hits.clear();
    ui.toast = format!(
        "笔记 · 分组 {}（g/G 切分组）",
        ui.tasks.notes.group.as_deref().unwrap_or("全部")
    );
}

/// g/G 在分组标签之间前后循环；可选分组不足两种时原地不动。
pub(super) fn notes_group_key(ui: &mut UiState, back: bool) {
    let groups = ui.tasks.notes.groups();
    if groups.is_empty() {
        ui.toast = "当前分类没有可切的分组".into();
        return;
    }
    let current = groups
        .iter()
        .position(
            |candidate| match (candidate.as_deref(), ui.tasks.notes.group.as_deref()) {
                (None, None) => true,
                (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
                _ => false,
            },
        )
        .unwrap_or(0) as isize;
    let len = groups.len() as isize;
    let step = if back { -1 } else { 1 };
    let next = ((current + step + len) % len) as usize;
    set_note_group(ui, groups[next].clone());
}

/// f/F 在分类标签之间前后循环。
pub(super) fn notes_filter_key(ui: &mut UiState, back: bool) {
    let tabs = ui.tasks.notes.tabs();
    if tabs.is_empty() {
        return;
    }
    let current = tabs
        .iter()
        .position(|filter| *filter == ui.tasks.notes.filter)
        .unwrap_or(0) as isize;
    let len = tabs.len() as isize;
    let step = if back { -1 } else { 1 };
    let next = ((current + step + len) % len) as usize;
    set_note_filter(ui, tabs[next]);
}

/// 笔记标题即时搜索：`/` 进入搜索态，输入即过滤，`↑/↓` 边搜边选，`Enter` 确认，`Esc` 清除。
pub(super) fn notes_search_key(ui: &mut UiState, key: KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return ui.tasks.notes.searching;
    }
    if ui.tasks.notes.searching {
        match key.code {
            KeyCode::Esc => {
                ui.tasks.notes.clear_search();
                ui.tasks.detail_scroll = 0;
                ui.tasks.hits.clear();
                true
            }
            KeyCode::Enter => {
                ui.tasks.notes.searching = false;
                true
            }
            KeyCode::Backspace => {
                let mut query = ui.tasks.notes.query.clone();
                query.pop();
                ui.tasks.notes.set_query(query);
                ui.tasks.detail_scroll = 0;
                ui.tasks.hits.clear();
                true
            }
            KeyCode::Up => {
                move_selection(ui, -1);
                true
            }
            KeyCode::Down => {
                move_selection(ui, 1);
                true
            }
            KeyCode::Tab | KeyCode::BackTab => {
                ui.tasks.notes.searching = false;
                false
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT,
                ) =>
            {
                let mut query = ui.tasks.notes.query.clone();
                query.push(ch);
                ui.tasks.notes.set_query(query);
                ui.tasks.detail_scroll = 0;
                ui.tasks.hits.clear();
                true
            }
            _ => true,
        }
    } else {
        match key.code {
            KeyCode::Char('/')
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT,
                ) =>
            {
                ui.tasks.notes.searching = true;
                ui.tasks.detail_scroll = 0;
                true
            }
            KeyCode::Esc if !ui.tasks.notes.query.is_empty() => {
                ui.tasks.notes.clear_search();
                ui.tasks.detail_scroll = 0;
                ui.tasks.hits.clear();
                true
            }
            _ => false,
        }
    }
}

fn set_pending_filter(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    filter: super::task_view::Filter,
) {
    if ui.tasks.pending_filter == filter {
        return;
    }
    ui.tasks.pending_filter = filter;
    // 最近删除不随常规快照推送：翻到这一档才向 hub 要，平时不占带宽。
    if filter == super::task_view::Filter::Deleted {
        if let Some(net) = net {
            if net.try_send(ClientMsg::DeletedTasks).is_err() {
                ui.toast = "最近删除请求没发出去".into();
            }
        }
    }
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| task.scope == Scope::Room)
        .collect();
    if !records
        .iter()
        .any(|task| Some(&task.id) == ui.tasks.selected.as_ref() && ui.tasks.matches_pending(task))
    {
        ui.tasks.selected = records
            .iter()
            .filter(|task| ui.tasks.matches_pending(task))
            .find(|task| {
                super::task_view::group(super::task_view::list_status(task))
                    == super::task_view::group("queued")
            })
            .or_else(|| records.iter().find(|task| ui.tasks.matches_pending(task)))
            .map(|task| task.id.clone());
    }
    ui.tasks.delete_confirm = None;
    ui.tasks.detail_scroll = 0;
    ui.tasks.expanded_goal = None;
    ui.tasks.goal_toggle = false;
    ui.tasks.expanded_thinking = None;
    ui.tasks.thinking_toggle = false;
    ui.tasks.answer_focus = None;
    ui.tasks.hits.clear();
    ui.toast = format!(
        "分类 · {}（点击 Tab 切换）",
        ui.tasks.pending_filter.label()
    );
}

pub(super) fn click(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
) -> bool {
    if ui.tasks.reassign.is_some() {
        let action = ui
            .tasks
            .hits
            .iter()
            .find(|(rect, _)| rect.contains((x, y).into()))
            .map(|(_, action)| action.clone());
        match action {
            Some(Action::ReassignPick(index)) => {
                if let Some(form) = &mut ui.tasks.reassign {
                    form.choice = index;
                }
            }
            Some(Action::ReassignSubmit) => submit_reassign(ui, net),
            Some(Action::ReassignCancel) => ui.tasks.reassign = None,
            _ => {}
        }
        return true;
    }
    if ui.tasks.answer_focus.is_some() {
        let action = ui
            .tasks
            .hits
            .iter()
            .find(|(rect, _)| rect.contains((x, y).into()))
            .map(|(_, action)| action.clone());
        match action {
            Some(Action::AnswerChoice(index)) => {
                focus_answer(ui, index);
                choose_answer(ui, index);
            }
            Some(Action::AnswerInput) => {
                let index = ui
                    .tasks
                    .selected_task()
                    .and_then(|task| task.confirmation.as_ref())
                    .map_or(0, |confirmation| confirmation.question.options.len());
                focus_answer(ui, index);
            }
            Some(Action::AnswerSubmit) => submit_answer(ui, net),
            _ => {}
        }
        return true;
    }
    for (index, rect) in ui.tasks.tabs.iter().enumerate() {
        if rect.contains((x, y).into()) {
            set_page(
                ui,
                match index {
                    0 => Page::Current,
                    _ => Page::Tasks,
                },
            );
            return true;
        }
    }
    let action = ui
        .tasks
        .hits
        .iter()
        .find(|(rect, _)| rect.contains((x, y).into()))
        .map(|(_, action)| action.clone());
    match action {
        Some(Action::PendingFilter(index)) => set_pending_filter(ui, net, index),
        Some(Action::NoteFilter(filter)) => set_note_filter(ui, filter),
        Some(Action::NoteGroup(group)) => set_note_group(ui, group),
        Some(Action::Select(id) | Action::JumpTask(id)) => select_task_row(ui, id),
        Some(Action::JumpNote(name)) => select_note(ui, &name),
        Some(Action::JumpCron(id)) => select_cron(ui, &id),
        Some(Action::DictLink(link)) => follow_dict_link(ui, net, &link),
        Some(Action::NoteAnswer(target)) => {
            super::term_links::activate(ui, net, target);
        }
        Some(Action::CronToggle) => super::cron::toggle_key(ui, net),
        Some(Action::AnswerChoice(index)) => {
            focus_answer(ui, index);
            choose_answer(ui, index);
        }
        Some(Action::AnswerInput) => {
            let index = ui
                .tasks
                .selected_task()
                .and_then(|task| task.confirmation.as_ref())
                .map_or(0, |confirmation| confirmation.question.options.len());
            focus_answer(ui, index);
        }
        Some(Action::AnswerSubmit) => submit_answer(ui, net),
        Some(Action::ExternalLink(open)) => open_external_reference(ui, &open),
        Some(Action::AnswerOpen) => focus_answer(ui, 0),
        // 点底部追问行：回到输入态，已经打的字不动。
        Some(Action::FollowupInput) => {
            super::task_followup::focus(ui);
        }
        Some(Action::ReassignPick(_) | Action::ReassignSubmit | Action::ReassignCancel) => {}
        None => {
            return ui.tasks.page == Page::Tasks
                && ui.tasks.page_area.contains((x, y).into())
                && !(notes_chat_mode(ui) && super::frame::in_transcript(ui, x, y));
        }
    }
    true
}

pub(super) fn wheel(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
    kind: MouseEventKind,
) -> bool {
    if ui.tasks.page != Page::Tasks {
        return false;
    }
    if ui.tasks.reassign.is_some() {
        let code = match kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            _ => return true,
        };
        reassign_key(ui, KeyEvent::new(code, KeyModifiers::NONE), None);
        return true;
    }
    if !ui.tasks.page_area.contains((x, y).into()) {
        return true;
    }
    if ui.tasks.pending_bar.contains((x, y).into()) {
        let shown = ui.tasks.shown();
        let records: Vec<_> = shown
            .iter()
            .filter(|task| task.scope == Scope::Room)
            .collect();
        let filters = ui.tasks.pending_filters(&records);
        let selected = filters
            .iter()
            .position(|filter| *filter == ui.tasks.pending_filter)
            .unwrap_or(0);
        let next = match kind {
            MouseEventKind::ScrollDown => (selected + 1).min(filters.len() - 1),
            MouseEventKind::ScrollUp => selected.saturating_sub(1),
            _ => return true,
        };
        set_pending_filter(ui, net, filters[next]);
        return true;
    }
    if notes_chat_mode(ui) && super::frame::in_transcript(ui, x, y) {
        super::input::wheel(ui, kind);
        return true;
    }
    let (value, max) = if ui.tasks.detail.contains((x, y).into()) {
        if ui.tasks.focus == ListFocus::Cron {
            (&mut ui.tasks.cron.detail_scroll, ui.tasks.cron.detail_max)
        } else {
            (&mut ui.tasks.detail_scroll, ui.tasks.detail_max)
        }
    } else if ui.tasks.notes.list.contains((x, y).into()) {
        (&mut ui.tasks.notes.offset, ui.tasks.notes.list_max)
    } else if ui.tasks.cron.list.contains((x, y).into()) {
        (&mut ui.tasks.cron.offset, ui.tasks.cron.list_max)
    } else if ui.tasks.list.contains((x, y).into()) {
        (&mut ui.tasks.offset, ui.tasks.list_max)
    } else {
        return true;
    };
    match kind {
        MouseEventKind::ScrollDown => *value = value.saturating_add(3).min(max),
        MouseEventKind::ScrollUp => *value = value.saturating_sub(3),
        _ => {}
    }
    true
}

pub(super) fn move_selection(ui: &mut UiState, delta: isize) {
    if ui.tasks.page != Page::Tasks || delta == 0 {
        return;
    }
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| task.scope == Scope::Room)
        .collect();
    let task_ids: Vec<String> = {
        let rows = ui.tasks.list_rows(&records);
        rows.iter()
            .filter_map(|item| match item {
                ListRow::Task(index) => Some(records[*index].id.clone()),
                _ => None,
            })
            .collect()
    };
    let cron_ids: Vec<String> = ui
        .tasks
        .cron
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect();
    let note_names: Vec<String> = ui
        .tasks
        .notes
        .visible()
        .map(|entry| entry.name.clone())
        .collect();
    let has = [
        !note_names.is_empty(),
        !task_ids.is_empty(),
        !cron_ids.is_empty(),
    ];
    let focus_index = match ui.tasks.focus {
        ListFocus::Notes => 0,
        ListFocus::Tasks => 1,
        ListFocus::Cron => 2,
    };
    let ids = [
        note_names.as_slice(),
        task_ids.as_slice(),
        cron_ids.as_slice(),
    ];
    let current_ids = ids[focus_index];
    let current_pos = match ui.tasks.focus {
        ListFocus::Tasks => current_ids
            .iter()
            .position(|id| Some(id) == ui.tasks.selected.as_ref()),
        ListFocus::Cron => current_ids
            .iter()
            .position(|id| Some(id) == ui.tasks.cron.selected.as_ref()),
        ListFocus::Notes => current_ids.iter().position(|id| {
            ui.tasks
                .notes
                .selected
                .as_deref()
                .is_some_and(|name| super::notes::same_note(id, name))
        }),
    };
    let at_boundary = match (delta > 0, current_pos, current_ids.len()) {
        (_, None, _) => true,
        (true, Some(pos), len) => pos + 1 == len,
        (false, Some(pos), _) => pos == 0,
    };
    if at_boundary {
        if let Some(next_focus) = next_focus(ui.tasks.focus, delta > 0, has) {
            enter_focus(ui, next_focus, delta > 0, &task_ids, &cron_ids, &note_names);
            return;
        }
    }
    if current_ids.is_empty() {
        return;
    }
    let len = current_ids.len() as isize;
    let cur = current_pos.unwrap_or(0) as isize;
    let next = ((cur + delta) % len + len) % len;
    let id = current_ids[next as usize].clone();
    match ui.tasks.focus {
        ListFocus::Tasks => {
            select_task_row(ui, id);
            ensure_task_visible(ui, &records);
        }
        ListFocus::Cron => {
            select_cron(ui, &id);
        }
        ListFocus::Notes => select_note(ui, &id),
    }
}

fn next_focus(from: ListFocus, down: bool, has: [bool; 3]) -> Option<ListFocus> {
    let order = [ListFocus::Notes, ListFocus::Tasks, ListFocus::Cron];
    let start = match from {
        ListFocus::Notes => 0,
        ListFocus::Tasks => 1,
        ListFocus::Cron => 2,
    };
    let step: isize = if down { 1 } else { -1 };
    for offset in 1..3 {
        let index = (start as isize + step * offset + 3) % 3;
        if has[index as usize] {
            return Some(order[index as usize]);
        }
    }
    None
}

fn enter_focus(
    ui: &mut UiState,
    focus: ListFocus,
    down: bool,
    task_ids: &[String],
    cron_ids: &[String],
    note_names: &[String],
) {
    let pick = |ids: &[String]| {
        if down {
            ids.first().cloned()
        } else {
            ids.last().cloned()
        }
    };
    match focus {
        ListFocus::Tasks => {
            if let Some(id) = pick(task_ids) {
                select_task_row(ui, id);
            }
        }
        ListFocus::Cron => {
            if let Some(id) = pick(cron_ids) {
                select_cron(ui, &id);
            }
        }
        ListFocus::Notes => {
            if let Some(name) = pick(note_names) {
                select_note(ui, &name);
            }
        }
    }
}

fn ensure_task_visible(ui: &mut UiState, records: &[&Task]) {
    let rows = ui.tasks.list_rows(records);
    let at: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(row, item)| match item {
            ListRow::Task(index) => Some((*index, row)),
            _ => None,
        })
        .collect();
    let Some((_, next_index)) = at
        .iter()
        .find(|(index, _)| Some(&records[*index].id) == ui.tasks.selected.as_ref())
        .copied()
    else {
        return;
    };
    let visible = ui.tasks.list.height.max(1) as usize;
    if next_index <= ui.tasks.offset {
        ui.tasks.offset = if next_index < visible {
            0
        } else {
            next_index.saturating_sub(1)
        };
    } else if next_index >= ui.tasks.offset.saturating_add(visible) {
        ui.tasks.offset = next_index.saturating_sub(visible.saturating_sub(1));
    }
}

pub(super) fn scroll_page(ui: &mut UiState, back: bool) {
    if ui.tasks.page != Page::Tasks {
        return;
    }
    // 定时段翻页与 Home/End 共用 cron::key 的夹取口径，避免两套步长。
    if ui.tasks.focus == ListFocus::Cron {
        super::cron::key(
            ui,
            if back {
                KeyCode::PageUp
            } else {
                KeyCode::PageDown
            },
        );
        return;
    }
    let (value, max, amount) = if ui.tasks.focus == ListFocus::Notes
        || (ui.tasks.focus == ListFocus::Tasks
            && ui.tasks.list.is_empty()
            && !ui.tasks.detail.is_empty())
    {
        (
            &mut ui.tasks.detail_scroll,
            ui.tasks.detail_max,
            (ui.tasks.detail.height.saturating_sub(2) as usize).max(1),
        )
    } else {
        (
            &mut ui.tasks.offset,
            ui.tasks.list_max,
            (ui.tasks.list.height as usize).max(1),
        )
    };
    *value = if back {
        value.saturating_sub(amount)
    } else {
        value.saturating_add(amount).min(max)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, status: &str, steps: Vec<TaskStep>) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": id, "job_id": id, "scope": "room", "from": "alice", "runner": "mac/rumi",
            "title": "标题", "status": status, "result": "", "updated_ms": 1,
            "steps": steps
        }))
        .unwrap()
    }

    /// cron 焦点下：翻页与滚轮作用于详情滚动而非列表选中；上下键仍切换选中并把详情复位。
    /// 改前 cron.detail_max 恒 0，翻页/滚轮都被夹在 0，详情滚不动。
    #[test]
    fn cron_scroll_events_move_detail_not_selection() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Cron;
        ui.tasks.page_area = Rect::new(0, 0, 60, 20);
        let goal = (0..60)
            .map(|i| format!("目标行 {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        ui.tasks.cron.sync(vec![
            rumi_core::protocol::CronItem {
                id: "c1".into(),
                name: "定时一".into(),
                owner: "tester".into(),
                enabled: true,
                goal,
                ..Default::default()
            },
            rumi_core::protocol::CronItem {
                id: "c2".into(),
                name: "定时二".into(),
                owner: "tester".into(),
                enabled: true,
                ..Default::default()
            },
        ]);
        ui.tasks.cron.selected = Some("c1".into());
        let detail_area = Rect::new(0, 0, 60, 12);
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        terminal
            .draw(|frame| super::super::cron::draw_detail(frame, &mut ui, detail_area))
            .unwrap();
        assert!(ui.tasks.cron.detail_max > 0, "长内容应可滚动");
        let selected = ui.tasks.cron.selected.clone();

        scroll_page(&mut ui, false);
        assert!(ui.tasks.cron.detail_scroll > 0, "翻页应滚动详情");
        assert_eq!(ui.tasks.cron.selected, selected, "翻页不改选中项");

        ui.tasks.cron.detail_scroll = 0;
        assert!(wheel(
            &mut ui,
            None,
            detail_area.x + 1,
            detail_area.y + 1,
            MouseEventKind::ScrollDown
        ));
        assert!(ui.tasks.cron.detail_scroll > 0, "滚轮应滚动详情");
        assert_eq!(ui.tasks.cron.selected, selected, "滚轮不改选中项");

        move_selection(&mut ui, 1);
        assert_ne!(ui.tasks.cron.selected, selected, "上下键仍切换选中项");
        assert_eq!(ui.tasks.cron.detail_scroll, 0, "切换选中详情回顶部");
    }

    #[test]
    fn answer_copy_text_only_copies_the_free_input_draft() {
        let mut ui = super::super::state::bare("tester");
        let mut task = card("t1", "running", Vec::new());
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: rumi_core::protocol::TaskQuestion {
                id: "q1".into(),
                options: vec![rumi_core::protocol::TaskOption {
                    id: "a".into(),
                    label: "选项A".into(),
                    ..Default::default()
                }],
                allow_input: true,
                ..Default::default()
            },
            answer: None,
        });
        ui.tasks.sync(vec![task]);
        ui.tasks.selected = Some("t1".into());
        ui.tasks.answer_focus = Some(("t1".into(), "q1".into(), 1));
        ui.tasks
            .answers
            .entry(("t1".into(), "q1".into()))
            .or_default()
            .text = "回答草稿".into();
        assert_eq!(answer_copy_text(&ui).as_deref(), Some("回答草稿"));
        // 焦点在选项行上时没有可复制的输入。
        ui.tasks.answer_focus = Some(("t1".into(), "q1".into(), 0));
        assert!(answer_copy_text(&ui).is_none());
    }

    #[test]
    fn detail_request_fills_in_what_the_slim_snapshot_dropped() {
        let mut state = State::default();
        state.sync(vec![card("done-card", "done", Vec::new())]);
        state.selected = Some("done-card".into());
        assert_eq!(state.selected_task().unwrap().steps.len(), 0);

        let mut full = card(
            "done-card",
            "done",
            vec![TaskStep {
                n: 1,
                title: "第一步".into(),
                ..Default::default()
            }],
        );
        full.updated_ms = 2;
        state.apply_detail(full);
        assert_eq!(state.selected_task().unwrap().steps.len(), 1);

        // 新快照比详情新时不拿旧详情顶替。
        state.sync(vec![{
            let mut newer = card("done-card", "done", Vec::new());
            newer.updated_ms = 3;
            newer
        }]);
        assert_eq!(state.selected_task().unwrap().steps.len(), 0);
    }

    #[test]
    fn detail_is_requested_once_per_version() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut state = State::default();
        state.sync(vec![card("done-card", "done", Vec::new())]);
        state.selected = Some("done-card".into());

        state.request_detail(&tx);
        state.request_detail(&tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::TaskDetail { ref id }) if id == "done-card"
        ));
        assert!(rx.try_recv().is_err());

        // 没结案的卡详情本来就在快照里，不该再发请求。
        state.sync(vec![card(
            "running-card",
            "inflight",
            vec![TaskStep {
                n: 1,
                title: "跑着".into(),
                ..Default::default()
            }],
        )]);
        state.selected = Some("running-card".into());
        state.request_detail(&tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn wrapped_task_title_stays_above_update_metadata() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let first = "修复标题折行后被任务元数据打断的问题";
        let last = "长标题的后半段和状态应当保持相邻";
        let mut task: Task = serde_json::from_value(serde_json::json!({
            "id": "1a2742c67a5-18", "job_id": "card", "scope": "room", "from": "smc",
            "runner": "mac/SMC20502/rumi", "title": format!("{first}\n{last}"),
            "status": "blocked", "result": "", "updated_ms": 1797245396000_i64,
            "priority": 0
        }))
        .unwrap();
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        ui.tasks.selected = Some(task.id.clone());
        for (width, bytes, badge, meta_rows) in [
            (120, Some(3482), " [3.4KB]", 1),
            (120, None, "", 1),
            (65, Some(3482), " [3.4KB]", 2),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            task.context_bytes = bytes;
            ui.tasks.sync(vec![task.clone()]);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();

            let rows = &ui.selectable_lines;
            let updated = crate::ledger::format_ts(task.updated_ms);
            let metadata = format!("P2（体验优化）· smc 更新 {updated} · 1a2742c67a5-18{badge}");
            let meta = rows
                .iter()
                .position(|row| row.starts_with("P2（体验优化）· smc 更新 "))
                .unwrap_or_else(|| panic!("missing {metadata:?}: {rows:?}"));
            assert_eq!(rows[meta..meta + meta_rows].concat(), metadata);
            if width == 65 {
                assert!(meta > 1, "title must wrap above metadata: {rows:?}");
            }
            let title: String = rows[..meta]
                .iter()
                .flat_map(|row| row.chars().filter(|ch| !ch.is_whitespace()))
                .collect();
            assert_eq!(title, format!("{first}{last}·blocked"));
            assert!(!rows.iter().any(|row| row.starts_with("执行器：")));
        }
    }

    #[test]
    fn delete_waits_for_the_hubs_task_list() {
        let mut ui = super::super::state::bare("owner");
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": "card", "job_id": "card", "scope": "room", "from": "owner",
            "runner": "rumi", "title": "Card", "status": "paused", "result": "", "updated_ms": 1
        }))
        .unwrap();
        ui.tasks.sync(vec![task.clone()]);
        ui.tasks.selected = Some(task.id.clone());
        let (tx, mut rx) = mpsc::channel(1);
        delete_key(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        delete_key(&mut ui, Some(&tx));
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::TaskControl {
            id, action: TaskAction::Delete, ..
        } if id == task.id));
        ui.tasks.sync(vec![task]);
        assert!(ui.tasks.selected_task().is_some());
        ui.tasks.sync(Vec::new());
        assert!(ui.tasks.records().is_empty());
    }

    /// 「新增要求」正文加粗，`<< 来源` 前缀仍 dim：加粗只落在追问原文上，不整行。
    #[test]
    fn addition_text_is_bold_and_prefix_is_not() {
        let palette = super::super::theme::Palette::resolve(
            super::super::theme::ThemeKind::Color,
            super::super::theme::ColorLevel::TrueColor,
        );
        let style = addition_style(&palette);
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(style.fg, Some(palette.mist), "加粗与分区标题同源：mist");
        let lines = render_addition_lines(
            "1a24b34746a-1cb",
            "换个字符吧",
            40,
            Style::default().fg(palette.dim),
            style,
        );
        let spans = &lines[0].spans;
        assert!(
            !spans[0].style.add_modifier.contains(Modifier::BOLD),
            "前缀不加粗"
        );
        assert!(
            spans
                .iter()
                .skip(1)
                .any(|span| span.style.add_modifier.contains(Modifier::BOLD)),
            "追问句本体加粗"
        );
    }

    #[test]
    fn fullscreen_detail_column_keeps_centered_reading_width() {
        let content = Rect::new(10, 2, 60, 20);
        let got = fullscreen_detail_column(content);
        assert_eq!(got.x, 12);
        assert_eq!(got.width, 56);
        assert_eq!(got.y, content.y);
        assert_eq!(got.height, content.height);
    }

    #[test]
    fn detail_chat_hides_chat_when_width_cannot_fit_both_minimums() {
        let total = Rect::new(0, 0, PANE_GAP + DETAIL_CHAT_MIN_COLS + CHAT_MIN_COLS - 1, 8);
        let (detail, chat) = split_detail_chat_columns(total);
        assert_eq!(detail, total);
        assert!(chat.is_empty());
    }

    #[test]
    fn detail_chat_uses_exact_minimum_widths_at_threshold() {
        let total = Rect::new(0, 0, PANE_GAP + DETAIL_CHAT_MIN_COLS + CHAT_MIN_COLS, 8);
        let (detail, chat) = split_detail_chat_columns(total);
        assert_eq!(detail.width, DETAIL_CHAT_MIN_COLS);
        assert_eq!(chat.width, CHAT_MIN_COLS);
    }

    #[test]
    fn detail_chat_keeps_both_minimums_with_extra_width() {
        let total = Rect::new(0, 0, 400, 8);
        let (detail, chat) = split_detail_chat_columns(total);
        assert!(detail.width >= DETAIL_CHAT_MIN_COLS);
        assert!(chat.width >= CHAT_MIN_COLS);
    }

    #[test]
    fn detail_chat_outer_layout_uses_fullwidth_before_split() {
        let content = Rect::new(0, 0, 260, 24);
        let (list, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Tasks);
        assert!(list.is_empty());
        assert!(detail.width >= DETAIL_CHAT_MIN_COLS);
        assert!(chat.width >= CHAT_MIN_COLS);
        assert!(detail.width > 132, "DetailChat 不应受全屏阅读宽上限约束");
    }

    #[test]
    fn detail_chat_outer_layout_degrades_when_total_width_below_threshold() {
        let total_width = PANE_GAP + DETAIL_CHAT_MIN_COLS + CHAT_MIN_COLS - 1;
        let content = Rect::new(0, 0, total_width, 24);
        let (_, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Tasks);
        assert!(chat.is_empty());
        assert_eq!(detail.width, content.width);
    }

    #[test]
    fn notes_detail_chat_uses_full_width_at_207_columns() {
        let content = Rect::new(0, 0, 207, 50);
        let (list, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Notes);
        assert!(list.is_empty());
        assert_eq!(detail.x, content.x);
        assert_eq!(detail.width, 127);
        assert_eq!(chat.width, 80);
        assert_eq!(detail.right(), chat.x);
        assert_eq!(chat.right(), content.right());
        assert_eq!(chat.bottom(), content.bottom());
    }

    #[test]
    fn detail_chat_clears_previous_page_across_the_terminal() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut terminal = Terminal::new(TestBackend::new(207, 50)).unwrap();
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Cron;
        ui.tasks.pane_mode = PaneMode::DetailChat;
        let previous = "\u{e000}".repeat(207);
        terminal
            .draw(|frame| {
                for y in 0..50 {
                    frame
                        .buffer_mut()
                        .set_string(0, y, &previous, Style::default());
                }
                super::super::frame::draw(frame, &mut ui);
            })
            .unwrap();
        assert!(terminal
            .backend()
            .buffer()
            .content
            .iter()
            .all(|cell| cell.symbol() != "\u{e000}"));
    }

    #[test]
    fn detail_chat_composer_matches_current_at_207_by_50() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (_, _, chat) = layout_task_columns(
            Rect::new(0, 2, 207, 47),
            PaneMode::DetailChat,
            ListFocus::Cron,
        );
        let mut combined = Terminal::new(TestBackend::new(207, 50)).unwrap();
        let mut current = Terminal::new(TestBackend::new(chat.width, 50)).unwrap();
        let mut ui = super::super::state::bare("tester");
        for input in ["/na", "first\n\nlast"] {
            ui.input = input.into();
            ui.cursor = input.chars().count();
            set_page(&mut ui, Page::Current);
            current
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            set_page(&mut ui, Page::Tasks);
            ui.tasks.focus = ListFocus::Cron;
            ui.tasks.pane_mode = PaneMode::DetailChat;
            combined
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let bottom_rule = chat.bottom() - 1;
            let current = current.backend().buffer();
            let combined = combined.backend().buffer();
            assert_eq!(combined[(chat.x, bottom_rule)].symbol(), "─");
            for y in (bottom_rule - 4)..=bottom_rule {
                for x in 0..chat.width {
                    assert_eq!(current[(x, y)], combined[(chat.x + x, y)], "{x},{y}");
                }
            }
        }
    }

    #[test]
    fn notes_detail_chat_hides_list_when_space_cannot_fit() {
        let content = Rect::new(0, 0, 200, 24);
        let (list, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Notes);
        assert!(list.is_empty());
        assert_eq!(detail.x, content.x);
        assert_eq!(detail.width, 120);
        assert_eq!(chat.width, 80);
        assert_eq!(chat.right(), content.right());
    }

    #[test]
    fn notes_detail_chat_under_200_keeps_hard_min_with_clipping() {
        let content = Rect::new(0, 0, 180, 24);
        let (list, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Notes);
        assert!(list.is_empty());
        assert_eq!(detail.width, 120);
        assert_eq!(chat.width, 80);
        assert!(chat.right() > content.right(), "窄屏允许终端裁剪右侧");
    }

    #[test]
    fn notes_left_key_enters_detail_chat_directly_and_is_idempotent() {
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Notes;
        ui.tasks.notes.selected = Some("demo-note".into());
        ui.tasks.pane_mode = PaneMode::Split;

        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailChat);
        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailChat);
    }

    #[test]
    fn notes_right_key_restores_split_directly_and_is_idempotent() {
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Notes;
        ui.tasks.notes.selected = Some("demo-note".into());
        ui.tasks.pane_mode = PaneMode::DetailChat;

        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
    }

    #[test]
    fn notes_esc_leaves_chat_to_split_not_detail_only() {
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Notes;
        ui.tasks.notes.selected = Some("demo-note".into());
        ui.tasks.pane_mode = PaneMode::DetailChat;

        assert!(notes_chat_mode(&ui));
        leave_notes_chat(&mut ui);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
    }

    #[test]
    fn notes_without_selection_never_reaches_detail_only() {
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Notes;
        ui.tasks.notes.selected = None;

        ui.tasks.pane_mode = PaneMode::Split;
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::ListOnly);
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);

        // 残留态（带选中进过全屏详情后取消选中）：任一键都归位 Split。
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::Split);
    }

    #[test]
    fn tasks_and_cron_cycle_behavior_is_unchanged() {
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);

        ui.tasks.focus = ListFocus::Tasks;
        ui.tasks.pane_mode = PaneMode::Split;
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailOnly);
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailChat);
        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailOnly);
        ui.tasks.pane_mode = PaneMode::Split;
        horizontal_pane_key(&mut ui, false);
        assert_eq!(ui.tasks.pane_mode, PaneMode::ListOnly);

        ui.tasks.focus = ListFocus::Cron;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        horizontal_pane_key(&mut ui, true);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailChat);
        leave_notes_chat(&mut ui);
        assert_eq!(ui.tasks.pane_mode, PaneMode::DetailOnly);
    }

    #[test]
    fn breakpoint_tiers_follow_terminal_width() {
        assert_eq!(breakpoint(40), Breakpoint::Compact);
        assert_eq!(breakpoint(COMPACT_MAX_COLS - 1), Breakpoint::Compact);
        assert_eq!(breakpoint(COMPACT_MAX_COLS), Breakpoint::Regular);
        assert_eq!(breakpoint(WIDE_MIN_COLS - 1), Breakpoint::Regular);
        assert_eq!(breakpoint(WIDE_MIN_COLS), Breakpoint::Wide);
        assert_eq!(breakpoint(400), Breakpoint::Wide);
    }

    #[test]
    fn compact_split_stacks_list_above_detail() {
        let content = Rect::new(0, 0, 50, 24);
        let (list, detail, chat) = layout_task_columns(content, PaneMode::Split, ListFocus::Tasks);
        assert!(chat.is_empty());
        assert_eq!(list.x, content.x);
        assert_eq!(list.width, content.width);
        assert_eq!(list.y, content.y);
        assert_eq!(detail.x, content.x);
        assert_eq!(detail.width, content.width);
        assert!(detail.y >= list.bottom(), "详情必须整段落在列表下方");
        assert_eq!(detail.bottom(), content.bottom());
        assert!(list.height >= COMPACT_LIST_MIN_ROWS);
        assert!(detail.height + 1 >= COMPACT_DETAIL_MIN_ROWS);
    }

    #[test]
    fn compact_split_caps_list_height_on_tall_terminals() {
        let content = Rect::new(0, 0, 44, 60);
        let (list, detail, _) = layout_task_columns(content, PaneMode::Split, ListFocus::Tasks);
        assert_eq!(list.height, COMPACT_LIST_MAX_ROWS);
        assert!(detail.height > list.height, "高终端把多余行让给详情阅读");
    }

    #[test]
    fn compact_split_falls_back_to_list_only_when_too_short() {
        let content = Rect::new(0, 0, 50, 10);
        let (list, detail, chat) = layout_task_columns(content, PaneMode::Split, ListFocus::Tasks);
        assert_eq!(list, content);
        assert!(detail.is_empty());
        assert!(chat.is_empty());
    }

    #[test]
    fn compact_detail_chat_stacks_detail_above_chat_for_all_focuses() {
        for focus in [ListFocus::Tasks, ListFocus::Cron, ListFocus::Notes] {
            let content = Rect::new(0, 0, 50, 30);
            let (list, detail, chat) = layout_task_columns(content, PaneMode::DetailChat, focus);
            assert!(list.is_empty());
            assert_eq!(detail.x, content.x);
            assert_eq!(detail.width, content.width);
            assert_eq!(chat.x, content.x);
            assert_eq!(chat.width, content.width);
            assert!(chat.y >= detail.bottom(), "{focus:?}: 对话必须整段落在详情下方");
            assert_eq!(chat.bottom(), content.bottom());
            assert!(detail.height >= COMPACT_DETAIL_MIN_ROWS);
            assert!(chat.height >= COMPACT_CHAT_MIN_ROWS);
        }
    }

    #[test]
    fn compact_detail_chat_hides_chat_when_too_short() {
        let content = Rect::new(0, 0, 50, 12);
        let (_, detail, chat) =
            layout_task_columns(content, PaneMode::DetailChat, ListFocus::Cron);
        assert!(chat.is_empty());
        assert_eq!(detail.width, content.width);
    }

    /// 窄屏 DetailChat 全帧渲染冒烟：Cron 与 Notes 两条绘制路径都不 panic，
    /// 且详情只占上半段，下半段让给对话（证明堆叠真的落到绘制，不只是矩形计算）。
    #[test]
    fn compact_detail_chat_renders_without_panic() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        for focus in [ListFocus::Cron, ListFocus::Notes] {
            let mut terminal = Terminal::new(TestBackend::new(44, 30)).unwrap();
            let mut ui = super::super::state::bare("tester");
            set_page(&mut ui, Page::Tasks);
            ui.tasks.focus = focus;
            ui.tasks.pane_mode = PaneMode::DetailChat;
            ui.tasks.cron.sync(vec![rumi_core::protocol::CronItem {
                id: "c1".into(),
                name: "定时一".into(),
                owner: "tester".into(),
                enabled: true,
                goal: "目标".repeat(40),
                ..Default::default()
            }]);
            ui.tasks.cron.selected = Some("c1".into());
            if focus == ListFocus::Notes {
                ui.tasks.notes.selected = Some("demo-note".into());
            }
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(
                ui.tasks.detail.bottom() < ui.tasks.page_area.bottom(),
                "{focus:?}: 详情只占上半段，下半段留给对话"
            );
        }
    }

    #[test]
    fn regular_and_wide_split_keep_side_by_side() {
        for width in [COMPACT_MAX_COLS, 120, WIDE_MIN_COLS, 240] {
            let content = Rect::new(0, 0, width, 24);
            let (list, detail, chat) = layout_task_columns(content, PaneMode::Split, ListFocus::Tasks);
            assert!(chat.is_empty());
            assert_eq!(list.width, list_column_width(width), "{width} 列列表宽不变");
            assert!(detail.x >= list.right(), "{width} 列仍是左右分栏");
            assert_eq!(list.y, content.y);
            assert_eq!(detail.y, content.y + 1);
            assert_eq!(detail.right(), content.right());
        }
    }

    /// resize 不重启：同一 Terminal 从宽屏缩到手机档，列表/详情命中区随帧重排。
    #[test]
    fn resize_relayouts_panes_without_restart() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.sync(vec![card("card", "blocked", Vec::new())]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let wide_list = ui.tasks.list;
        let wide_detail = ui.tasks.detail;
        assert!(!wide_list.is_empty() && !wide_detail.is_empty());
        assert!(wide_detail.x >= wide_list.right(), "宽屏是左右分栏");

        terminal.backend_mut().resize(44, 30);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.detail.y >= ui.tasks.list.bottom(), "窄屏改为上下堆叠");
        assert_eq!(ui.tasks.detail.width, 44);
        assert!(ui.tasks.list.width <= 44);

        terminal.backend_mut().resize(120, 30);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.detail.x >= ui.tasks.list.right(), "拉宽后恢复左右分栏");
    }

    /// 窄屏详情长文按可用宽度折行，滚动上限回填真实内容高度并夹取（沿用
    /// detail.rs 的 painted.max_scroll 口径），列表偏移同样夹在 list_max 内。
    #[test]
    fn compact_detail_and_list_scroll_clamp_to_real_content() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(44, 24)).unwrap();
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        let mut task = card("card", "blocked", Vec::new());
        task.result = "很长的一段交付说明，需要在窄屏上完整可读。".repeat(20);
        ui.tasks.sync(vec![task]);
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.detail_max > 0, "长文必须产生真实滚动上限");
        ui.tasks.detail_scroll = usize::MAX;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.detail_scroll, ui.tasks.detail_max);
        assert!(
            ui.selectable_lines.iter().any(|row| row.contains("完整可读")),
            "滚到底能读到正文末尾，不被截断"
        );

        ui.tasks.pane_mode = PaneMode::Split;
        ui.tasks.offset = usize::MAX;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.offset <= ui.tasks.list_max);
    }

    /// 窄屏 cron 详情：滚动上限仍按实际绘制回填（不回退 ba966f17 的修复）。
    #[test]
    fn compact_cron_detail_scroll_backfill_survives() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(44, 24)).unwrap();
        let mut ui = super::super::state::bare("tester");
        set_page(&mut ui, Page::Tasks);
        ui.tasks.focus = ListFocus::Cron;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let item = rumi_core::protocol::CronItem {
            id: "cron-1".into(),
            name: "nightly".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            owner: "tester".into(),
            enabled: true,
            goal: "很长的一段定时任务说明，需要在窄屏上完整可读。".repeat(20),
            ..Default::default()
        };
        ui.tasks.cron.sync(vec![item]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.cron.detail_max > 0);
        assert!(ui.tasks.cron.detail_view > 0);
        ui.tasks.cron.detail_scroll = usize::MAX;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.cron.detail_scroll, ui.tasks.cron.detail_max);
    }
}
