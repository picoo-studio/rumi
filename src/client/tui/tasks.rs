//! Ruminations 页（原 Tasks 页）：左栏任务 / 笔记 / 定时，右侧共用详情。
//! - 列表筛选与导航；
//! - 详情与抽屉渲染；
//! - 操作提交与状态回写。

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Tabs};
use ratatui::Frame;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use tokio::sync::mpsc;

use rumi_core::protocol::{
    ClientMsg, Phase, Scope, StepStatus, Task, TaskAction, TaskStep, Todo, RUMI,
};

use super::{paint, Kind, UiState, View};

#[derive(Default)]
pub(super) struct State {
    pub(super) cron: super::cron::State,
    records: Vec<Task>,
    /// Cron 预约行（只读，不混进 records）。
    bookings: Vec<Task>,
    plans: Vec<Plan>,
    pub page: Page,
    pending_filter: super::task_view::Filter,
    pending_bar: Rect,
    selected: Option<String>,
    marked: Vec<String>,
    merge: Option<MergeForm>,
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
    optimistic_deleted: HashMap<String, u64>,
    last_answer: Option<rumi_core::protocol::TaskAnswer>,
    withdrawing: bool,
    answer_focus: Option<(String, String, usize)>,
    detail_cache: Option<DetailLayoutCache>,
    detail_cache_hits: u64,
    detail_cache_full_builds: u64,
    detail_cache_incremental_appends: u64,
}

fn external_link_style(palette: &crate::client::theme::Palette, base: Style) -> Style {
    base.fg(palette.mention).add_modifier(Modifier::UNDERLINED)
}

pub(super) fn screen_links(ui: &UiState, area: Rect) -> Vec<(Rect, String)> {
    if ui.tasks.page != Page::Tasks || ui.tasks.merge.is_some() || ui.tasks.reassign.is_some() {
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

struct MergeForm {
    ids: Vec<String>,
    choice: usize,
    text: String,
    cursor: usize,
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
const OPTIMISTIC_DELETE_HOLD_MS: u64 = 12_000;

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

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PaneMode {
    ListOnly,
    #[default]
    Split,
    DetailOnly,
}

struct Plan {
    job_id: String,
    items: Vec<Todo>,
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
    ToggleGoal,
    ToggleThinking,
    MergeGoal(usize),
    MergeSubmit,
    MergeCancel,
    BeginReassign,
    ReassignPick(usize),
    ReassignSubmit,
    ReassignCancel,
    ExternalLink(String),
    JumpNote(String),
    JumpTask(String),
    JumpCron(String),
    /// 笔记正文里的 AVG 式链接：按目标类型跳转或打开。
    DictLink(super::dictionary::DictLink),
    /// 笔记正文里跟着任务链接列出的待决选项：点了直接作答（危险项仍要 Enter 确认）。
    NoteAnswer(super::term_links::TermTarget),
    /// 定时详情 footer：停用/继续当前项。
    CronToggle,
    /// 定时详情 footer：跳到最近一次运行产生的任务。
    CronRunTask,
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
        let now = rumi_core::protocol::now_ms();
        let incoming_ids: HashSet<&str> = records.iter().map(|task| task.id.as_str()).collect();
        self.optimistic_deleted
            .retain(|id, until| *until > now && incoming_ids.contains(id.as_str()));
        let records: Vec<Task> = records
            .into_iter()
            .filter(|task| !self.optimistic_deleted.contains_key(&task.id))
            .collect();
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
        for task in records.iter().rev() {
            self.plan(
                task.job_id.clone(),
                task.scope,
                task.peer.clone(),
                task.runner.clone(),
                task.todos.clone(),
            );
        }
        self.records = records;
        self.marked
            .retain(|id| self.records.iter().any(|task| &task.id == id));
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

    fn selected_task(&self) -> Option<&Task> {
        let id = self.selected.as_deref()?;
        self.records
            .iter()
            .chain(&self.bookings)
            .find(|task| task.id == id)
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

    pub fn plan(
        &mut self,
        job_id: String,
        _scope: Scope,
        _peer: Option<String>,
        _runner: String,
        items: Vec<Todo>,
    ) {
        self.plans.retain(|plan| plan.job_id != job_id);
        for task in &mut self.records {
            if task.job_id == job_id {
                task.todos.clone_from(&items);
            }
        }
        if !items.is_empty() {
            self.plans.push(Plan { job_id, items });
        }
    }
}

fn visible(view: &View, scope: Scope, peer: Option<&str>) -> bool {
    match view {
        View::Room => scope == Scope::Room,
        View::Dm(name) => scope == Scope::Dm && peer == Some(name.as_str()),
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
            && (item == format!("@{runner}")
                || item == format!("agent: {runner}")
                || item == format!("bot: {runner}"))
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
        "done" | "accepted" | "error" | "cancelled" | "canceled" | "stopped" | "cleared"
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
        ui.tasks.marked.clear();
        ui.tasks.merge = None;
        ui.tasks.reassign = None;
    }
    ui.tasks.page = page;
    ui.tasks.delete_confirm = None;
    ui.selection_anchor = None;
    ui.selection_end = None;
    ui.transcript_size = (0, 0);
    ui.ask_marks.clear();
    ui.reply_marks.clear();
    ui.name_marks.clear();
    ui.tasks.hits.clear();
}

pub(super) fn horizontal_pane_key(ui: &mut UiState, right: bool) {
    ui.tasks.pane_mode = match (ui.tasks.pane_mode, right) {
        (PaneMode::Split, true) => PaneMode::DetailOnly,
        (PaneMode::Split, false) => PaneMode::ListOnly,
        (PaneMode::ListOnly, true) => PaneMode::Split,
        (PaneMode::DetailOnly, false) => PaneMode::Split,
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
    if ui.tasks.page == Page::Tasks {
        super::notes::refresh(&mut ui.tasks.notes);
    }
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
    let tab_titles = [" Current ", " Ruminations "];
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
        Paragraph::new(crate::BUILD_TITLE)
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
            .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
            .collect();
        draw_tasks(frame, ui, areas[2], &records);
        if ui.tasks.reassign.is_some() {
            draw_reassign(frame, ui, areas[2]);
        } else if ui.tasks.merge.is_some() {
            draw_merge(frame, ui, areas[2]);
        } else if ui.tasks.answer_focus.is_some() {
            draw_answer_modal(frame, ui, areas[2]);
        }
        return None;
    }
    Some(areas[2])
}

/// 后台 lane：定时、任务执行、agent 派发、bot 间 send。这些条目单独排在任务页，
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

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_start_matches('#')
        .trim()
        .to_string()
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

pub(super) fn begin_merge(ui: &mut UiState) {
    // 并卡已下线：把新要求塞进存量任务用续派（goal 追加），不再造一张合并卡。
    ui.toast = "并卡已下线：按住 Cmd 选任务后直接续派新增要求".into();
}

#[allow(dead_code)]
pub(super) fn begin_merge_offline(ui: &mut UiState) {
    if !ui.input.is_empty() || !ui.images.is_empty() {
        ui.toast = "current 有草稿，先发送或清空".into();
        return;
    }
    let ids: Vec<_> =
        ui.tasks
            .marked
            .iter()
            .filter(|id| {
                ui.tasks.records.iter().any(|task| {
                    &task.id == *id && visible(&ui.view, task.scope, task.peer.as_deref())
                })
            })
            .cloned()
            .collect();
    if ids.len() < 2 {
        ui.toast = "按住 Cmd 点击至少两个任务，再按 Cmd+G 合并（Ctrl 也可）".into();
        return;
    }
    ui.tasks.answer_focus = None;
    ui.tasks.delete_confirm = None;
    ui.tasks.merge = Some(MergeForm {
        ids,
        choice: 0,
        text: String::new(),
        cursor: 0,
    });
    ui.toast = "选择主题目标，Enter 提交合并请求；Esc 取消".into();
}

fn merge_goal(task: &Task) -> &str {
    if task.goal.trim().is_empty() {
        &task.title
    } else {
        &task.goal
    }
}

fn submit_merge(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let result = (|| {
        let form = ui.tasks.merge.as_ref().ok_or("没有待合并任务")?;
        if ui.name.is_empty() {
            return Err("先起名，再合并任务".to_string());
        }
        let sources: Vec<_> = form
            .ids
            .iter()
            .map(|id| {
                ui.tasks
                    .records
                    .iter()
                    .find(|task| {
                        &task.id == id && visible(&ui.view, task.scope, task.peer.as_deref())
                    })
                    .ok_or_else(|| format!("来源任务 {id} 已失效；Esc 返回重新选择"))
            })
            .collect::<Result<_, _>>()?;
        let goal = sources
            .get(form.choice)
            .map_or(form.text.as_str(), |task| merge_goal(task))
            .trim();
        if goal.is_empty() {
            return Err("请先选择或填写主题目标".into());
        }
        let (runner, to) = match &ui.view {
            View::Room => (RUMI.to_string(), None),
            View::Dm(peer) => (peer.clone(), Some(peer.clone())),
        };
        let msg = ClientMsg::TaskMerge {
            goal: goal.to_string(),
            sources: form.ids.clone(),
            runner,
            to,
        };
        rumi_core::wire::frame_of(&msg).map_err(|error| format!("合并请求无法发送：{error}"))?;
        net.ok_or("没有发出去，请检查连接")?
            .try_send(msg)
            .map_err(|_| "没有发出去，请检查连接".to_string())?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            ui.tasks.merge = None;
            ui.tasks.marked.clear();
            set_page(ui, Page::Current);
            ui.toast = "合并请求已发送，等待系统确认".into();
        }
        Err(error) => ui.toast = error,
    }
}

pub(super) fn merge_paste(ui: &mut UiState, text: &str) -> bool {
    let Some(form) = &mut ui.tasks.merge else {
        return false;
    };
    form.choice = form.ids.len();
    let at = super::input::byte_at(&form.text, form.cursor);
    let text = text.replace(['\r', '\n'], " ");
    form.text.insert_str(at, &text);
    form.cursor += text.chars().count();
    true
}

pub(super) fn clear_marks(ui: &mut UiState) -> bool {
    if ui.tasks.marked.is_empty() {
        return false;
    }
    ui.tasks.marked.clear();
    ui.toast = "已清空多选".into();
    true
}

pub(super) fn merge_key(
    ui: &mut UiState,
    key: KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    let Some(form) = &mut ui.tasks.merge else {
        return false;
    };
    if key.kind != KeyEventKind::Press {
        return true;
    }
    match key.code {
        KeyCode::Esc => ui.tasks.merge = None,
        KeyCode::Enter => submit_merge(ui, net),
        KeyCode::Up | KeyCode::BackTab => {
            form.choice = form.choice.checked_sub(1).unwrap_or(form.ids.len());
        }
        KeyCode::Down | KeyCode::Tab => {
            form.choice = (form.choice + 1) % (form.ids.len() + 1);
        }
        KeyCode::Char(ch)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::ALT) =>
        {
            merge_paste(ui, &ch.to_string());
        }
        code if form.choice == form.ids.len() => {
            let mut chars: Vec<_> = form.text.chars().collect();
            match code {
                KeyCode::Backspace if form.cursor > 0 => {
                    form.cursor -= 1;
                    chars.remove(form.cursor);
                }
                KeyCode::Delete if form.cursor < chars.len() => {
                    chars.remove(form.cursor);
                }
                KeyCode::Left => form.cursor = form.cursor.saturating_sub(1),
                KeyCode::Right => form.cursor = (form.cursor + 1).min(chars.len()),
                KeyCode::Home => form.cursor = 0,
                KeyCode::End => form.cursor = chars.len(),
                _ => {}
            }
            form.text = chars.into_iter().collect();
        }
        _ => {}
    }
    true
}

fn draw_merge(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let Some(form) = &ui.tasks.merge else {
        return;
    };
    ui.tasks.hits.clear();
    ui.transcript_size = (0, 0);
    ui.selectable_lines.clear();
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title("合并任务 · 选择主题目标");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let parts = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new(format!("已选 {} 项", form.ids.len())),
        parts[0],
    );
    let start = form
        .choice
        .min(form.ids.len().saturating_sub(1))
        .saturating_sub(parts[1].height.saturating_sub(1) as usize);
    let mut lines = Vec::new();
    for (index, id) in form
        .ids
        .iter()
        .enumerate()
        .skip(start)
        .take(parts[1].height as usize)
    {
        let title = ui
            .tasks
            .records
            .iter()
            .find(|task| &task.id == id)
            .map_or("来源任务已失效", |task| merge_goal(task));
        lines.push(Line::styled(
            format!(
                "{} #{} {}",
                if form.choice == index { "›" } else { " " },
                index + 1,
                first_line(title)
            ),
            row_style(&ui.palette, form.choice == index, ""),
        ));
        ui.tasks.hits.push((
            Rect::new(
                parts[1].x,
                parts[1].y + lines.len() as u16 - 1,
                parts[1].width,
                1,
            ),
            Action::MergeGoal(index),
        ));
    }

    frame.render_widget(Paragraph::new(lines), parts[1]);
    let custom = form.choice == form.ids.len();
    let prefix = if custom {
        "› 新目标："
    } else {
        "  新目标："
    };
    let line = format!("{prefix}{}", form.text);
    let cursor = unicode_width::UnicodeWidthStr::width(prefix)
        + unicode_width::UnicodeWidthStr::width(
            &form.text[..super::input::byte_at(&form.text, form.cursor)],
        );
    let scroll = if custom {
        cursor.saturating_sub(parts[2].width.saturating_sub(1) as usize)
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(line).scroll((0, scroll.min(u16::MAX as usize) as u16)),
        parts[2],
    );
    if custom && !parts[2].is_empty() {
        frame.set_cursor_position((parts[2].x + (cursor - scroll) as u16, parts[2].y));
    }
    ui.tasks
        .hits
        .push((parts[2], Action::MergeGoal(form.ids.len())));
    frame.render_widget(Paragraph::new("[提交合并]  [取消]"), parts[3]);
    let submit_width = 8.min(parts[3].width);
    ui.tasks.hits.push((
        Rect {
            width: submit_width,
            ..parts[3]
        },
        Action::MergeSubmit,
    ));
    if parts[3].width > submit_width {
        ui.tasks.hits.push((
            Rect::new(
                parts[3].x + submit_width,
                parts[3].y,
                parts[3].width - submit_width,
                parts[3].height,
            ),
            Action::MergeCancel,
        ));
    }
}

fn task_data_dir() -> PathBuf {
    crate::data_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::cli::data_dir(None))
}

fn assignee_is_missing(task: &Task) -> bool {
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return false;
    }
    task.result
        .contains(crate::dispatch_log::task::MISSING_ASSIGNEE)
        || crate::agent::tools::bot::is_archived_name(&task_data_dir(), &task.runner)
}

fn missing_assignee_label(task: &Task) -> Option<String> {
    assignee_is_missing(task).then(|| crate::dispatch_log::task::MISSING_ASSIGNEE.to_string())
}

fn reassign_candidates(ui: &UiState) -> Vec<String> {
    let mut names = vec![RUMI.to_string()];
    names.extend(super::agents::configured_bots());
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
    ui.tasks.merge = None;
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
    ui.tasks.marked.clear();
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
    ui.tasks.marked.clear();
}

/// 笔记正文里的 AVG 式链接落地：任务 -> 任务卡，笔记 -> 笔记页，网址 -> 浏览器。
/// cmd/session 一类只提示不执行，避免点一下就跑命令。
fn follow_dict_link(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &super::dictionary::DictLink,
) {
    use super::dictionary::LinkKind;
    match &link.kind {
        LinkKind::Url => {
            ui.toast = match super::term_links::open_in_browser(&link.target) {
                Ok(()) => format!("已打开 {}", link.target),
                Err(error) => error,
            };
        }
        LinkKind::Note | LinkKind::Task => follow_note_or_task(ui, net, &link.target),
        LinkKind::Session => ui.toast = format!("AIDE 会话 {}", link.target),
        LinkKind::Cmd => ui.toast = format!("命令未执行：{}", link.target),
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
        ui.tasks.marked.clear();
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
    let note = super::notes::stem(&note).to_string();
    if ui
        .tasks
        .records
        .iter()
        .any(|task| task.id == task_id && super::notes::has_note_link(task, &note))
    {
        return;
    }
    match super::notes::link_note_to_task(&super::notes::link_dir(), task_id, &note) {
        Ok(()) => {
            super::notes::attach_note_link(&mut ui.tasks.records, task_id, &note);
            if let Some(net) = net {
                let _ = net.try_send(ClientMsg::Tasks);
            }
        }
        Err(error) => ui.toast = format!("关联笔记未写入：{error}"),
    }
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
    ui.tasks.events = None;
}

fn pending_task_refs<'a>(ui: &UiState, records: &'a [&Task]) -> Vec<&'a Task> {
    records
        .iter()
        .copied()
        .filter(|task| ui.tasks.matches_pending(task))
        .collect()
}

fn reconcile_ruminations(ui: &mut UiState, records: &[&Task]) {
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

/// 按内容所需高度，入参顺序即左栏渲染顺序：Cron / Tasks / Notes。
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
    reconcile_ruminations(ui, &records);
    let content = inner;
    let (list_column, detail_column) = match ui.tasks.pane_mode {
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
    };
    let detail_column = Rect {
        y: detail_column.y + detail_column.height.min(1),
        height: detail_column.height.saturating_sub(1),
        ..detail_column
    };
    let tasks_empty = pending_task_refs(ui, &records).is_empty();
    let cron_empty = ui.tasks.cron.items.is_empty();
    let notes_empty = ui.tasks.notes.entries.is_empty();
    // 顺序即左栏渲染顺序：Cron / Tasks / Notes。
    let notes_rows = if notes_empty {
        0
    } else {
        // 分类标签占一行，搜索栏激活或有关键字时再占一行，列表至少留一行放空提示。
        let header_rows = 1 + usize::from(ui.tasks.notes.has_search_bar());
        ui.tasks.notes.visible_len().max(1) + header_rows
    };
    let needed = [
        content_section_height(
            cron_empty,
            super::cron::list_row_count(&ui.tasks.cron.items),
        ),
        content_section_height(tasks_empty, ui.tasks.list_rows(&records).len()),
        content_section_height(notes_empty, notes_rows),
    ];
    let sections = if list_column.is_empty() {
        [Rect::default(); 3]
    } else {
        split_left_sections(list_column, needed)
    };
    if !list_column.is_empty() {
        draw_dividers(frame, ui, list_column, &sections);
    }
    let task_section = sections[1];
    let rows = ui.tasks.list_rows(&records);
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
            let marked = ui.tasks.marked.contains(&task.id);
            let mark = if marked {
                "✓ "
            } else if selected {
                "› "
            } else {
                "  "
            };
            let glyph = super::task_view::list_glyph(super::task_view::list_status(task));
            let width = list_area.width.saturating_sub(paint::SCROLLBAR_RESERVE) as usize;
            let mut suffix = Vec::new();
            if background_lane(task) {
                suffix.push("后台".to_string());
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
                first_line(&task.title)
            } else {
                format!("{} · {}", first_line(&task.title), suffix.join(" · "))
            };
            let style = row_style(&ui.palette, selected || marked, &task.status);
            let glyph_style = glyph_style(&ui.palette, &task.status, selected || marked);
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
    if !sections[2].is_empty() {
        let notes_list = draw_section_chrome(
            frame,
            ui,
            sections[2],
            "Notes",
            ui.tasks.focus == ListFocus::Notes,
        );
        super::notes::draw_list(frame, ui, notes_list, ui.tasks.focus == ListFocus::Notes);
    }
    if !sections[0].is_empty() {
        let cron_list = draw_section_chrome(
            frame,
            ui,
            sections[0],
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
                return;
            }
            ListFocus::Cron => {
                super::cron::draw_detail(frame, ui, detail_column);
                return;
            }
            ListFocus::Tasks => {}
        }
    }
    let Some(task) = records
        .iter()
        .find(|task| Some(&task.id) == ui.tasks.selected.as_ref())
    else {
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
        return;
    };
    if ui.tasks.expanded_goal.as_ref() != Some(&task.id) {
        ui.tasks.expanded_goal = None;
    }
    if ui.tasks.expanded_thinking.as_ref() != Some(&task.id) {
        ui.tasks.expanded_thinking = None;
    }
    let updated = crate::dispatch_log::format_ts(task.updated_ms);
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
                    .contains(crate::dispatch_log::task::MISSING_ASSIGNEE)
                    .then(|| task.result.clone())
            })
        });
    let plan = ui
        .tasks
        .plans
        .iter()
        .find(|plan| plan.job_id == task.job_id)
        .map(|plan| plan.items.as_slice());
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
    let steps = super::task_view::steps_or_plan(&task_display, plan);
    let mut detail = super::task_view::detail(&task_display, &steps, live.as_deref(), &updated);
    if let Some(executor) = task_execution_label(ui, task) {
        detail.insert(
            0,
            super::task_view::Detail::Meta(format!("Bot：{executor}")),
        );
    }
    // 后台 lane 的条目用独立会话，不占聊天上下文，这里标出来。
    if background_lane(task) {
        detail.insert(
            0,
            super::task_view::Detail::Meta("会话：后台 lane（独立会话，不写聊天历史）".into()),
        );
    }
    if live.as_deref().map_or(true, |text| {
        !text.contains(crate::dispatch_log::task::MISSING_ASSIGNEE)
    }) {
        if let Some(missing) = missing_assignee_label(task) {
            detail.insert(0, super::task_view::Detail::Meta(missing));
        }
    }
    if !task.cron.is_empty() && !super::cron::is_booking(&task.id) {
        let name = ui
            .tasks
            .cron
            .name_of(&task.cron)
            .unwrap_or(&task.cron)
            .to_string();
        detail.insert(
            detail.len(),
            super::task_view::Detail::Meta(format!("来自定时：{name}")),
        );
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
    let shell = super::detail::Shell::open(frame, detail_column, !controls.is_empty());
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
                            Style::default().fg(ui.palette.mist),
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
                                && crate::dispatch_log::step_summary::is_action(text) =>
                        {
                            active = index;
                        }
                        super::task_view::Detail::Meta(_)
                        | super::task_view::Detail::Body(_)
                        | super::task_view::Detail::Choice(..)
                        | super::task_view::Detail::AnswerInput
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
                    Style::default().fg(ui.palette.mist),
                ));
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
            let mut action = None;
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
                | Detail::Addition { .. } => {
                    unreachable!()
                }
                Detail::Progress(t) => (t, Style::default().fg(ui.palette.summary)),
                Detail::Meta(t) => (t, Style::default().fg(ui.palette.dim)),
                Detail::Choice(index, label) => {
                    let selected = question
                        .and_then(|q| q.options.get(*index))
                        .is_some_and(|option| draft.choice.as_ref() == Some(&option.id));
                    rendered = format!(
                        "{} {}. {label}",
                        if selected { "●" } else { "○" },
                        index + 1
                    );
                    action = Some((Action::AnswerChoice(*index), *index));
                    (&rendered, Style::default())
                }
                Detail::AnswerInput => {
                    let mut text = draft.text.clone();
                    if draft.submission.is_none() {
                        let byte = text
                            .char_indices()
                            .nth(draft.cursor)
                            .map_or(text.len(), |(i, _)| i);
                        text.insert_str(byte, "▏");
                    }
                    rendered = format!("输入：{text}");
                    action = Some((Action::AnswerInput, question.map_or(0, |q| q.options.len())));
                    (&rendered, Style::default())
                }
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
                    Detail::Choice(..) | Detail::AnswerInput | Detail::AnswerSubmit => {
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
                    && matches!(line, Detail::Meta(t) if crate::dispatch_log::step_summary::is_action(t)))
            {
                text = crate::dispatch_log::step_summary::elide(&text, width);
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
                Detail::Choice(..) | Detail::AnswerInput | Detail::AnswerSubmit if in_steps => {
                    dot_column + 2
                }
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
    // 头部规范：标题（含状态）→ meta（来源 · 更新时间 · id）→ 字段区。
    title_lines.insert(
        title_lines.len().min(1),
        Line::from(Span::styled(
            format!("{} · 更新 {updated} · {}", task.from, task.id),
            Style::default().fg(ui.palette.dim),
        )),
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
}

/// 详情正文的行内可点链接：只扫 `limit` 之前的正文行（底部「相关笔记」整行另有命中），
/// 按与 `Shell::paint` 相同的折行口径预先算出每一行的折行序号与列区间，
/// 回传 (正文行号, 折行序号, 列, 宽, 链接) 供点击命中换算。
fn inline_link_hits(
    ui: &UiState,
    lines: &[Line<'static>],
    limit: usize,
    width: usize,
) -> Vec<(usize, usize, u16, u16, super::dictionary::DictLink)> {
    let mut hits = Vec::new();
    if !ui.note_links || width == 0 {
        return hits;
    }
    for (index, line) in lines.iter().take(limit).enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut links: Vec<Option<super::dictionary::DictLink>> = Vec::new();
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

pub(super) fn thinking_toggle_label(ui: &UiState) -> Option<&'static str> {
    if !ui.tasks.thinking_toggle {
        return None;
    }
    Some(
        if ui.tasks.expanded_thinking.as_ref() == ui.tasks.selected.as_ref() {
            "收起推理"
        } else {
            "展开推理"
        },
    )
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
    if ui.tasks.selected_task().is_some_and(|task| {
        !crate::dispatch_log::control::same_requester_identity(&task.from, &ui.name)
    }) {
        ui.toast = "只能由原任务提出人回答".into();
        return;
    }
    ui.tasks.answers.entry(key.clone()).or_default();
    ui.tasks.answer_focus = Some((key.0, key.1, index));
}

fn choose_answer(ui: &mut UiState, index: usize) {
    let Some(key) = answer_key(ui) else { return };
    if ui.tasks.selected_task().is_some_and(|task| {
        !crate::dispatch_log::control::same_requester_identity(&task.from, &ui.name)
    }) {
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
    if !crate::dispatch_log::control::same_requester_identity(&task.from, &ui.name) {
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

/// 确认区有独立键盘焦点和草稿，不复用聊天输入。
pub(super) fn answer_key_event(
    ui: &mut UiState,
    key: KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    if ui.tasks.answer_focus.is_none() {
        if key.code == KeyCode::Char('i')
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
            format!("已发送{}请求", crate::dispatch_log::control::verb(action))
        }
        _ => "任务操作没发出去，请检查连接".into(),
    };
}

/// 选中的任务 (id, status)；否则给提示。
fn selected_task_control(ui: &mut UiState) -> Option<(String, String)> {
    let Some(task) = ui.tasks.selected_task() else {
        ui.toast = "先选中任务".into();
        return None;
    };
    if super::cron::is_booking(&task.id) {
        ui.toast = "预约行只读，Enter 查看定时".into();
        return None;
    }
    Some((task.id.clone(), task.status.clone()))
}

/// 空格：暂停/继续切换。
pub(super) fn toggle_key(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    if ui
        .tasks
        .selected_task()
        .filter(|task| task.status != "cancelled")
        .and_then(|task| task.confirmation.as_ref())
        .is_some_and(|confirmation| confirmation.answer.is_none())
    {
        ui.toast = "请先回答步骤中的待决策（i 编辑）".into();
        return;
    }
    let Some((id, status)) = selected_task_control(ui) else {
        return;
    };
    match super::task_view::toggle_action(&status) {
        Ok(action) => send_control(ui, net, id, action),
        Err(reason) => ui.toast = reason.into(),
    }
}
pub(super) fn continue_key(ui: &mut UiState) {
    if !ui.input.is_empty() || !ui.images.is_empty() {
        ui.toast = "先发送或清空草稿".into();
        return;
    }
    let Some(task) = ui.tasks.selected_task() else {
        ui.toast = "先选中任务".into();
        return;
    };
    let task_id = task.id.clone();
    ui.manual_continue_task_id = Some(task_id.clone());
    ui.input = "继续".into();
    ui.cursor = ui.input.chars().count();
    set_page(ui, Page::Current);
    ui.toast =
        format!("追问任务 {task_id}：改写这句话后回车，只发给这个任务；在跑会插入当前这一轮");
}

/// d：第一次提示，第二次删除。运行中/排队中不删；要先发给 hub，发不出去就不删。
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
    if let Err(reason) = crate::dispatch_log::control::check(TaskAction::Delete, &status, false) {
        ui.toast = reason.into();
        return;
    }
    let msg = ClientMsg::TaskControl {
        id: id.clone(),
        action: TaskAction::Delete,
        text: None,
        from: None,
    };
    if !net.is_some_and(|net| net.try_send(msg).is_ok()) {
        ui.toast = "还没连上，没删".into();
        return;
    }
    ui.tasks.optimistic_deleted.insert(
        id.clone(),
        rumi_core::protocol::now_ms().saturating_add(OPTIMISTIC_DELETE_HOLD_MS),
    );
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
        .filter(|task| ui.tasks.matches_pending(task))
        .collect();
    let next = records
        .iter()
        .position(|task| task.id == id)
        .and_then(|index| {
            index
                .checked_sub(1)
                .and_then(|previous| records.get(previous))
                .or_else(|| records.get(index + 1))
        })
        .map(|task| task.id.clone());
    // 乐观移除；hub 拒绝时会回 Err 并重推列表。
    ui.tasks.records.retain(|task| task.id != id);
    ui.tasks.selected = next;
    ui.tasks.detail_scroll = 0;
    ui.tasks.expanded_goal = None;
    ui.tasks.goal_toggle = false;
    ui.tasks.expanded_thinking = None;
    ui.tasks.thinking_toggle = false;
    ui.toast = "已删除任务".into();
}

/// Ruminations 中任务段 Enter：预约行或定时来源的任务 → 跳到定时段。返回 true = 已处理。
pub(super) fn enter_key(ui: &mut UiState) -> bool {
    if let Some(open) = ui
        .tasks
        .selected_task()
        .and_then(|task| task.external_links.first())
        .map(|link| link.open.clone())
    {
        if let Err(error) = super::term_links::open_task_external(ui, &open) {
            ui.toast = error;
        }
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
    let Some(open) = ui
        .tasks
        .selected_task()
        .and_then(|task| task.external_links.first())
        .map(|link| link.open.clone())
    else {
        ui.toast = "任务没有外部链接".into();
        return;
    };
    if let Err(error) = super::term_links::open_task_external(ui, &open) {
        ui.toast = error;
    }
}

/// 跳到 Ruminations 的任务段并选中任务（定时详情 Enter）。
pub(super) fn open_task(ui: &mut UiState, id: &str) {
    set_page(ui, Page::Tasks);
    ui.tasks.pending_filter = super::task_view::Filter::Active;
    ui.tasks.focus = ListFocus::Tasks;
    ui.tasks.selected = Some(id.to_string());
    if !ui.tasks.records.iter().any(|task| task.id == id) {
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
    toggle_events_at(ui, &task_data_dir(), &id);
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
    let Some(record) = crate::dispatch_log::task::projected(data, id) else {
        return Vec::new();
    };
    if record.events_archived == 0 {
        return record.events;
    }
    let mut all = crate::dispatch_log::task::archived_events(data, id);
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
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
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

pub(super) fn click_modified(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
    modifiers: KeyModifiers,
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
    if ui.tasks.merge.is_some() {
        let action = ui
            .tasks
            .hits
            .iter()
            .find(|(rect, _)| rect.contains((x, y).into()))
            .map(|(_, action)| action.clone());
        match action {
            Some(Action::MergeGoal(index)) => {
                if let Some(form) = &mut ui.tasks.merge {
                    form.choice = index;
                }
            }
            Some(Action::MergeSubmit) => submit_merge(ui, net),
            Some(Action::MergeCancel) => ui.tasks.merge = None,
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
        Some(Action::Select(id)) => {
            if modifiers.intersects(KeyModifiers::SUPER | KeyModifiers::CONTROL) {
                if super::cron::is_booking(&id) {
                    ui.toast = "预约行只读，不能合并".into();
                    return true;
                }
                if ui.tasks.marked.is_empty() {
                    if let Some(selected) = ui
                        .tasks
                        .selected_task()
                        .filter(|task| task.id != id && !super::cron::is_booking(&task.id))
                        .map(|task| task.id.clone())
                    {
                        ui.tasks.marked.push(selected);
                    }
                }
                if ui.tasks.marked.contains(&id) {
                    ui.tasks.marked.retain(|marked| marked != &id);
                } else {
                    ui.tasks.marked.push(id.clone());
                }
                ui.toast = format!(
                    "已选 {} 项；Cmd+G 续派新增要求，Esc 清空",
                    ui.tasks.marked.len()
                );
            } else {
                ui.tasks.marked.clear();
            }
            select_task_row(ui, id);
        }
        Some(Action::JumpNote(name)) => select_note(ui, &name),
        Some(Action::JumpTask(id)) => {
            ui.tasks.marked.clear();
            select_task_row(ui, id);
        }
        Some(Action::JumpCron(id)) => select_cron(ui, &id),
        Some(Action::DictLink(link)) => follow_dict_link(ui, net, &link),
        Some(Action::NoteAnswer(target)) => {
            super::term_links::activate(ui, net, target);
        }
        Some(Action::CronToggle) => super::cron::toggle_key(ui, net),
        Some(Action::CronRunTask) => super::cron::open_latest_task(ui),
        Some(Action::ToggleGoal) => toggle_goal(ui),
        Some(Action::ToggleThinking) => toggle_thinking(ui),
        Some(Action::BeginReassign) => begin_reassign(ui),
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
        Some(Action::ExternalLink(open)) => {
            if let Err(error) = super::term_links::open_task_external(ui, &open) {
                ui.toast = error;
            }
        }
        Some(Action::MergeGoal(_) | Action::MergeSubmit | Action::MergeCancel) => {}
        Some(Action::AnswerOpen) => focus_answer(ui, 0),
        Some(Action::ReassignPick(_) | Action::ReassignSubmit | Action::ReassignCancel) => {}
        None => return ui.tasks.page == Page::Tasks && ui.tasks.page_area.contains((x, y).into()),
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
    if ui.tasks.merge.is_some() {
        let code = match kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            _ => return true,
        };
        merge_key(ui, KeyEvent::new(code, KeyModifiers::NONE), None);
        return true;
    }
    if !ui.tasks.page_area.contains((x, y).into()) {
        return true;
    }
    if ui.tasks.pending_bar.contains((x, y).into()) {
        let shown = ui.tasks.shown();
        let records: Vec<_> = shown
            .iter()
            .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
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
    super::notes::refresh(&mut ui.tasks.notes);
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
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
        !task_ids.is_empty(),
        !note_names.is_empty(),
        !cron_ids.is_empty(),
    ];
    let focus_index = match ui.tasks.focus {
        ListFocus::Tasks => 0,
        ListFocus::Notes => 1,
        ListFocus::Cron => 2,
    };
    let ids = [
        task_ids.as_slice(),
        note_names.as_slice(),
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
    let order = [ListFocus::Tasks, ListFocus::Notes, ListFocus::Cron];
    let start = match from {
        ListFocus::Tasks => 0,
        ListFocus::Notes => 1,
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
    } else if ui.tasks.focus == ListFocus::Cron {
        (
            &mut ui.tasks.cron.detail_scroll,
            ui.tasks.cron.detail_max,
            (ui.tasks.cron.detail.height.saturating_sub(2) as usize).max(1),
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
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn external_command_label_click_opens_and_secondary_control_copies() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let command = "rumi task show fictional-job";
        for mode in [PaneMode::ListOnly, PaneMode::DetailOnly, PaneMode::Split] {
            let mut ui = super::super::tests::sample();
            // 已结束任务不再进列表，用未结束状态验证列表渲染。
            let mut card = task("fictional-command", "paused");
            card.external_links
                .push(rumi_core::protocol::TaskExternalLink {
                    kind: "llm".into(),
                    label: "Fictional command".into(),
                    r#ref: "fictional-session".into(),
                    open: command.into(),
                });
            ui.tasks.records = vec![card];
            ui.tasks.page = Page::Tasks;
            ui.tasks.pane_mode = mode;
            let mut terminal = Terminal::new(TestBackend::new(400, 60)).unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, &mut ui, frame.area());
                })
                .unwrap();
            assert!(screen_links(&ui, terminal.backend().buffer().area).is_empty());
            let labels: Vec<_> = ui
                .tasks
                .hits
                .iter()
                .filter_map(|(rect, action)| {
                    matches!(action, Action::ExternalLink(_)).then_some(*rect)
                })
                .collect();
            assert_eq!(
                labels.len(),
                if mode == PaneMode::DetailOnly { 0 } else { 1 }
            );
            for rect in labels {
                let buffer = terminal.backend().buffer();
                let text = (rect.x..rect.right())
                    .map(|x| buffer[(x, rect.y)].symbol())
                    .collect::<String>();
                assert_eq!(text, "Fictional command");
                for x in rect.x..rect.right() {
                    assert_eq!(buffer[(x, rect.y)].fg, ui.palette.mention);
                    assert!(buffer[(x, rect.y)].modifier.contains(Modifier::UNDERLINED));
                }
                assert!(!buffer[(rect.x - 1, rect.y)]
                    .modifier
                    .contains(Modifier::UNDERLINED));
                assert!(!buffer[(rect.right(), rect.y)]
                    .modifier
                    .contains(Modifier::UNDERLINED));
                let mut hist = super::super::input::InputHist::default();
                let events = super::super::term_links::tests::with_mock_external_ops(|| {
                    for kind in [
                        MouseEventKind::Down(crossterm::event::MouseButton::Left),
                        MouseEventKind::Up(crossterm::event::MouseButton::Left),
                    ] {
                        super::super::input::handle_key(
                            &mut ui,
                            Event::Mouse(crossterm::event::MouseEvent {
                                kind,
                                column: rect.x,
                                row: rect.y,
                                modifiers: KeyModifiers::NONE,
                            }),
                            &mut hist,
                            None,
                            &mut None,
                        );
                    }
                });
                assert_eq!(events, vec![format!("terminal:{command}")]);
                let events = super::super::term_links::tests::with_mock_external_ops(|| {
                    click_modified(&mut ui, None, rect.x - 1, rect.y, KeyModifiers::NONE);
                    click_modified(&mut ui, None, rect.right(), rect.y, KeyModifiers::NONE);
                });
                assert!(events.is_empty());
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires an isolated macOS terminal and a real mouse click"]
    fn external_command_real_macos_click() {
        use std::time::{Duration, Instant};
        let evidence = std::path::PathBuf::from(
            std::env::var_os("RUMI_LINK_CLICK_EVIDENCE").expect("set RUMI_LINK_CLICK_EVIDENCE"),
        );
        let marker = evidence.with_extension("executed");
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-gui-command", "done");
        card.title = "Fictional click verification".into();
        card.external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "llm".into(),
                label: "Fictional command".into(),
                r#ref: "fictional-session".into(),
                open: format!(
                    "printf 'fictional-command-executed\\n' > '{}'",
                    marker.display()
                ),
            });
        ui.tasks.records = vec![card];
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = super::super::terminal::RawTerm::enter().unwrap();
        let mut hist = super::super::input::InputHist::default();
        let mut mouse_up = None;
        let deadline = Instant::now() + Duration::from_secs(120);
        while Instant::now() < deadline {
            terminal.draw(&mut ui).unwrap();
            let rects: Vec<_> = ui
                .tasks
                .hits
                .iter()
                .filter_map(|(rect, action)| {
                    matches!(action, Action::ExternalLink(_)).then_some([
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                    ])
                })
                .collect();
            let size = terminal.terminal.size().unwrap();
            std::fs::write(
                &evidence,
                serde_json::to_vec(&serde_json::json!({
                    "term_program": std::env::var("TERM_PROGRAM").unwrap_or_default(),
                    "label_rects": rects,
                    "size": [size.width, size.height],
                    "mouse_up": mouse_up,
                    "toast": ui.toast,
                }))
                .unwrap(),
            )
            .unwrap();
            if ui.toast == "已在新终端窗口打开" {
                assert!(mouse_up.is_some(), "must open through a real mouse event");
                let marker_deadline = Instant::now() + Duration::from_secs(5);
                while !marker.exists() && Instant::now() < marker_deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(
                    std::fs::read_to_string(&marker).unwrap(),
                    "fictional-command-executed\n"
                );
                return;
            }
            if crossterm::event::poll(Duration::from_millis(200)).unwrap() {
                let event = crossterm::event::read().unwrap();
                if let Event::Mouse(mouse) = event {
                    if mouse.kind == MouseEventKind::Up(crossterm::event::MouseButton::Left) {
                        mouse_up = Some([mouse.column, mouse.row]);
                    }
                }
                assert!(
                    !super::super::input::handle_key(&mut ui, event, &mut hist, None, &mut None,),
                    "click verification cancelled"
                );
            }
        }
        panic!("no successful command click: {}", ui.toast);
    }

    #[test]
    fn background_lane_rows_are_tagged_in_task_list() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut cron = task("fictional-cron", "running");
        cron.title = "定时跟进".into();
        cron.source = "cron".into();
        let mut chat = task("fictional-chat", "running");
        chat.title = "随口一问".into();
        chat.source = "chat".into();
        ui.tasks.records = vec![cron, chat];
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::ListOnly;
        let mut terminal = Terminal::new(TestBackend::new(220, 30)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut tagged = 0;
        let mut plain = 0;
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .replace(' ', "");
            if row.contains("定时跟进") {
                assert!(row.contains("后台"), "后台条目要标出来：{row}");
                tagged += 1;
            }
            if row.contains("随口一问") {
                assert!(!row.contains("后台"), "交互 lane 不该标后台：{row}");
                plain += 1;
            }
        }
        assert_eq!((tagged, plain), (1, 1));
    }

    #[test]
    fn external_links_render_native_targets_only_on_label_cells() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let url = "https://fictional.example/project/pull/12";
        for (mode, width, height) in [
            (PaneMode::ListOnly, 220, 30),
            (PaneMode::DetailOnly, 120, 60),
            (PaneMode::Split, 400, 60),
        ] {
            let mut ui = super::super::tests::sample();
            // 已结束任务不再进列表，用未结束状态验证列表渲染。
            let mut card = task("fictional-link", "paused");
            card.title = "fictional".into();
            card.external_links
                .push(rumi_core::protocol::TaskExternalLink {
                    kind: "pr".into(),
                    label: "PR #12".into(),
                    r#ref: "12".into(),
                    open: url.into(),
                });
            ui.tasks.records = vec![card];
            ui.tasks.page = Page::Tasks;
            ui.tasks.pane_mode = mode;
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, &mut ui, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let links = super::super::term_links::screen_links(&ui, buffer.area);
            assert_eq!(
                links.len(),
                if mode == PaneMode::DetailOnly { 0 } else { 1 }
            );
            for (rect, uri) in &links {
                assert_eq!(uri, url);
                let text = (rect.x..rect.right())
                    .map(|x| buffer[(x, rect.y)].symbol())
                    .collect::<String>();
                assert_eq!(text, "PR #12");
                for x in rect.x..rect.right() {
                    assert!(buffer[(x, rect.y)].modifier.contains(Modifier::UNDERLINED));
                }
                for x in rect.x.saturating_sub(2)..rect.x {
                    assert!(!buffer[(x, rect.y)].modifier.contains(Modifier::UNDERLINED));
                }
                assert!(!buffer[(rect.right(), rect.y)]
                    .modifier
                    .contains(Modifier::UNDERLINED));
            }
            if mode != PaneMode::DetailOnly {
                let output = super::super::terminal::test_link_output(buffer, &links);
                let osc8 = format!("\x1b]8;;{url}\x1b\\");
                assert!(output.contains(&osc8));
                assert!(output.contains("PR #12"));
                assert!(!output.replace(&osc8, "").contains(url));
            }

            // A redraw with no links must remove stale screen marks.
            ui.tasks.records[0].external_links.clear();
            terminal
                .draw(|frame| {
                    layout(frame, &mut ui, frame.area());
                })
                .unwrap();
            assert!(
                super::super::term_links::screen_links(&ui, terminal.backend().buffer().area)
                    .is_empty()
            );
        }
    }

    #[test]
    fn detail_body_links_note_names_and_task_ids_inline() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        ui.note_links = true;
        ui.dictionary.set_note_names(&["P-收市落库缺口"]);
        let mut card = task("fictional-inline", "running");
        card.result = "已修 P-收市落库缺口，卡号 1a23fc527d1-5b3。".into();
        ui.tasks.records = vec![card];
        ui.tasks.selected = Some("fictional-inline".into());
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let hits: Vec<(Rect, super::super::dictionary::DictLink)> = ui
            .tasks
            .hits
            .iter()
            .filter_map(|(rect, action)| match action {
                Action::DictLink(link) => Some((*rect, link.clone())),
                _ => None,
            })
            .collect();
        let note = hits
            .iter()
            .find(|(_, link)| link.target == "P-收市落库缺口")
            .expect("笔记全名可点");
        assert_eq!(note.1.kind, super::super::dictionary::LinkKind::Note);
        let id = hits
            .iter()
            .find(|(_, link)| link.target == "1a23fc527d1-5b3")
            .expect("任务号可点");
        assert_eq!(id.1.kind, super::super::dictionary::LinkKind::Task);
        let buffer = terminal.backend().buffer();
        for (rect, link) in [note, id] {
            let text: String = (rect.x..rect.right())
                .map(|x| buffer[(x, rect.y)].symbol())
                .collect::<String>()
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            assert_eq!(text, link.target, "命中矩形对着该片段");
        }
        // 关掉开关：同一个卡一个行内链接都不挂。
        ui.note_links = false;
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        assert!(!ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| matches!(action, Action::DictLink(_))));
    }

    #[test]
    fn detail_pane_does_not_render_external_links() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-detail", "done");
        card.external_links = vec![
            rumi_core::protocol::TaskExternalLink {
                kind: "pr".into(),
                label: "PR #12".into(),
                r#ref: "12".into(),
                open: "https://fictional.example/12".into(),
            },
            rumi_core::protocol::TaskExternalLink {
                kind: "llm".into(),
                label: "LLM 续看".into(),
                r#ref: "fictional-session".into(),
                open: "rumi task show fictional-detail".into(),
            },
        ];
        ui.tasks.records = vec![card];
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert!(screen_links(&ui, buffer.area).is_empty());
        assert!(!ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| matches!(action, Action::ExternalLink(_))));
        let rendered: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        assert!(!rendered.contains("外部链接"));
        assert!(!rendered.contains("LLM 续看"));
    }

    #[test]
    fn step_connectors_highlight_only_for_running_step() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-connectors", "running");
        card.steps = vec![
            rumi_core::protocol::TaskStep {
                n: 1,
                title: "检索代码 foo".into(),
                status: StepStatus::Done,
                summary: "完成（12ms）\n命中 2 处".into(),
                ..Default::default()
            },
            rumi_core::protocol::TaskStep {
                n: 2,
                title: "执行命令".into(),
                status: StepStatus::Failed,
                summary: "失败（15ms）".into(),
                ..Default::default()
            },
            rumi_core::protocol::TaskStep {
                n: 3,
                title: "正在整理结果".into(),
                status: StepStatus::Running,
                summary: "汇总输出".into(),
                ..Default::default()
            },
            rumi_core::protocol::TaskStep {
                n: 4,
                title: "后续核对".into(),
                status: StepStatus::Pending,
                ..Default::default()
            },
        ];
        ui.tasks.records = vec![card];
        ui.tasks.selected = Some("fictional-connectors".into());
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut checked = 0;
        for y in 0..buffer.area.height {
            let row: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .replace(' ', "");
            let Some(x) = (0..buffer.area.width)
                .find(|&x| matches!(buffer[(x, y)].symbol(), "├" | "└" | "│"))
            else {
                continue;
            };
            let fg = buffer[(x, y)].fg;
            if row.contains("正在整理结果") || row.contains("汇总输出") {
                assert_eq!(
                    fg, ui.palette.accent,
                    "running connector should highlight: {row}"
                );
                checked += 1;
            } else if row.contains("检索代码")
                || row.contains("命中2处")
                || row.contains("执行命令")
                || row.contains("后续核对")
            {
                assert_eq!(
                    fg, ui.palette.dim,
                    "non-running connector must stay dim: {row}"
                );
                checked += 1;
            }
        }
        assert!(
            checked >= 5,
            "expected step rows to be checked, got {checked}"
        );
    }

    #[test]
    fn running_step_thinking_shows_full_body() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-thinking-live", "running");
        card.steps = vec![TaskStep {
            n: 1,
            title: "第 1 轮推理 → 检索代码".into(),
            status: StepStatus::Running,
            summary: "line1-alpha\nline2-beta\nline3-gamma\nline4-delta\nline5-epsilon".into(),
            ..Default::default()
        }];
        ui.tasks.records = vec![card.clone()];
        ui.tasks.selected = Some("fictional-thinking-live".into());
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let render_text = |terminal: &mut Terminal<TestBackend>, ui: &mut UiState| -> String {
            terminal.clear().unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, ui, frame.area());
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 运行中的第 N 轮推理：全文展开，不给折叠提示。
        let running = render_text(&mut terminal, &mut ui);
        for line in ["line1-alpha", "line2-beta", "line3-gamma", "line4-delta"] {
            assert!(running.contains(line), "{running}");
        }
        assert!(running.contains("line5-epsilon"), "{running}");
        assert!(!running.replace(' ', "").contains("已折叠"), "{running}");
        assert_eq!(thinking_toggle_label(&ui), None);

        // 同一轮跑完变 Done 后回到折叠 2 行。
        let mut done_card = card;
        done_card.steps[0].status = StepStatus::Done;
        ui.tasks.records = vec![done_card];
        let done = render_text(&mut terminal, &mut ui);
        assert!(done.contains("line2-beta"), "{done}");
        assert!(!done.contains("line3-gamma"), "{done}");
        // 折叠不在正文留提示，底部也不再排按钮：展开入口只有 t（状态栏提示）。
        assert!(!done.replace(' ', "").contains("已折叠"), "{done}");
        assert!(!done.replace(' ', "").contains("展开推理"), "{done}");
    }

    #[test]
    fn events_pane_shows_local_task_events() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let data = crate::test_util::scratch();
        let mut record = crate::dispatch_log::task::TaskRecord {
            id: "fictional-events".into(),
            title: "虚构事件任务".into(),
            ..Default::default()
        };
        record.events = vec![
            TaskStep {
                n: 1,
                title: "第 1 轮推理 → 读文件".into(),
                status: StepStatus::Done,
                summary: "alpha-line\nbeta-line".into(),
                ..Default::default()
            },
            TaskStep {
                n: 2,
                title: "第 2 轮推理 → 改代码".into(),
                status: StepStatus::Running,
                summary: "gamma-line\ndelta-line".into(),
                ..Default::default()
            },
        ];
        crate::dispatch_log::task::save(&data, &record).unwrap();

        let mut ui = super::super::tests::sample();
        ui.tasks.records = vec![task("fictional-events", "running")];
        ui.tasks.selected = Some("fictional-events".into());
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let render_text = |terminal: &mut Terminal<TestBackend>, ui: &mut UiState| -> String {
            terminal.clear().unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, ui, frame.area());
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        toggle_events_at(&mut ui, &data, "fictional-events");
        let opened = render_text(&mut terminal, &mut ui);
        let flat = opened.replace(' ', "");
        assert!(flat.contains("事件·2条"), "{opened}");
        assert!(flat.contains("第1轮推理"), "{opened}");
        assert!(flat.contains("第2轮推理"), "{opened}");
        // 摘要第 2 行也在：只读列表不折叠。
        assert!(flat.contains("beta-line"), "{opened}");
        assert!(flat.contains("delta-line"), "{opened}");

        toggle_events_at(&mut ui, &data, "fictional-events");
        let closed = render_text(&mut terminal, &mut ui);
        let flat = closed.replace(' ', "");
        assert!(!flat.contains("事件·2条"), "{closed}");
        assert!(!flat.contains("beta-line"), "{closed}");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn thinking_step_folds_by_default_and_expands_on_toggle() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-thinking", "running");
        card.steps = vec![rumi_core::protocol::TaskStep {
            n: 1,
            title: "第 1 轮推理 → 检索代码".into(),
            status: StepStatus::Done,
            summary: "line1-alpha\nline2-beta\nline3-gamma\nline4-delta\nline5-epsilon".into(),
            ..Default::default()
        }];
        ui.tasks.records = vec![card];
        ui.tasks.selected = Some("fictional-thinking".into());
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let render_text = |terminal: &mut Terminal<TestBackend>, ui: &mut UiState| -> String {
            terminal.clear().unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, ui, frame.area());
                })
                .unwrap();
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let folded = render_text(&mut terminal, &mut ui);
        assert!(folded.contains("line1-alpha"), "{folded}");
        assert!(folded.contains("line2-beta"), "{folded}");
        assert!(!folded.contains("line3-gamma"), "{folded}");
        // 折叠不在正文留提示，底部也不再排按钮：展开入口只有 t（状态栏提示）。
        assert!(!folded.replace(' ', "").contains("已折叠"), "{folded}");
        assert!(!folded.replace(' ', "").contains("展开推理"), "{folded}");
        // 底部状态栏由 status.rs 画，本用例只画任务页：直接问标签，别在正文里找。
        assert_eq!(thinking_toggle_label(&ui), Some("展开推理"));
        assert!(ui.tasks.thinking_toggle);

        toggle_thinking(&mut ui);
        let expanded = render_text(&mut terminal, &mut ui);
        assert!(expanded.contains("line1-alpha"), "{expanded}");
        assert!(expanded.contains("line5-epsilon"), "{expanded}");
        assert!(!expanded.replace(' ', "").contains("已折叠"), "{expanded}");
        assert_eq!(thinking_toggle_label(&ui), Some("收起推理"));

        toggle_thinking(&mut ui);
        let refolded = render_text(&mut terminal, &mut ui);
        assert!(!refolded.contains("line5-epsilon"), "{refolded}");
        assert!(!refolded.replace(' ', "").contains("已折叠"), "{refolded}");
        assert!(
            !refolded.replace(' ', "").contains("展开推理"),
            "{refolded}"
        );
    }

    #[test]
    fn manual_continue_tui_entry_opens_editable_same_card_draft() {
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-continue-card", "done");
        card.external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "llm".into(),
                r#ref: "fictional-session".into(),
                open: "llm --resume fictional-session".into(),
                label: "fictional session".into(),
            });
        ui.tasks.records = vec![card];
        ui.tasks.selected = Some("fictional-continue-card".into());
        ui.tasks.page = Page::Tasks;
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            None,
        );
        assert!(ui.tasks.page == Page::Current);
        assert_eq!(ui.input, "继续");
        assert_eq!(
            ui.manual_continue_task_id.as_deref(),
            Some("fictional-continue-card")
        );
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            None,
        );
        assert!(ui.input.ends_with("续c"));
    }

    fn merge_press(ui: &mut UiState, key: KeyEvent, tx: Option<&mpsc::Sender<ClientMsg>>) {
        super::super::input::handle_key(
            ui,
            Event::Key(key),
            &mut super::super::input::InputHist::default(),
            tx,
            &mut None,
        );
    }

    #[test]
    fn list_hides_finished_tasks_and_their_group_header() {
        let mut state = State::default();
        let records = vec![
            task("fictional-done", "done"),
            task("fictional-cancelled", "cancelled"),
            task("fictional-blocked", "blocked"),
            task("fictional-paused", "paused"),
        ];
        let refs: Vec<&Task> = records.iter().collect();
        let rows = state.list_rows(&refs);
        let ids: Vec<&str> = rows
            .iter()
            .filter_map(|row| match row {
                ListRow::Task(index) => Some(records[*index].id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["fictional-blocked", "fictional-paused"]);
        assert!(!rows
            .iter()
            .any(|row| matches!(row, ListRow::Header("已结束"))));
        assert!(state.matches_pending(&records[2]));
        assert!(!state.matches_pending(&records[0]));
        // 已结束筛选才取得到完成、取消：与活跃是一对互斥档位。
        state.pending_filter = super::super::task_view::Filter::Ended;
        let ended_ids: Vec<&str> = records
            .iter()
            .filter(|task| state.matches_pending(task))
            .map(|task| task.id.as_str())
            .collect();
        assert_eq!(ended_ids, vec!["fictional-done", "fictional-cancelled"]);
        // 标签只在有已结束任务时出现，活跃恒在首位。
        assert_eq!(
            state.pending_filters(&refs),
            vec![
                super::super::task_view::Filter::Active,
                super::super::task_view::Filter::Ended
            ]
        );
        state.pending_filter = super::super::task_view::Filter::Active;
    }

    #[test]
    fn recently_deleted_tab_appears_only_when_something_was_deleted() {
        use super::super::task_view::Filter;
        let mut state = State::default();
        assert_eq!(state.pending_filters(&[]), vec![Filter::Active]);
        state.set_deleted(vec![task("fictional-deleted", "paused")]);
        assert_eq!(
            state.pending_filters(&[]),
            vec![Filter::Active, Filter::Deleted]
        );
        // 默认仍停在活跃：最近删除要自己翻过去才看得到。
        assert_eq!(state.pending_filter, Filter::Active);
        assert!(!state.matches_pending(&task("fictional-deleted", "paused")));
    }

    #[test]
    fn recently_deleted_rows_are_unlisted_by_status() {
        use super::super::task_view::Filter;
        let mut state = State::default();
        let mut newer = task("fictional-deleted-new", "done");
        newer.updated_ms = 20;
        let older = task("fictional-deleted-old", "paused");
        state.set_deleted(vec![older, newer]);
        state.pending_filter = Filter::Deleted;

        let shown = state.shown();
        assert_eq!(shown[0].id, "fictional-deleted-new", "删除时间新的在前");
        assert!(state.matches_pending(&shown[0]));
        assert!(!state.matches_pending(&task("fictional-live", "running")));

        let refs: Vec<&Task> = shown.iter().collect();
        let rows = state.list_rows(&refs);
        assert_eq!(rows[0], ListRow::Header(RECENTLY_DELETED));
        assert_eq!(rows.len(), 3, "一个组标题 + 两张卡，不按状态再分组");
    }

    fn task(id: &str, status: &str) -> Task {
        Task {
            id: id.into(),
            job_id: id.into(),
            jobs: Vec::new(),
            scope: Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: Some(410),
            title: format!("goal-{id}"),
            status: status.into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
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
        }
    }
}

#[test]
fn manual_continue_tui_command_preserves_input_and_task_id() {
    let mut ui = crate::client::tui::tests::sample();
    ui.manual_continue_task_id = Some("fictional-card".into());
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    let mut inflight = None;
    assert!(!super::commands::handle_cmd(
        &mut ui,
        "fictional multi word input",
        Some(&tx),
        &mut inflight
    ));
    let message = rx.try_recv().unwrap();
    assert!(
        matches!(message, ClientMsg::TaskEvent { job_id, action, result, .. }
        if job_id == "fictional-card" && action == crate::task_ops::CONTINUE_ACTION
        && result == "fictional multi word input")
    );
    assert!(ui.manual_continue_task_id.is_none());
}

#[cfg(test)]
mod ruminations_tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use rumi_core::protocol::CronItem;

    fn fictional_cron() -> CronItem {
        CronItem {
            id: "fictional-cron".into(),
            name: "fictional-daily".into(),
            human: "每天 03:00".into(),
            expr: "0 3 * * *".into(),
            tz: "Asia/Shanghai".into(),
            machine: String::new(),
            runner: String::new(),
            owner: "alice".into(),
            enabled: true,
            dry_run: false,
            confirm_first: false,
            next_run: 0,
            fail_streak: 0,
            paused_reason: String::new(),
            goal: "fictional goal".into(),
            steps: Vec::new(),
            acceptance: Vec::new(),
            runs: Vec::new(),
        }
    }

    fn fictional_task() -> Task {
        Task {
            id: "fictional-task".into(),
            job_id: "fictional-task".into(),
            jobs: Vec::new(),
            scope: Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: Some(410),
            title: "goal-fictional-task".into(),
            status: "queued".into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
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
        }
    }

    fn seed(ui: &mut UiState) {
        ui.tasks.records = vec![fictional_task()];
        ui.tasks.cron.items = vec![fictional_cron()];
        ui.tasks.cron.selected = Some("fictional-cron".into());
        ui.tasks.notes.set_entries(vec![super::super::notes::Entry {
            name: "fictional-note.md".into(),
            bytes: 12,
            mtime: 1_700_000_000,
            priority: 0,
        }]);
        ui.tasks.page = Page::Tasks;
        ui.tasks.focus = ListFocus::Tasks;
        ui.tasks.selected = Some("fictional-task".into());
    }

    fn render(ui: &mut UiState) {
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, ui, frame.area());
            })
            .unwrap();
    }

    fn render_rows(ui: &mut UiState) -> Vec<String> {
        render_rows_at(ui, 120, 30)
    }

    fn render_rows_at(ui: &mut UiState, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, ui, frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn col_of(row: &str, needle: &str) -> usize {
        let at = row
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing: {row}"));
        row[..at].chars().count()
    }

    #[test]
    fn notes_and_tasks_filter_rows_share_columns() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        let rows = render_rows_at(&mut ui, 160, 30);
        // 两段筛选行的标题现在都是「分类」，按渲染顺序取：先 Tasks 后 Notes。
        let hits: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("分") && row.contains("活"))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(hits.len(), 2, "任务/笔记各一行筛选行：{rows:#?}");
        let (tasks_row, notes_row) = (&rows[hits[0]], &rows[hits[1]]);
        assert_eq!(
            col_of(tasks_row, "分"),
            col_of(notes_row, "分"),
            "两段列表的分组名列要同列：\n{tasks_row}\n{notes_row}"
        );
        assert_eq!(
            col_of(tasks_row, "活"),
            col_of(notes_row, "活"),
            "标签起点也要同列：\n{tasks_row}\n{notes_row}"
        );
    }

    #[test]
    fn tasks_filter_row_label_reads_category() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        let text = render_rows(&mut ui).join("\n");
        let compact: String = text.chars().filter(|c| *c != ' ').collect();
        assert!(
            compact.contains("分类活跃"),
            "筛选行标题应为「分类」：{text}"
        );
        assert!(!compact.contains("状态"), "筛选行标题已改「分类」：{text}");
        // 标签盖住首个分组标题时，下层标题的尾巴不能漏出来。
        for row in text
            .lines()
            .filter(|row| row.contains('分') && row.contains('活'))
        {
            assert!(!row.contains('始'), "分组标题残留：{row}");
        }
    }

    #[test]
    fn clicking_notes_filter_tab_switches_category() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.notes.set_entries(vec![
            super::super::notes::Entry {
                name: "P-project.md".into(),
                bytes: 12,
                mtime: 1_700_000_000,
                priority: 0,
            },
            super::super::notes::Entry {
                name: "R-rule.md".into(),
                bytes: 12,
                mtime: 1_700_000_100,
                priority: 0,
            },
        ]);
        render_rows_at(&mut ui, 160, 30);
        let (rect, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| {
                matches!(action, Action::NoteFilter(filter) if *filter == super::super::notes::Filter::Resources)
            })
            .expect("笔记分类标签要可点");
        let (x, y) = (rect.x + 1, rect.y);
        click_modified(&mut ui, None, x, y, crossterm::event::KeyModifiers::NONE);
        assert_eq!(
            ui.tasks.notes.filter,
            super::super::notes::Filter::Resources,
            "点分类标签要切到该分类"
        );
    }

    #[test]
    fn notes_filter_tabs_hide_empty_and_archive_by_default() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.notes.set_entries(vec![
            super::super::notes::Entry {
                name: "P-project.md".into(),
                bytes: 10,
                mtime: 1_700_000_100,
                priority: 0,
            },
            super::super::notes::Entry {
                name: "Archive-old.md".into(),
                bytes: 10,
                mtime: 1_700_000_200,
                priority: 0,
            },
        ]);
        let text = render_rows(&mut ui).join("\n");
        let compact: String = text.chars().filter(|c| *c != ' ').collect();
        for label in ["活跃", "归档"] {
            assert!(compact.contains(label), "{label} missing: {text}");
        }
        // 0 篇的分类不占位：已下线的「项目/领域」也不该出现。
        for empty_label in ["规则", "项目", "领域", "其他"] {
            assert!(
                !compact.contains(empty_label),
                "empty {empty_label} should hide: {text}"
            );
        }
        assert!(text.contains("P-project"), "{text}");
        assert!(!text.contains("Archive-old"), "{text}");

        // f 循环到下一个分类：只有 活跃/归档 两项。
        ui.tasks.focus = ListFocus::Notes;
        notes_filter_key(&mut ui, false);
        assert_eq!(ui.tasks.notes.filter, super::super::notes::Filter::Archive);
        assert!(super::super::notes::same_note(
            ui.tasks.notes.selected.as_deref().unwrap(),
            "Archive-old.md"
        ));
        let text = render_rows(&mut ui).join("\n");
        assert!(text.contains("Archive-old"), "{text}");
        assert!(!text.contains("P-project"), "{text}");

        set_note_filter(&mut ui, super::super::notes::Filter::Active);
        let text = render_rows(&mut ui).join("\n");
        assert!(text.contains("P-project"), "{text}");
        assert!(!text.contains("Archive-old"), "{text}");

        set_note_filter(&mut ui, super::super::notes::Filter::Archive);

        // 窄屏同样能看到选中的「归档」标签。
        let text = render_rows_at(&mut ui, 80, 30).join("\n");
        let compact: String = text.chars().filter(|c| *c != ' ').collect();
        assert!(compact.contains("归档"), "{text}");
        assert!(!text.contains("P-project"), "{text}");
    }

    #[test]
    fn notes_group_row_filters_by_second_word_and_click_works() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        let note = |name: &str, mtime: i64| super::super::notes::Entry {
            name: name.into(),
            bytes: 10,
            mtime,
            priority: 0,
        };
        // 两个域词各两篇：hub、cron；类型标记 P-/A- 不立标签。
        ui.tasks.notes.set_entries(vec![
            note("P-hub断连兜底.md", 1_700_000_100),
            note("A-hub重复心跳.md", 1_700_000_200),
            note("P-cron排队跳过.md", 1_700_000_300),
            note("P-cron补跑.md", 1_700_000_400),
        ]);
        let rows = render_rows_at(&mut ui, 160, 30);
        let text = rows.join("\n");
        let compact: String = text.chars().filter(|c| *c != ' ').collect();
        assert!(compact.contains("分组"), "分组二级行要有标签：{text}");
        assert!(compact.contains("全部"), "{text}");
        assert!(
            compact.contains("hub") && compact.contains("cron"),
            "{text}"
        );
        // 二级行排在分类行下面一行。
        let flat = |row: &String| -> String { row.chars().filter(|c| *c != ' ').collect() };
        let group_row = rows
            .iter()
            .position(|row| flat(row).contains("分组"))
            .unwrap_or_else(|| panic!("分组行缺失：{text}"));
        let class_row = group_row.checked_sub(1).expect("分组行要在分类行下面");
        let class_text = flat(&rows[class_row]);
        assert!(
            class_text.contains("分类") && class_text.contains("活跃"),
            "二级筛选要紧跟在活跃下方：{text}"
        );

        // 点 cron 标签：只剩 cron 那两篇。
        render_rows_at(&mut ui, 160, 30);
        let (rect, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| {
                matches!(action, Action::NoteGroup(group) if group.as_deref() == Some("cron"))
            })
            .expect("分组标签要可点");
        let (x, y) = (rect.x + 1, rect.y);
        click_modified(&mut ui, None, x, y, crossterm::event::KeyModifiers::NONE);
        assert_eq!(ui.tasks.notes.group.as_deref(), Some("cron"));
        // 列表可见高度只有一行，拦下的结果直接看状态，不靠整屏文本。
        let visible: Vec<String> = ui
            .tasks
            .notes
            .visible_entries()
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(visible, ["P-cron补跑.md", "P-cron排队跳过.md"]);

        // g 按 全部 → cron → hub → 全部 循环。
        notes_group_key(&mut ui, false);
        assert_eq!(ui.tasks.notes.group.as_deref(), Some("hub"));
        notes_group_key(&mut ui, false);
        assert_eq!(ui.tasks.notes.group, None, "再按一次 g 回到全部");
    }

    #[test]
    fn notes_slash_search_filters_and_clears_with_esc() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.notes.set_entries(vec![
            super::super::notes::Entry {
                name: "P-alpha.md".into(),
                bytes: 10,
                mtime: 200,
                priority: 0,
            },
            super::super::notes::Entry {
                name: "A-beta.md".into(),
                bytes: 10,
                mtime: 100,
                priority: 0,
            },
        ]);
        ui.tasks.focus = ListFocus::Notes;
        assert!(notes_search_key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)
        ));
        assert!(ui.tasks.notes.searching);
        for ch in ['b', 'e', 't', 'a'] {
            assert!(notes_search_key(
                &mut ui,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
            ));
        }
        assert_eq!(ui.tasks.notes.query, "beta");
        assert_eq!(ui.tasks.notes.visible_len(), 1);
        assert!(super::super::notes::same_note(
            ui.tasks.notes.selected.as_deref().unwrap(),
            "A-beta.md"
        ));
        let text = render_rows(&mut ui).join("\n");
        assert!(text.contains("/ beta"), "{text}");
        assert!(text.contains("A-beta"), "{text}");
        assert!(!text.contains("P-alpha"), "{text}");

        // Enter 退出输入态但保留过滤结果。
        assert!(notes_search_key(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ));
        assert!(!ui.tasks.notes.searching);
        assert_eq!(ui.tasks.notes.query, "beta");

        // 非输入态按 Esc 清除搜索词并恢复全部活跃笔记。
        assert!(notes_search_key(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        ));
        assert!(ui.tasks.notes.query.is_empty());
        assert_eq!(ui.tasks.notes.visible_len(), 2);
    }

    fn screen_rows(ui: &mut UiState, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, ui))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// 底栏只放操作，按使用频率排序；待决计数与「新任务」不再占位，上方留 2 行空白。
    #[test]
    fn ruminations_bottom_hints_are_frequency_ordered_without_state_labels() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.toast.clear();
        let rows = screen_rows(&mut ui, 100, 30);
        let hint = rows.last().unwrap().clone();
        assert!(!hint.contains("新任务"), "{hint}");
        assert!(!hint.contains("待决"), "{hint}");
        let order = ["↑↓", "tab", "␣", "c", "v", "dd", "r"];
        let mut cursor = 0;
        for key in order {
            let at = hint
                .find(key)
                .unwrap_or_else(|| panic!("{key} missing in {hint}"));
            assert!(at >= cursor, "{key} out of order in {hint}");
            cursor = at;
        }
        assert!(
            rows[rows.len() - 2].trim().is_empty(),
            "{}",
            rows[rows.len() - 2]
        );
        assert!(
            rows[rows.len() - 3].trim().is_empty(),
            "{}",
            rows[rows.len() - 3]
        );
    }

    #[test]
    fn pending_question_keeps_controls_in_bottom_bar() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut task = fictional_task();
        task.status = "blocked".into();
        task.from = ui.name.clone();
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            withdrawn: false,
            step: 1,
            question: super::super::term_links::sample_question(),
            answer: None,
        });
        ui.tasks.records = vec![task];
        ui.tasks.page = Page::Tasks;
        ui.tasks.focus = ListFocus::Tasks;
        ui.tasks.selected = Some("fictional-task".into());
        ui.tasks.answer_focus = None;
        let render = |ui: &mut UiState, width: u16| -> String {
            let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
            terminal
                .draw(|frame| {
                    layout(frame, ui, frame.area());
                })
                .unwrap();
            (0..terminal.backend().buffer().area.height)
                .map(|y| {
                    (0..terminal.backend().buffer().area.width)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let shown = render(&mut ui, 100);
        let compact = shown.replace(' ', "");
        // 正文不再有方括号按钮，作答入口只在底部操作区。
        assert!(!compact.contains("[打开回答窗口]"), "{shown}");
        assert!(compact.contains("[回答]"), "{shown}");
        assert!(!compact.contains("[回对话]"), "{shown}");
    }

    #[test]
    fn task_answer_modal_closes_reopens_and_submits_to_task_protocol() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut task = fictional_task();
        task.status = "blocked".into();
        task.from = ui.name.clone();
        task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
            withdrawn: false,
            step: 1,
            question: super::super::term_links::sample_question(),
            answer: None,
        });
        ui.tasks.records = vec![task];
        ui.tasks.page = Page::Tasks;
        ui.tasks.focus = ListFocus::Tasks;
        ui.tasks.selected = Some("fictional-task".into());
        focus_answer(&mut ui, 0);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let shown = (0..terminal.backend().buffer().area.height)
            .map(|y| {
                (0..terminal.backend().buffer().area.width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let compact = shown.replace(' ', "");
        assert!(compact.contains("回答任务追问"), "{shown}");
        assert!(compact.contains("选择改造范围"), "{shown}");

        assert!(answer_key_event(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None
        ));
        assert!(ui.tasks.answer_focus.is_none());
        assert!(answer_key_event(
            &mut ui,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            None
        ));
        assert!(ui.tasks.answer_focus.is_some());

        let (tx, mut rx) = mpsc::channel(2);
        let key = ("fictional-task".to_string(), "q-sample".to_string());
        ui.tasks.answers.entry(key).or_default().choice = Some("small".into());
        submit_answer_inner(&mut ui, None, true);
        assert!(
            ui.tasks.answer_focus.is_some(),
            "failed send keeps modal open"
        );
        let draft = ui
            .tasks
            .answers
            .get(&("fictional-task".into(), "q-sample".into()))
            .unwrap();
        assert!(draft.error.contains("没发出去"));
        let retry = draft.submission.as_ref().unwrap().submission_id.clone();
        submit_answer_inner(&mut ui, Some(&tx), true);
        assert_eq!(ui.tasks.last_answer.as_ref().unwrap().submission_id, retry);
        assert!(
            ui.tasks.answer_focus.is_none(),
            "successful send closes modal"
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. }
            if answer.task_id == "fictional-task" && answer.question_id == "q-sample" && answer.choice.as_deref() == Some("small"))
        );

        let mut answered = ui.tasks.records[0].clone();
        let answer = ui.tasks.last_answer.clone().unwrap();
        answered.confirmation.as_mut().unwrap().answer = Some(answer);
        ui.tasks.sync(vec![answered]);
        assert!(
            ui.tasks
                .answers
                .get(&("fictional-task".into(), "q-sample".into()))
                .unwrap()
                .accepted
        );
        focus_answer(&mut ui, 0);
        assert!(
            ui.tasks.answer_focus.is_none(),
            "accepted snapshot cannot reopen the answered question"
        );
    }

    #[test]
    fn tab_bar_has_current_and_ruminations_only() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        render(&mut ui);
        assert_eq!(ui.tasks.tabs.len(), 2);
        let titles: Vec<_> = ui
            .tasks
            .tabs
            .iter()
            .map(|rect| (rect.x, rect.width))
            .collect();
        assert!(titles[0].1 > 0 && titles[1].1 > 0);
        assert!(ui.tasks.tabs[1].x > ui.tasks.tabs[0].x);
    }

    #[test]
    fn cron_sits_above_tasks_and_sections_fit_content() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        render(&mut ui);
        assert_eq!(
            ui.tasks.notes.list.height, 1,
            "notes list {:?}",
            ui.tasks.notes.list
        );
        assert!(ui.tasks.cron.list.y < ui.tasks.list.y);
        assert!(ui.tasks.list.y < ui.tasks.notes.list.y);
        let notes_bottom = ui.tasks.notes.list.y + ui.tasks.notes.list.height;
        assert!(
            notes_bottom < 28,
            "leftover should stay at the bottom, notes_bottom={notes_bottom}"
        );
    }

    #[test]
    fn three_sections_share_body_column() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.notes.set_entries(vec![super::super::notes::Entry {
            name: "P-note.md".into(),
            bytes: 12,
            mtime: 1_700_000_000,
            priority: 0,
        }]);
        ui.tasks.records[0].title = "short-task".into();
        ui.tasks.records[0].queue_order = 3;
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let column = |needle: &str| -> usize {
            // 只认左栏的命中；右栏详情会出现同一段文字。
            for row in rows.iter() {
                if let Some(byte) = row.find(needle) {
                    let col = row[..byte].chars().count();
                    if col < 30 {
                        return col;
                    }
                }
            }
            panic!("{needle} not rendered: {rows:?}")
        };
        // 左栏列表区自带 2 列缩进，三段正文列必须一致。
        let cron_column = column("fictional-daily");
        let task_column = column("short-task");
        let note_column = column("P-note");
        assert_eq!(task_column, cron_column, "task/cron body: {rows:?}");
        assert_eq!(note_column, cron_column, "note/cron body: {rows:?}");
        assert_eq!(
            task_column.saturating_sub(ui.tasks.list.x as usize),
            paint::LIST_LEAD,
            "body column over the section origin: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("short-task · #3")),
            "queue order belongs to the suffix: {rows:?}"
        );
    }

    #[test]
    fn selection_crosses_tasks_notes_cron() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        render(&mut ui);
        assert_eq!(ui.tasks.focus, ListFocus::Tasks);
        move_selection(&mut ui, 1);
        assert_eq!(ui.tasks.focus, ListFocus::Notes);
        assert!(super::super::notes::same_note(
            ui.tasks.notes.selected.as_deref().unwrap(),
            "fictional-note.md"
        ));
        move_selection(&mut ui, 1);
        assert_eq!(ui.tasks.focus, ListFocus::Cron);
        assert_eq!(ui.tasks.cron.selected.as_deref(), Some("fictional-cron"));
        move_selection(&mut ui, 1);
        assert_eq!(ui.tasks.focus, ListFocus::Tasks);
        assert_eq!(ui.tasks.selected.as_deref(), Some("fictional-task"));
        move_selection(&mut ui, -1);
        assert_eq!(ui.tasks.focus, ListFocus::Cron);
    }

    #[test]
    fn empty_notes_is_skipped_when_crossing() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.notes.set_entries(Vec::new());
        render(&mut ui);
        move_selection(&mut ui, 1);
        assert_eq!(ui.tasks.focus, ListFocus::Cron);
    }

    #[test]
    fn page_keys_scroll_note_detail() {
        let mut ui = super::super::tests::sample();
        seed(&mut ui);
        ui.tasks.focus = ListFocus::Notes;
        render(&mut ui);
        ui.tasks.detail_max = 20;
        ui.tasks.detail_scroll = 0;
        scroll_page(&mut ui, false);
        assert!(ui.tasks.detail_scroll > 0);
    }

    #[test]
    fn related_notes_on_task_use_note_kind_only() {
        let mut card = fictional_task();
        card.external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "note".into(),
                r#ref: "fictional-note".into(),
                open: String::new(),
                label: String::new(),
            });
        card.external_links
            .push(rumi_core::protocol::TaskExternalLink {
                kind: "pr".into(),
                r#ref: "42".into(),
                open: String::new(),
                label: String::new(),
            });
        let notes = super::super::notes::linked_notes(&card);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].r#ref, "fictional-note");
    }
}
