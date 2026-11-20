use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Tabs};
use ratatui::Frame;
use std::collections::{BTreeSet, HashMap, HashSet};
use tokio::sync::mpsc;

use crate::protocol::{ClientMsg, Phase, Scope, StepStatus, Task, TaskAction, Todo, RUMI};

use super::{paint, Kind, UiState, View};

#[derive(Default)]
pub(super) struct State {
    pub(super) cron: super::cron::State,
    records: Vec<Task>,
    /// Cron 预约行（只读，不混进 records）。
    bookings: Vec<Task>,
    plans: Vec<Plan>,
    pub page: Page,
    agent: Option<String>,
    agents: Vec<String>,
    agent_bar: Rect,
    device: Option<String>,
    devices: Vec<String>,
    device_bar: Rect,
    pending_filter: usize,
    pending_bar: Rect,
    selected: Option<String>,
    marked: Vec<String>,
    merge: Option<MergeForm>,
    delete_confirm: Option<String>,
    offset: usize,
    list_max: usize,
    detail_scroll: usize,
    detail_max: usize,
    expanded_goal: Option<String>,
    goal_toggle: bool,
    expanded_evidence: Option<String>,
    tabs: [Rect; 3],
    page_area: Rect,
    list: Rect,
    detail: Rect,
    pane_mode: PaneMode,
    hits: Vec<(Rect, Action)>,
    answers: HashMap<(String, String), AnswerDraft>,
    optimistic_deleted: HashMap<String, u64>,
    last_answer: Option<crate::protocol::TaskAnswer>,
    withdrawing: bool,
    answer_focus: Option<(String, String, usize)>,
    detail_cache: Option<DetailLayoutCache>,
    detail_cache_hits: u64,
    detail_cache_full_builds: u64,
    detail_cache_incremental_appends: u64,
}

struct MergeForm {
    ids: Vec<String>,
    choice: usize,
    text: String,
    cursor: usize,
}

#[derive(Default, Clone)]
struct AnswerDraft {
    choice: Option<String>,
    text: String,
    cursor: usize,
    submission: Option<crate::protocol::TaskAnswer>,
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
    Cron,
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

#[derive(Clone, PartialEq, Eq)]
struct DetailLayoutKey {
    task_id: String,
    width: usize,
    height: usize,
    palette: crate::client::theme::Palette,
    expanded_goal: bool,
    expanded_evidence: bool,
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
    has_evidence: bool,
    goal_toggle: bool,
}

#[derive(Clone)]
enum Action {
    Filter(Option<String>),
    DeviceFilter(Option<String>),
    PendingFilter(usize),
    Select(String),
    AnswerChoice(usize),
    AnswerInput,
    AnswerSubmit,
    ToggleGoal,
    ToggleEvidence,
    MergeGoal(usize),
    MergeSubmit,
    MergeCancel,
}

const PENDING_FILTERS: [(&str, Option<&str>); 6] = [
    ("全部", None),
    ("排队", Some("queued")),
    ("计划", Some("planned")),
    ("预约", Some("scheduled")),
    ("暂停", Some("paused")),
    ("已取消", Some("cancelled")),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ListRow {
    Header(&'static str),
    Blank,
    Task(usize),
}

impl State {
    fn clear_detail_cache(&mut self) {
        self.detail_cache = None;
    }

    fn pending_filters(records: &[&Task]) -> Vec<usize> {
        PENDING_FILTERS
            .iter()
            .enumerate()
            .filter_map(|(index, (_, status))| {
                status
                    .is_none_or(|status| {
                        records
                            .iter()
                            .any(|task| super::task_view::list_status(task) == status)
                    })
                    .then_some(index)
            })
            .collect()
    }

    fn matches_pending(&self, task: &Task) -> bool {
        let status = super::task_view::list_status(task);
        super::task_view::group(status) != super::task_view::group("queued")
            || PENDING_FILTERS[self.pending_filter]
                .1
                .is_none_or(|filter| status == filter)
    }

    fn list_rows(&self, records: &[&Task]) -> Vec<ListRow> {
        use super::task_view::ListRow as Row;

        let statuses: Vec<_> = records
            .iter()
            .map(|task| super::task_view::list_status(task))
            .collect();
        let (rows, _) = super::task_view::list_rows(&statuses);
        let mut out = Vec::new();
        for row in rows {
            match row {
                Row::Header(name) => {
                    out.push(ListRow::Header(name));
                }
                Row::Blank => out.push(ListRow::Blank),
                Row::Task(index) if self.matches_pending(records[index]) => {
                    out.push(ListRow::Task(index));
                }
                Row::Task(_) => {}
            }
        }
        out
    }

    fn set_agent(&mut self, agent: Option<String>) {
        self.agent = agent;
        self.selected = None;
        self.marked.clear();
        self.merge = None;
        self.delete_confirm = None;
        self.offset = 0;
        self.detail_scroll = 0;
        self.expanded_goal = None;
        self.expanded_evidence = None;
        self.goal_toggle = false;
        self.hits.clear();
        self.answer_focus = None;
        self.clear_detail_cache();
    }

    pub fn sync(&mut self, records: Vec<Task>) {
        let now = crate::protocol::now_ms();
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

    pub fn sync_crons(&mut self, items: Vec<crate::protocol::CronItem>) {
        self.cron.sync(items);
        self.refresh_bookings(crate::protocol::now_ms() as i64);
    }

    pub(super) fn refresh_bookings(&mut self, now: i64) {
        self.bookings = super::cron::bookings(&self.cron.items, now);
    }

    /// 列表要画的：真实任务 + 预约行，按分组稳定排序。
    fn shown(&self) -> Vec<Task> {
        let mut all: Vec<Task> = self.records.iter().chain(&self.bookings).cloned().collect();
        all.sort_by(Self::task_order);
        all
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
    ) -> Result<crate::protocol::TaskAnswer, String> {
        let key = (task_id.to_string(), question_id.to_string());
        let draft = self.answers.entry(key).or_default();
        if draft.accepted {
            return Err("该问题已处理".into());
        }
        if draft
            .sent_ms
            .is_some_and(|sent| crate::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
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
        let answer = crate::protocol::TaskAnswer {
            task_id: task_id.to_string(),
            question_id: question_id.to_string(),
            version: version.to_string(),
            submission_id: crate::protocol::nid(),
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
            draft.sent_ms = Some(crate::protocol::now_ms());
            draft.error.clear();
            self.last_answer = draft.submission.clone();
            self.withdrawing = false;
        }
    }

    pub(super) fn withdraw_receipt(
        &mut self,
        answer: &crate::protocol::TaskAnswer,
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

fn label(status: &str) -> &str {
    if status == "accepted" {
        "[x]"
    } else {
        "[ ]"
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

fn submit_phase(draft: &AnswerDraft) -> u8 {
    if draft.accepted {
        1
    } else if draft
        .sent_ms
        .is_some_and(|sent| crate::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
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

pub(super) fn fix(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    let raw = arg.trim();
    if raw.is_empty() {
        ui.toast = "用法 /fix 一句话问题描述".into();
        return;
    }
    let card = crate::client::send::infer_fix_card_from_brief(raw);
    let text = crate::client::send::format_fix_card(raw, &card);
    let resources = card
        .files
        .iter()
        .map(|file| format!("file:{file}"))
        .collect();
    let msg = ClientMsg::Task {
        text,
        runner: RUMI.into(),
        to: None,
        priority: crate::jobs::task::PriorityTier::P1.scheduler_value(),
        resources,
        depends_on: Vec::new(),
    };
    let result = net
        .ok_or("没有发出去，请检查连接")
        .and_then(|tx| tx.try_send(msg).map_err(|_| "没有发出去，请检查连接"));
    match result {
        Ok(()) => {
            ui.toast = format!("修复卡已创建：任务 id 待回执 + {raw}");
        }
        Err(message) => {
            ui.toast = message.into();
            ui.input = format!("/fix {raw}");
            ui.cursor = ui.input.chars().count();
        }
    }
}

pub(super) fn toggle(ui: &mut UiState) {
    set_page(
        ui,
        match ui.tasks.page {
            Page::Current => Page::Tasks,
            Page::Tasks => Page::Cron,
            Page::Cron => Page::Current,
        },
    );
}

/// Shift+Tab：反向切页。
pub(super) fn toggle_back(ui: &mut UiState) {
    set_page(
        ui,
        match ui.tasks.page {
            Page::Current => Page::Cron,
            Page::Tasks => Page::Current,
            Page::Cron => Page::Tasks,
        },
    );
}

fn tab_style(ui: &UiState, selected: bool) -> Style {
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
    let tab_titles = [" Current ", " Tasks ", " Cron "];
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
        Rect {
            x: header.x + (widths[0] + widths[1] + 2).min(header.width),
            width: header
                .width
                .saturating_sub(widths[0] + widths[1] + 2)
                .min(widths[2]),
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
                Page::Cron => 2,
            })
            .style(tab_style(ui, false))
            .highlight_style(tab_style(ui, true)),
        header,
    );
    let tabs_width = widths.iter().sum::<u16>() + 2;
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
    if ui.tasks.page == Page::Cron {
        super::cron::draw(frame, ui, areas[2]);
        return None;
    }
    if ui.tasks.page == Page::Tasks {
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        ui.tasks.refresh_bookings(crate::protocol::now_ms() as i64);
        let records: Vec<_> = ui
            .tasks
            .shown()
            .into_iter()
            .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
            .collect();
        draw_tasks(frame, ui, areas[2], &records);
        if ui.tasks.merge.is_some() {
            draw_merge(frame, ui, areas[2]);
        }
        return None;
    }
    Some(areas[2])
}

fn task_live_status(ui: &UiState, job_id: &str) -> Option<String> {
    ui.bubbles
        .iter()
        .rev()
        .find(|bubble| {
            bubble.kind == Kind::Copilot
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
    if ui.linked_device_count > 1 || ui.tasks.devices.len() > 1 {
        return true;
    }
    let live: BTreeSet<&str> = ui
        .devices
        .iter()
        .map(|d| d.device.trim())
        .filter(|label| !label.is_empty())
        .collect();
    live.len() > 1
}

fn device_roles(ui: &UiState, device: &str) -> Vec<String> {
    let mut roles: Vec<String> = ui
        .devices
        .iter()
        .filter(|seat| seat.device == device)
        .flat_map(|seat| seat.roles.iter().cloned())
        .collect();
    roles.sort();
    roles.dedup();
    roles
}

fn device_label_with_roles(ui: &UiState, device: &str) -> String {
    let roles = device_roles(ui, device);
    let base = if roles.is_empty() {
        device.to_string()
    } else {
        format!("{device}[{}]", roles.join(","))
    };
    let status = ui
        .devices
        .iter()
        .find(|seat| seat.device == device)
        .map(|seat| {
            let mut parts = Vec::new();
            if let Some(deployment) = &seat.deployment {
                parts.push(deployment.summary());
            } else if !seat.sha.is_empty() {
                parts.push(format!("sha {}", seat.sha));
            }
            if !seat.update_state.is_empty() && seat.update_state != "idle" {
                parts.push(seat.update_state.clone());
            }
            if !seat.update_error.is_empty() {
                parts.push(format!("失败 {}", seat.update_error));
            }
            parts
        })
        .unwrap_or_default();
    if status.is_empty() {
        base
    } else {
        format!("{base}·{}", status.join("·"))
    }
}

fn task_execution_name_device(ui: &UiState, task: &Task) -> Option<(String, String)> {
    let runner_parts = crate::protocol::device_agent_parts(&task.runner);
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
    crate::protocol::is_device_agent_target(&task.runner)
        || (device_dimension_enabled(ui) && !task.execution_device.is_empty())
}

fn task_execution_label(ui: &UiState, task: &Task) -> Option<String> {
    if !show_task_execution_label(ui, task) {
        return None;
    }
    let (owner, device) = task_execution_name_device(ui, task)?;
    Some(format!("{owner}({device})"))
}

fn task_one_line_status(task: &Task) -> String {
    if task.result.trim().is_empty() {
        task.status.clone()
    } else {
        crate::agent::copilot::one_line(task.result.trim())
    }
}

fn task_runner_agent(task: &Task) -> String {
    crate::protocol::device_agent_parts(&task.runner)
        .map(|(_, _, agent)| agent.trim().to_string())
        .filter(|agent| !agent.is_empty())
        .unwrap_or_else(|| task.runner.clone())
}

fn matches_target(ui: &UiState, task: &Task) -> bool {
    ui.tasks
        .agent
        .as_ref()
        .is_none_or(|agent| task.runner == *agent || task_runner_agent(task) == *agent)
        && ui.tasks.device.as_deref().is_none_or(|device| {
            task.execution_device == device
                || task.execution_device.is_empty()
                    && crate::protocol::device_agent_parts(&task.runner)
                        .is_some_and(|(_, selected, _)| selected == device)
        })
}

fn tab_start(titles: &[&str], selected: usize, available: usize) -> usize {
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

fn draw_target_filters(frame: &mut Frame, ui: &mut UiState, area: Rect, devices: bool) {
    if devices {
        ui.tasks.device_bar = area;
    } else {
        ui.tasks.agent_bar = area;
    }
    if area.is_empty() {
        return;
    }
    let label = if devices { "设备:" } else { "Executor:" };
    let padding = 1;
    let label_width = Line::from(label).width() as u16;
    let label_area = Rect {
        x: area.x + padding,
        width: label_width.min(area.width.saturating_sub(padding)),
        ..area
    };
    let tabs_area = Rect {
        x: label_area.right() + padding,
        width: area
            .right()
            .saturating_sub(label_area.right() + padding)
            .min(
                area.width
                    .saturating_sub(label_area.width + padding + padding),
            ),
        ..area
    };
    frame.render_widget(
        Paragraph::new(label).style(Style::default().fg(ui.palette.dim)),
        label_area,
    );
    let labels: Vec<String> = std::iter::once("全部".to_string())
        .chain(if devices {
            ui.tasks
                .devices
                .iter()
                .map(|device| device_label_with_roles(ui, device))
                .collect::<Vec<_>>()
                .into_iter()
        } else {
            ui.tasks.agents.clone().into_iter()
        })
        .collect();
    let titles: Vec<&str> = labels.iter().map(String::as_str).collect();
    let (targets, active) = if devices {
        (&ui.tasks.devices, &ui.tasks.device)
    } else {
        (&ui.tasks.agents, &ui.tasks.agent)
    };
    let selected = targets
        .iter()
        .position(|target| Some(target) == active.as_ref())
        .map_or(0, |index| index + 1);
    let start = tab_start(&titles, selected, tabs_area.width as usize);
    frame.render_widget(
        Tabs::new(titles[start..].iter().map(|title| format!(" {title} ")))
            .padding("", "")
            .divider(" ")
            .select(selected - start)
            .style(tab_style(ui, false))
            .highlight_style(tab_style(ui, true)),
        tabs_area,
    );
    let mut x = tabs_area.x;
    for (index, title) in titles.iter().enumerate().skip(start) {
        if x >= tabs_area.right() {
            break;
        }
        let width = (Line::from(*title).width() + 2).min((tabs_area.right() - x) as usize) as u16;
        ui.tasks.hits.push((
            Rect {
                x,
                width,
                ..tabs_area
            },
            if devices {
                Action::DeviceFilter(
                    index
                        .checked_sub(1)
                        .map(|index| ui.tasks.devices[index].clone()),
                )
            } else {
                Action::Filter(
                    index
                        .checked_sub(1)
                        .map(|index| ui.tasks.agents[index].clone()),
                )
            },
        ));
        x = x.saturating_add(width).saturating_add(1);
    }
}

fn draw_pending_filters(frame: &mut Frame, ui: &mut UiState, area: Rect, filters: &[usize]) {
    let indent = 2.min(area.width.saturating_sub(5));
    let label_width = 6.min(area.width.saturating_sub(indent + 2));
    let label_area = Rect::new(area.x + indent, area.y, label_width, area.height);
    frame.render_widget(
        Paragraph::new("待开始").style(Style::default().fg(ui.palette.dim)),
        label_area,
    );
    let gap = u16::from(area.right().saturating_sub(label_area.right()) > 2);
    let area = Rect::new(
        label_area.right() + gap,
        area.y,
        area.right().saturating_sub(label_area.right() + gap),
        area.height,
    );
    ui.tasks.pending_bar = area;
    if area.is_empty() {
        return;
    }
    let titles: Vec<_> = filters
        .iter()
        .map(|index| PENDING_FILTERS[*index].0)
        .collect();
    let selected = filters
        .iter()
        .position(|index| *index == ui.tasks.pending_filter)
        .unwrap_or(0);
    let width = titles
        .iter()
        .map(|title| Line::from(*title).width() + 2)
        .sum::<usize>()
        + titles.len().saturating_sub(1);
    let tabs_area = if width > area.width as usize && area.width >= 4 {
        for (x, label, next) in [
            (area.x, "<", selected.saturating_sub(1)),
            (area.right() - 1, ">", (selected + 1).min(filters.len() - 1)),
        ] {
            let rect = Rect::new(x, area.y, 1, 1);
            frame.render_widget(Paragraph::new(label).style(tab_style(ui, false)), rect);
            ui.tasks
                .hits
                .push((rect, Action::PendingFilter(filters[next])));
        }
        Rect::new(area.x + 1, area.y, area.width - 2, 1)
    } else {
        area
    };
    let start = tab_start(&titles, selected, tabs_area.width as usize);
    frame.render_widget(
        Tabs::new(titles[start..].iter().map(|title| format!(" {title} ")))
            .padding("", "")
            .divider(" ")
            .select(selected - start)
            .style(tab_style(ui, false))
            .highlight_style(tab_style(ui, true)),
        tabs_area,
    );
    let mut x = tabs_area.x;
    for (position, title) in titles.iter().enumerate().skip(start) {
        if x >= tabs_area.right() {
            break;
        }
        let width = (Line::from(*title).width() + 2).min((tabs_area.right() - x) as usize) as u16;
        ui.tasks.hits.push((
            Rect::new(x, area.y, width, 1),
            Action::PendingFilter(filters[position]),
        ));
        x = x.saturating_add(width).saturating_add(1);
    }
}

pub(super) fn begin_compose(ui: &mut UiState, chat: bool, runner: String) {
    if !ui.input.is_empty() || !ui.images.is_empty() {
        ui.toast = "current 有草稿，先发送或清空".into();
        return;
    }
    let runner = if !chat {
        ui.tasks
            .device
            .as_deref()
            .map(|device| {
                let agent = crate::protocol::device_agent_parts(&runner)
                    .map(|(_, _, agent)| agent)
                    .unwrap_or_else(|| {
                        if runner.is_empty() {
                            RUMI.into()
                        } else {
                            runner.clone()
                        }
                    });
                crate::protocol::device_agent_target("*", device, &agent)
            })
            .unwrap_or(runner)
    } else {
        runner
    };
    ui.input = format!(
        "/{} {}",
        if chat { "chat" } else { "task" },
        if runner.is_empty() {
            String::new()
        } else {
            format!("@{runner} ")
        }
    );
    ui.cursor = ui.input.chars().count();
    set_page(ui, Page::Current);
}

pub(super) fn begin_merge(ui: &mut UiState) {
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
        crate::wire::frame_of(&msg).map_err(|error| format!("合并请求无法发送：{error}"))?;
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
        Paragraph::new(format!("已选 {} 项；↑↓ 选择，或输入新目标", form.ids.len())),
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
                crate::agent::copilot::one_line(title)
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
    frame.render_widget(Paragraph::new("[Enter 提交合并]  [Esc 取消]"), parts[3]);
    let submit_width = 16.min(parts[3].width);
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

fn draw_tasks(frame: &mut Frame, ui: &mut UiState, inner: Rect, records: &[Task]) {
    let previous_list = ui.tasks.list;
    ui.tasks.list = Rect::default();
    ui.tasks.detail = Rect::default();
    ui.tasks.agent_bar = Rect::default();
    ui.tasks.device_bar = Rect::default();
    ui.tasks.pending_bar = Rect::default();
    if inner.is_empty() {
        return;
    }
    ui.tasks.agents = records.iter().map(task_runner_agent).collect();
    ui.tasks.agents.sort();
    ui.tasks.agents.dedup();
    ui.tasks.devices = ui
        .devices
        .iter()
        .map(|seat| seat.device.trim().to_string())
        .chain(
            records
                .iter()
                .map(|task| task.execution_device.trim().to_string()),
        )
        .chain(records.iter().filter_map(|task| {
            crate::protocol::device_agent_parts(&task.runner).map(|(_, device, _)| device)
        }))
        .filter(|device| !device.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let show_devices = ui.tasks.devices.len() > 1;
    if ui
        .tasks
        .device
        .as_ref()
        .is_some_and(|device| !show_devices || !ui.tasks.devices.contains(device))
    {
        set_device_filter(ui, None);
    }
    if ui.tasks.agent.as_ref().is_some_and(|agent| {
        !ui.tasks.agents.contains(agent) && !records.iter().any(|task| task.runner == *agent)
    }) {
        ui.tasks.set_agent(None);
    }
    let records: Vec<_> = records
        .iter()
        .filter(|task| matches_target(ui, task))
        .collect();
    if !State::pending_filters(&records).contains(&ui.tasks.pending_filter) {
        ui.tasks.pending_filter = 0;
    }
    if !records
        .iter()
        .any(|task| Some(&task.id) == ui.tasks.selected.as_ref() && ui.tasks.matches_pending(task))
    {
        ui.tasks.selected = records
            .iter()
            .find(|task| ui.tasks.matches_pending(task))
            .map(|task| task.id.clone());
        ui.tasks.detail_scroll = 0;
    }
    let content = if ui.tasks.pane_mode == PaneMode::DetailOnly {
        inner
    } else {
        let shell = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(u16::from(show_devices)),
                Constraint::Min(0),
            ])
            .split(inner);
        draw_target_filters(frame, ui, shell[0], false);
        if show_devices {
            draw_target_filters(frame, ui, shell[1], true);
        }
        shell[2]
    };
    let (list_column, detail_column) = match ui.tasks.pane_mode {
        PaneMode::Split => {
            let columns = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Percentage(38),
                    Constraint::Length(2),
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
        width: detail_column.width.saturating_sub(2),
        height: detail_column.height.saturating_sub(1),
        ..detail_column
    };
    let rows = ui.tasks.list_rows(&records);
    if !list_column.is_empty() {
        let list_area = Rect {
            x: list_column.x.saturating_add(2),
            y: list_column.y + list_column.height.min(1),
            width: list_column.width.saturating_sub(3),
            height: list_column.height.saturating_sub(2),
            ..list_column
        };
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
        let pending_filters = State::pending_filters(&records);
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
                    if *name == super::task_view::GROUPS[super::task_view::group("queued")] {
                        pending_tabs.push(Rect::new(
                            list_area.x,
                            list_area.y + i as u16,
                            list_area.width.saturating_sub(2),
                            1,
                        ));
                        // 兜底渲染“待开始”，即使 secondary tabs 空间不足也不让首行丢失标题。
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
            let selected = Some(&task.id) == ui.tasks.selected.as_ref();
            let marked = ui.tasks.marked.contains(&task.id);
            let prefix = format!(
                "{} {} {}{}",
                if marked {
                    "✓"
                } else if selected {
                    "›"
                } else {
                    " "
                },
                label(&task.status),
                if task.queue_order > 0 {
                    format!(
                        "#{} {} ",
                        task.queue_order,
                        super::task_view::priority_badge(task.priority)
                    )
                } else if super::task_view::group(super::task_view::list_status(task))
                    == super::task_view::group("inflight")
                    || super::task_view::group(super::task_view::list_status(task))
                        == super::task_view::group("queued")
                {
                    format!("{} ", super::task_view::priority_badge(task.priority))
                } else {
                    String::new()
                },
                "",
            );
            let context = crate::jobs::context::label(task.context_bytes);
            let width = list_area.width.saturating_sub(2) as usize;
            // Reserve a title cell even when metadata fills a narrow pane.
            let prefix_width =
                width.saturating_sub(unicode_width::UnicodeWidthStr::width(context.as_str()) + 2);
            let mut suffix = Vec::new();
            if let Some(executor) = task_execution_label(ui, task) {
                suffix.push(executor);
            }
            suffix.push(task_one_line_status(task));
            if let Some(link) = task.external_links.first() {
                suffix.push(link.open.clone());
            }
            let row_body = if suffix.is_empty() {
                crate::agent::copilot::one_line(&task.title)
            } else {
                format!(
                    "{} · {}",
                    crate::agent::copilot::one_line(&task.title),
                    suffix.join(" · ")
                )
            };
            let text = format!(
                "{}{} {}",
                if prefix_width == 0 {
                    String::new()
                } else {
                    paint::fit(&prefix, prefix_width)
                },
                context,
                row_body
            );
            row_hit(ui, list_area, i as u16, Action::Select(task.id.clone()));
            lines.push(Line::from(Span::styled(
                text,
                row_style(&ui.palette, selected || marked, &task.status),
            )));
        }
        let list_len = rows.len();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                width: list_area.width.saturating_sub(2),
                ..list_area
            },
        );
        for area in pending_tabs {
            draw_pending_filters(frame, ui, area, &pending_filters);
        }
        paint::scrollbar(frame, list_area, list_len, ui.tasks.offset, &ui.palette);
    } else {
        ui.tasks.list = Rect::default();
        ui.tasks.list_max = 0;
        ui.tasks.offset = 0;
    }
    let Some(task) = records
        .iter()
        .find(|task| Some(&task.id) == ui.tasks.selected.as_ref())
    else {
        ui.tasks.detail = detail_column;
        ui.tasks.detail_max = 0;
        ui.tasks.goal_toggle = false;
        ui.tasks.expanded_goal = None;
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        if !detail_column.is_empty() {
            frame.render_widget(Paragraph::new("暂无任务"), detail_column);
        }
        return;
    };
    if ui.tasks.expanded_goal.as_ref() != Some(&task.id) {
        ui.tasks.expanded_goal = None;
    }
    if ui.tasks.expanded_evidence.as_ref() != Some(&task.id) {
        ui.tasks.expanded_evidence = None;
    }
    let updated = crate::jobs::format_ts(task.updated_ms);
    let live = task_live_status(ui, &task.job_id).or_else(|| {
        (task.status == "queued"
            && crate::protocol::is_device_agent_target(&task.runner)
            && !task.result.is_empty())
        .then(|| task.result.clone())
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
            super::task_view::Detail::Meta(format!("执行者：{executor}")),
        );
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
            super::task_view::Detail::Meta(format!("来自定时：{name}（Enter 打开定时页）")),
        );
    }

    if detail_column.is_empty() {
        ui.tasks.detail = Rect::default();
        ui.tasks.detail_max = 0;
        ui.transcript_size = (0, 0);
        ui.selectable_lines.clear();
        return;
    }
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(detail_column);
    let detail_area = Rect {
        width: parts[0].width.saturating_sub(1),
        ..parts[0]
    };
    let width = detail_area.width.max(1) as usize;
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
    let evidence_expanded = ui.tasks.expanded_evidence.as_ref() == Some(&task.id);
    let expanded = ui.tasks.expanded_goal.as_ref() == Some(&task.id);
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
        expanded_evidence: evidence_expanded,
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
    let mut has_evidence = false;
    let mut goal_toggle = false;
    let mut cache_used = false;
    if let Some(cache) = ui.tasks.detail_cache.as_mut() {
        if cache.key == key && cache.detail == detail {
            ui.tasks.detail_cache_hits = ui.tasks.detail_cache_hits.saturating_add(1);
            title_lines = cache.title_lines.clone();
            lines = cache.body_lines.clone();
            answer_hits = cache.answer_hits.clone();
            focused_row = cache.focused_row;
            has_evidence = cache.has_evidence;
            goal_toggle = cache.goal_toggle;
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
                has_evidence = cache.has_evidence;
                goal_toggle = cache.goal_toggle;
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
                                && crate::jobs::step_summary::is_action(text) =>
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
        let mut in_steps = false;
        let mut current_step_last = false;
        has_evidence = detail
            .iter()
            .any(|row| matches!(row, super::task_view::Detail::Evidence(_)));
        for (index, line) in detail.iter().enumerate() {
            use super::task_view::Detail;
            if let Detail::Evidence(text) = line {
                let start = all_lines.len();
                all_lines.extend(
                    paint::wrap_spans(
                        vec![Span::styled(
                            if evidence_expanded {
                                "[-] 证据索引（收起 v）"
                            } else {
                                "[+] 证据索引（展开 v）"
                            },
                            Style::default().fg(ui.palette.dim),
                        )],
                        width,
                    )
                    .into_iter()
                    .map(Line::from),
                );
                all_answer_hits.push((start, all_lines.len(), Action::ToggleEvidence));
                if evidence_expanded {
                    for line in text.lines() {
                        all_lines.extend(
                            paint::wrap_spans(
                                vec![Span::styled(
                                    line.to_string(),
                                    Style::default().fg(ui.palette.dim),
                                )],
                                width,
                            )
                            .into_iter()
                            .map(Line::from),
                        );
                    }
                }
                continue;
            }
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
            let mut action = None;
            let rendered;
            let (text, mut style) = match line {
                Detail::StepsStart => {
                    in_steps = true;
                    continue;
                }
                Detail::Blank => {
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
                Detail::Goal(t) => (t, Style::default().fg(ui.palette.mist)),
                Detail::Addition { .. } | Detail::Evidence(_) => unreachable!(),
                Detail::Progress(t) => (t, Style::default().fg(ui.palette.summary)),
                Detail::Meta(t) => (t, Style::default().fg(ui.palette.dim)),
                Detail::FoldedSteps(count) => {
                    rendered = format!("│ {}. 已折叠{count}个步骤", " ".repeat(dot_column - 2));
                    (&rendered, Style::default().fg(ui.palette.dim))
                }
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
                    rendered = if draft.accepted {
                        "已提交 · 回答已接收（不代表任务完成）".to_string()
                    } else if draft.sent_ms.is_some_and(|sent| {
                        crate::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS
                    }) {
                        "提交中 · 等待回执".to_string()
                    } else if draft.submission.is_some() {
                        format!(
                            "[重试同一回答] {}",
                            if draft.error.is_empty() {
                                "未收到回执，回答已保留"
                            } else {
                                &draft.error
                            }
                        )
                    } else if !draft.error.is_empty() {
                        format!("[提交回答] {}", draft.error)
                    } else {
                        "[提交回答] 方向键选择，空格选中，Enter 提交".to_string()
                    };
                    action = Some((
                        Action::AnswerSubmit,
                        question.map_or(0, |q| q.options.len() + usize::from(q.allow_input)),
                    ));
                    (
                        &rendered,
                        Style::default().fg(if draft.error.is_empty() {
                            ui.palette.accent
                        } else {
                            ui.palette.err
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
                }
                Detail::Step(..) => {
                    in_steps = true;
                    current_step_last = step_last.contains(&index);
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
                    Detail::Step(..)
                        | Detail::FoldedSteps(_)
                        | Detail::Meta(_)
                        | Detail::Progress(_)
                        | Detail::Body(_)
                );
            if matches!(line, Detail::Step(..))
                || (in_steps
                    && matches!(line, Detail::Meta(t) if crate::jobs::step_summary::is_action(t)))
            {
                text = crate::jobs::step_summary::elide(&text, width);
            }
            let start = all_lines.len();
            let indent = match line {
                Detail::FoldedSteps(_) => dot_column + 2,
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
                        paint::wrap_spans(styled(body), width.saturating_sub(indent).max(1))
                            .into_iter()
                            .enumerate()
                            .map(|(wrapped_row, content)| {
                                let mut spans = vec![Span::styled(
                                    if row == 0 && wrapped_row == 0 {
                                        prefix.to_string()
                                    } else {
                                        continuation.clone()
                                    },
                                    style,
                                )];
                                spans.extend(content);
                                spans
                            })
                            .collect()
                    })
                    .map(Line::from)
                    .collect::<Vec<_>>();
            if matches!(line, Detail::FoldedSteps(_)) {
                all_lines.push(Line::styled(
                    format!("│ {}. ", " ".repeat(dot_column - 2)),
                    Style::default().fg(ui.palette.dim),
                ));
            }
            all_lines.extend(rendered_lines);
            if matches!(line, Detail::FoldedSteps(_)) {
                all_lines.push(Line::styled(
                    format!("│ {}. ", " ".repeat(dot_column - 2)),
                    Style::default().fg(ui.palette.dim),
                ));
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
        let goal_rows = goal_end.saturating_sub(goal_start);
        let title_height = title_end.min(detail_area.height as usize);
        let body_area = Rect {
            y: detail_area.y + title_height as u16,
            height: detail_area.height.saturating_sub(title_height as u16),
            ..detail_area
        };
        let height = body_area.height as usize;
        let preview = (height / 3).clamp(1, 6).min(
            height
                .saturating_sub(all_lines.len().saturating_sub(title_end + goal_rows))
                .max(1),
        );
        goal_toggle = goal_rows > preview;
        if goal_toggle && !expanded {
            let removed = goal_rows - preview;
            all_lines.drain(goal_start + preview..goal_end);
            if preview > 1 {
                all_lines[goal_start + preview - 1] =
                    Line::styled("…", Style::default().fg(ui.palette.dim));
            }
            for (start, end, _) in &mut all_answer_hits {
                *start = start.saturating_sub(removed);
                *end = end.saturating_sub(removed);
            }
            all_focused_row = all_focused_row.map(|row| row.saturating_sub(removed));
        }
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
            has_evidence,
            goal_toggle,
        };
        title_lines = cache.title_lines.clone();
        lines = cache.body_lines.clone();
        answer_hits = cache.answer_hits.clone();
        focused_row = cache.focused_row;
        ui.tasks.detail_cache = Some(cache);
    }
    ui.tasks.goal_toggle = goal_toggle;
    let title_height = title_lines.len().min(detail_area.height as usize);
    let body_area = Rect {
        y: detail_area.y + title_height as u16,
        height: detail_area.height.saturating_sub(title_height as u16),
        ..detail_area
    };
    let height = body_area.height as usize;
    let mut controls = Vec::new();
    if has_evidence {
        controls.push((
            Action::ToggleEvidence,
            if evidence_expanded {
                "收起证据 v"
            } else {
                "展开证据 v"
            },
        ));
    }
    if ui.tasks.goal_toggle && expanded {
        controls.push((Action::ToggleGoal, "收起目标 e"));
    }
    let mut spans = Vec::new();
    let mut x = 0u16;
    for (action, name) in controls {
        let label = format!("  [{name}]");
        let w = Line::raw(label.as_str()).width() as u16;
        spans.push(Span::raw(label));
        if x < parts[1].width {
            ui.tasks.hits.push((
                Rect {
                    x: parts[1].x + x + 2,
                    width: w
                        .saturating_sub(2)
                        .min(parts[1].width.saturating_sub(x + 2)),
                    ..parts[1]
                },
                action,
            ));
        }
        x = x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), parts[1]);
    ui.tasks.detail = detail_column;
    let content_length = lines.len();
    ui.tasks.detail_max = if height == 0 {
        0
    } else {
        content_length.saturating_sub(height)
    };
    ui.tasks.detail_scroll = ui.tasks.detail_scroll.min(ui.tasks.detail_max);
    if let Some(row) = focused_row.filter(|_| height > 0) {
        if row < ui.tasks.detail_scroll {
            ui.tasks.detail_scroll = row;
        } else if row >= ui.tasks.detail_scroll + height {
            ui.tasks.detail_scroll = row.saturating_sub(height - 1);
        }
    }
    for (start, end, action) in answer_hits {
        let start = start.max(ui.tasks.detail_scroll);
        let end = end.min(ui.tasks.detail_scroll + height);
        if start < end {
            let y = start - ui.tasks.detail_scroll;
            ui.tasks.hits.push((
                Rect {
                    x: body_area.x,
                    y: body_area.y + y as u16,
                    width: body_area.width,
                    height: (end - start) as u16,
                },
                action,
            ));
        }
    }
    let visible_lines: Vec<Line> = title_lines
        .into_iter()
        .take(title_height)
        .chain(lines.into_iter().skip(ui.tasks.detail_scroll).take(height))
        .collect();
    ui.transcript_origin = (detail_area.x, detail_area.y);
    ui.transcript_size = (detail_area.width, detail_area.height);
    ui.selectable_lines = visible_lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    let visible_lines = visible_lines
        .into_iter()
        .enumerate()
        .map(|(row, line)| super::frame::highlight_selection(ui, row, line))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible_lines), detail_area);
    paint::scrollbar(
        frame,
        Rect {
            width: detail_column.width,
            ..body_area
        },
        content_length,
        ui.tasks.detail_scroll,
        &ui.palette,
    );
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
        .is_some_and(|task| !crate::jobs::control::same_requester_identity(&task.from, &ui.name))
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
        .is_some_and(|task| !crate::jobs::control::same_requester_identity(&task.from, &ui.name))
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
    if !crate::jobs::control::same_requester_identity(&task.from, &ui.name) {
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
            .is_some_and(|sent| crate::protocol::now_ms().saturating_sub(sent) < ANSWER_WAIT_MS)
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
        draft.submission = Some(crate::protocol::TaskAnswer {
            task_id: key.0,
            question_id: key.1,
            version: question.version,
            submission_id: crate::protocol::nid(),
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
            draft.sent_ms = Some(crate::protocol::now_ms());
            draft.error.clear();
            ui.tasks.last_answer = Some(answer);
            ui.tasks.withdrawing = false;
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
        || ui.tasks.page == Page::Cron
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
                    from: None,
                })
                .is_ok() =>
        {
            format!("已发送{}请求", crate::jobs::control::verb(action))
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
        ui.toast = "预约行只读，Enter 打开定时页".into();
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
    if task.external_links.is_empty() {
        ui.toast = "任务没有执行器会话外部链接".into();
        return;
    }
    ui.input = format!("/task continue {} --text ", task.id);
    ui.cursor = ui.input.chars().count();
    set_page(ui, Page::Current);
    ui.toast = "继续原会话：填写这句话后 Enter；不自动续跑".into();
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
    if let Err(reason) = crate::jobs::control::check(TaskAction::Delete, &status, false) {
        ui.toast = reason.into();
        return;
    }
    let msg = ClientMsg::TaskControl {
        id: id.clone(),
        action: TaskAction::Delete,
        from: None,
    };
    if !net.is_some_and(|net| net.try_send(msg).is_ok()) {
        ui.toast = "还没连上，没删".into();
        return;
    }
    ui.tasks.optimistic_deleted.insert(
        id.clone(),
        crate::protocol::now_ms().saturating_add(OPTIMISTIC_DELETE_HOLD_MS),
    );
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
        .filter(|task| matches_target(ui, task))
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
    ui.tasks.expanded_evidence = None;
    ui.tasks.goal_toggle = false;
    ui.toast = "已删除任务".into();
}

/// Tasks 页 Enter：预约行或定时来源的任务 → 打开 Cron 页。返回 true = 已处理。
pub(super) fn enter_key(ui: &mut UiState) -> bool {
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

/// 跳到 Tasks 页并选中任务（Cron 页 Enter）。
pub(super) fn open_task(ui: &mut UiState, id: &str) {
    set_page(ui, Page::Tasks);
    ui.tasks.set_agent(None);
    ui.tasks.device = None;
    ui.tasks.pending_filter = 0;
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
    ui.tasks.hits.clear();
}

pub(super) fn toggle_evidence(ui: &mut UiState) {
    if !ui
        .tasks
        .hits
        .iter()
        .any(|(_, action)| matches!(action, Action::ToggleEvidence))
    {
        return;
    }
    ui.tasks.expanded_evidence = if ui.tasks.expanded_evidence == ui.tasks.selected {
        None
    } else {
        ui.tasks.selected.clone()
    };
    ui.tasks.hits.clear();
}

fn set_pending_filter(ui: &mut UiState, index: usize) {
    if ui.tasks.pending_filter == index {
        return;
    }
    ui.tasks.pending_filter = index;
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
        .filter(|task| matches_target(ui, task))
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
    ui.tasks.expanded_evidence = None;
    ui.tasks.goal_toggle = false;
    ui.tasks.answer_focus = None;
    ui.tasks.hits.clear();
    ui.toast = format!(
        "待开始 · {}（点击 Tab 筛选，全部恢复本组）",
        PENDING_FILTERS[ui.tasks.pending_filter].0
    );
}

fn set_device_filter(ui: &mut UiState, device: Option<String>) {
    ui.tasks.device = device;
    ui.tasks.set_agent(ui.tasks.agent.clone());
}

#[cfg(test)]
pub(super) fn click(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
) -> bool {
    click_modified(ui, net, x, y, KeyModifiers::NONE)
}

pub(super) fn click_modified(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
    modifiers: KeyModifiers,
) -> bool {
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
                    1 => Page::Tasks,
                    _ => Page::Cron,
                },
            );
            return true;
        }
    }
    if ui.tasks.page == Page::Cron {
        return super::cron::click(ui, x, y) || ui.tasks.page_area.contains((x, y).into());
    }
    let action = ui
        .tasks
        .hits
        .iter()
        .find(|(rect, _)| rect.contains((x, y).into()))
        .map(|(_, action)| action.clone());
    match action {
        Some(Action::Filter(agent)) => ui.tasks.set_agent(agent),
        Some(Action::DeviceFilter(device)) => set_device_filter(ui, device),
        Some(Action::PendingFilter(index)) => set_pending_filter(ui, index),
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
                ui.toast = format!("已选 {} 项；Cmd+G 合并，Esc 清空", ui.tasks.marked.len());
            } else {
                ui.tasks.marked.clear();
            }
            ui.tasks.answer_focus = None;
            ui.tasks.selected = Some(id);
            ui.tasks.delete_confirm = None;
            ui.tasks.detail_scroll = 0;
            ui.tasks.expanded_goal = None;
            ui.tasks.expanded_evidence = None;
            ui.tasks.goal_toggle = false;
        }
        Some(Action::ToggleGoal) => toggle_goal(ui),
        Some(Action::ToggleEvidence) => toggle_evidence(ui),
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
        Some(Action::MergeGoal(_) | Action::MergeSubmit | Action::MergeCancel) => {}
        None => return ui.tasks.page == Page::Tasks && ui.tasks.page_area.contains((x, y).into()),
    }
    true
}

pub(super) fn wheel(ui: &mut UiState, x: u16, y: u16, kind: MouseEventKind) -> bool {
    if ui.tasks.page != Page::Tasks {
        return false;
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
    let device_bar = ui.tasks.device_bar.contains((x, y).into());
    if device_bar || ui.tasks.agent_bar.contains((x, y).into()) {
        let (targets, active) = if device_bar {
            (&ui.tasks.devices, &ui.tasks.device)
        } else {
            (&ui.tasks.agents, &ui.tasks.agent)
        };
        let selected = targets
            .iter()
            .position(|target| Some(target) == active.as_ref())
            .map_or(0, |index| index + 1);
        let next = match kind {
            MouseEventKind::ScrollDown => (selected + 1).min(targets.len()),
            MouseEventKind::ScrollUp => selected.saturating_sub(1),
            _ => return true,
        };
        if next != selected {
            let target = next.checked_sub(1).map(|index| targets[index].clone());
            if device_bar {
                set_device_filter(ui, target);
            } else {
                ui.tasks.set_agent(target);
            }
        }
        return true;
    }
    if ui.tasks.pending_bar.contains((x, y).into()) {
        let shown = ui.tasks.shown();
        let records: Vec<_> = shown
            .iter()
            .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
            .filter(|task| matches_target(ui, task))
            .collect();
        let filters = State::pending_filters(&records);
        let selected = filters
            .iter()
            .position(|index| *index == ui.tasks.pending_filter)
            .unwrap_or(0);
        let next = match kind {
            MouseEventKind::ScrollDown => (selected + 1).min(filters.len() - 1),
            MouseEventKind::ScrollUp => selected.saturating_sub(1),
            _ => return true,
        };
        set_pending_filter(ui, filters[next]);
        return true;
    }
    let (value, max) = if ui.tasks.detail.contains((x, y).into()) {
        (&mut ui.tasks.detail_scroll, ui.tasks.detail_max)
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
    if ui.tasks.page != Page::Tasks {
        return;
    }
    let shown = ui.tasks.shown();
    let records: Vec<_> = shown
        .iter()
        .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
        .filter(|task| matches_target(ui, task))
        .collect();
    let rows = ui.tasks.list_rows(&records);
    let at: Vec<_> = rows
        .iter()
        .enumerate()
        .filter_map(|(row, item)| match item {
            ListRow::Task(index) => Some((*index, row)),
            _ => None,
        })
        .collect();
    if at.is_empty() {
        ui.tasks.selected = None;
        return;
    }
    let current = at
        .iter()
        .position(|(index, _)| Some(&records[*index].id) == ui.tasks.selected.as_ref())
        .unwrap_or(0);
    let len = at.len() as isize;
    let next = ((current as isize + delta) % len + len) % len;
    let (task_index, next_index) = at[next as usize];
    ui.tasks.selected = Some(records[task_index].id.clone());
    ui.tasks.expanded_goal = None;
    ui.tasks.expanded_evidence = None;
    ui.tasks.goal_toggle = false;
    ui.tasks.delete_confirm = None;
    let visible = ui.tasks.list.height.max(1) as usize;
    // 首行留给吸顶标题，选中任务不能滚到标题下面。
    if next_index <= ui.tasks.offset {
        ui.tasks.offset = if next == 0 && next_index < visible {
            0
        } else {
            next_index.saturating_sub(1)
        };
    } else if next_index >= ui.tasks.offset.saturating_add(visible) {
        ui.tasks.offset = next_index.saturating_sub(visible.saturating_sub(1));
    }
    ui.tasks.detail_scroll = 0;
}

pub(super) fn scroll_page(ui: &mut UiState, back: bool) {
    if ui.tasks.list.is_empty() && !ui.tasks.detail.is_empty() {
        let amount = (ui.tasks.detail.height.saturating_sub(2) as usize).max(1);
        ui.tasks.detail_scroll = if back {
            ui.tasks.detail_scroll.saturating_sub(amount)
        } else {
            ui.tasks
                .detail_scroll
                .saturating_add(amount)
                .min(ui.tasks.detail_max)
        };
    } else {
        let amount = (ui.tasks.list.height as usize).max(1);
        ui.tasks.offset = if back {
            ui.tasks.offset.saturating_sub(amount)
        } else {
            ui.tasks
                .offset
                .saturating_add(amount)
                .min(ui.tasks.list_max)
        };
    }
}

pub(super) fn send(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, arg: &str, chat: bool) {
    let result = (|| {
        if ui.name.is_empty() {
            return Err("先起名，再添加任务或对话");
        }
        if !ui.images.is_empty() {
            return Err("/task 和 /chat 暂不接图片，请使用原来的 @ 图片输入");
        }
        if !chat {
            if let Some(msg) = task_command(arg)? {
                net.ok_or("没有发出去，请检查连接")?
                    .try_send(msg)
                    .map_err(|_| "没有发出去，请检查连接")?;
                return Ok(());
            }
        }
        let (arg, device) = if chat {
            (arg, None)
        } else {
            task_device_option(arg)?
        };
        let (arg, options) = if chat {
            (arg, SubmissionOpts::default())
        } else {
            submission_options(arg)?
        };
        let (runner, text, to) = match &ui.view {
            View::Room => {
                if let Some(rest) = arg.strip_prefix('@') {
                    let (runner, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                    (runner.to_string(), text.trim().to_string(), None)
                } else {
                    (RUMI.to_string(), arg.trim().to_string(), None)
                }
            }
            View::Dm(peer) => {
                let prefix = format!("@{peer} ");
                (
                    peer.clone(),
                    arg.strip_prefix(&prefix).unwrap_or(arg).trim().to_string(),
                    Some(peer.clone()),
                )
            }
        };
        if runner.is_empty() || text.is_empty() {
            return Err("用法 /task [@agent] 内容 或 /chat [@agent] 内容");
        }
        let text = if let Some(card) = &options.fix {
            crate::client::send::format_fix_card(&text, card)
        } else {
            text
        };
        let runner = if let Some(device) = device {
            if to.is_some() || runner.contains('/') {
                return Err("--device 仅用于房间任务，不能与设备限定的 @agent 同用");
            }
            crate::protocol::device_agent_target("*", device, &runner)
        } else {
            runner
        };
        let msg = if chat {
            ClientMsg::Talk { text, runner, to }
        } else {
            ClientMsg::Task {
                text,
                runner,
                to,
                priority: options.priority.unwrap_or(crate::jobs::task::AUTO_PRIORITY),
                resources: options.resources,
                depends_on: options.depends_on,
            }
        };
        net.ok_or("没有发出去，请检查连接")?
            .try_send(msg)
            .map_err(|_| "没有发出去，请检查连接")?;
        Ok(())
    })();
    ui.toast = match result {
        Ok(()) => if chat {
            "已发起独立对话"
        } else {
            "已提交任务请求"
        }
        .into(),
        Err(message) => {
            ui.input = format!("/{} {arg}", if chat { "chat" } else { "task" });
            ui.cursor = ui.input.chars().count();
            message.into()
        }
    };
}

fn task_device_option(arg: &str) -> Result<(&str, Option<&str>), &'static str> {
    let arg = arg.trim_start();
    let Some(rest) = arg
        .strip_prefix("--device")
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    else {
        return Ok((arg, None));
    };
    let rest = rest.trim_start();
    let (device, text) = if let Some(rest) = rest.strip_prefix('"') {
        rest.split_once('"').ok_or("--device 设备名缺少结束引号")?
    } else {
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    };
    if device.trim().is_empty() {
        return Err("--device 缺少设备名");
    }
    Ok((text.trim_start(), Some(device)))
}

fn task_command(arg: &str) -> Result<Option<ClientMsg>, &'static str> {
    if let Some(rest) = arg.trim().strip_prefix("continue ") {
        let (id, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if text.trim() == "--text" {
            return Err("继续文本不能为空");
        }
        let text = text
            .trim()
            .strip_prefix("--text ")
            .unwrap_or(text.trim())
            .trim();
        if id.is_empty() {
            return Err("用法 /task continue 完整任务id [--text 文本]");
        }
        return Ok(Some(crate::task_cli::continue_message(
            id,
            "",
            if text.is_empty() { "继续" } else { text },
        )));
    }
    let words: Vec<_> = arg.split_whitespace().collect();
    let Some(verb) = words.first().copied() else {
        return Ok(None);
    };
    let action = match verb {
        "pause" => Some(TaskAction::Pause),
        "stop" => Some(TaskAction::Stop),
        "resume" => Some(TaskAction::Resume),
        "start" => Some(TaskAction::Start),
        "delete" => Some(TaskAction::Delete),
        _ => None,
    };
    if let Some(action) = action {
        let [_, id] = words.as_slice() else {
            return Err("用法 /task pause|stop|resume|start|delete 完整任务id");
        };
        return Ok(Some(ClientMsg::TaskControl {
            id: (*id).into(),
            action,
            from: None,
        }));
    }
    match verb {
        "priority" => {
            let [_, id, value] = words.as_slice() else {
                return Err("用法 /task priority 完整任务id 数值");
            };
            let code = value
                .parse()
                .map_err(|_| "优先级仅支持 P0/P1/P2（输入 0/1/2）")?;
            let priority = crate::jobs::task::priority_from_code(code)
                .ok_or("优先级仅支持 P0/P1/P2（输入 0/1/2）")?;
            Ok(Some(ClientMsg::TaskUpdate {
                id: (*id).into(),
                priority: Some(priority),
                resources: None,
                depends_on: None,
                from: None,
            }))
        }
        "resources" => {
            let [_, id, value] = words.as_slice() else {
                return Err("用法 /task resources 完整任务id 资源1,资源2（- 清空）");
            };
            let resources = if *value == "-" {
                Vec::new()
            } else {
                value.split(',').map(str::to_string).collect()
            };
            Ok(Some(ClientMsg::TaskUpdate {
                id: (*id).into(),
                priority: None,
                resources: Some(resources),
                depends_on: None,
                from: None,
            }))
        }
        "depends_on" => {
            let [_, id, value] = words.as_slice() else {
                return Err("用法 /task depends_on 完整任务id 依赖id1,依赖id2（- 清空）");
            };
            Ok(Some(ClientMsg::TaskUpdate {
                id: (*id).into(),
                priority: None,
                resources: None,
                depends_on: Some(if *value == "-" {
                    Vec::new()
                } else {
                    value.split(',').map(str::to_string).collect()
                }),
                from: None,
            }))
        }
        _ => Ok(None),
    }
}

#[derive(Default)]
struct SubmissionOpts {
    priority: Option<i32>,
    resources: Vec<String>,
    depends_on: Vec<String>,
    fix: Option<crate::client::send::FixCard>,
}

fn submission_options(mut arg: &str) -> Result<(&str, SubmissionOpts), &'static str> {
    let mut options = SubmissionOpts::default();
    let mut task_type = None::<String>;
    let mut phenomenon = None::<String>;
    let mut rule = None::<String>;
    let mut targeted_test = None::<String>;
    let mut files = Vec::<String>::new();
    arg = arg.trim_start();
    while arg.starts_with("--") {
        let (flag, rest) = arg
            .split_once(char::is_whitespace)
            .ok_or("任务选项缺少值")?;
        let rest = rest.trim_start();
        let (value, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        match flag {
            "--priority" => {
                let code = value
                    .parse()
                    .map_err(|_| "优先级仅支持 P0/P1/P2（输入 0/1/2）")?;
                options.priority = Some(
                    crate::jobs::task::priority_from_code(code)
                        .ok_or("优先级仅支持 P0/P1/P2（输入 0/1/2）")?,
                );
            }
            "--resource" if !value.is_empty() => options.resources.push(value.into()),
            "--depends-on" if !value.is_empty() => options.depends_on.push(value.into()),
            "--type" if !value.is_empty() => task_type = Some(value.to_string()),
            "--phenomenon" if !value.is_empty() => phenomenon = Some(value.to_string()),
            "--rule" if !value.is_empty() => rule = Some(value.to_string()),
            "--targeted-test" if !value.is_empty() => targeted_test = Some(value.to_string()),
            "--file" if !value.is_empty() => files.push(value.to_string()),
            _ => {
                return Err(
                    "任务选项仅支持 --priority、--resource、--depends-on、--type fix、--phenomenon、--rule、--targeted-test、--file",
                )
            }
        }
        arg = rest.trim_start();
    }
    if let Some(task_type) = task_type {
        if task_type != "fix" {
            return Err("--type 仅支持 fix");
        }
        let Some(phenomenon) = phenomenon
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            return Err("修复卡缺少 --phenomenon");
        };
        let Some(rule) = rule
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            return Err("修复卡缺少 --rule");
        };
        let Some(targeted_test) = targeted_test
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            return Err("修复卡缺少 --targeted-test");
        };
        let files: Vec<String> = files
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        if files.is_empty() {
            return Err("修复卡缺少 --file（至少一个预计改动文件）");
        }
        for file in &files {
            options.resources.push(format!("file:{file}"));
        }
        options.fix = Some(crate::client::send::FixCard {
            phenomenon,
            rule,
            targeted_test,
            files,
        });
        options.priority = Some(crate::jobs::task::PriorityTier::P1.scheduler_value());
    }
    Ok((arg, options))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Backend, ClientKind, Device, ServerMsg, TodoStatus};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn manual_continue_tui_entry_opens_editable_same_card_draft() {
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-continue-card", "done");
        card.external_links.push(crate::protocol::TaskExternalLink {
            kind: "copilot".into(),
            r#ref: "fictional-session".into(),
            open: "copilot --resume fictional-session".into(),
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
        assert_eq!(ui.input, "/task continue fictional-continue-card --text ");
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            None,
        );
        assert!(ui.input.ends_with("--text c"));
        assert!(task_command("continue fictional-continue-card --text").is_err());
    }

    fn merge_ui() -> (UiState, Terminal<TestBackend>) {
        let mut ui = super::super::tests::sample();
        ui.tasks.page = Page::Tasks;
        let mut first = task("first", "planned");
        first.goal = "完整主题甲\n不能丢的边界".into();
        first.acceptance = vec!["原验收甲".into()];
        first.no_go = vec!["不重启".into()];
        let mut second = task("second", "blocked");
        second.result = "已有进度".into();
        second.acceptance = vec!["原验收乙".into()];
        ui.tasks.sync(vec![first, second]);
        let mut terminal = Terminal::new(TestBackend::new(100, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        (ui, terminal)
    }

    fn merge_click(ui: &mut UiState, id: &str, modifiers: KeyModifiers) {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let rect = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Select(found) if found == id))
            .unwrap()
            .0;
        super::super::input::handle_key(
            ui,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: rect.x,
                row: rect.y,
                modifiers,
            }),
            &mut super::super::input::InputHist::default(),
            None,
            &mut None,
        );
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
    fn task_merge_first_modified_click_includes_current_selection() {
        for modifiers in [KeyModifiers::SUPER, KeyModifiers::CONTROL] {
            let (mut ui, mut terminal) = merge_ui();
            merge_click(&mut ui, "first", KeyModifiers::NONE);
            assert!(ui.tasks.marked.is_empty());
            merge_click(&mut ui, "second", modifiers);
            assert_eq!(ui.tasks.marked, ["first", "second"]);
            assert_eq!(ui.tasks.selected_id(), Some("second"));
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(text(&terminal).matches('✓').count(), 2);

            merge_click(&mut ui, "first", modifiers);
            assert_eq!(ui.tasks.marked, ["second"]);
            merge_click(&mut ui, "second", modifiers);
            assert!(ui.tasks.marked.is_empty());
        }
    }

    #[test]
    fn task_merge_cmd_click_toggles_marks_and_plain_click_resets() {
        let (mut ui, mut terminal) = merge_ui();
        merge_click(&mut ui, "first", KeyModifiers::NONE);
        merge_click(&mut ui, "first", KeyModifiers::SUPER);
        merge_click(&mut ui, "second", KeyModifiers::SUPER);
        assert_eq!(ui.tasks.marked, ["first", "second"]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(text(&terminal).matches('✓').count(), 2);
        merge_click(&mut ui, "first", KeyModifiers::SUPER);
        assert_eq!(ui.tasks.marked, ["second"]);
        merge_click(&mut ui, "first", KeyModifiers::NONE);
        assert!(ui.tasks.marked.is_empty());
        assert_eq!(ui.tasks.selected_id(), Some("first"));
        merge_click(&mut ui, "first", KeyModifiers::CONTROL);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            None,
        );
        assert!(ui.tasks.marked.is_empty());
        assert!(ui.tasks.page == Page::Tasks);
    }

    #[test]
    fn task_merge_cmd_g_submits_ordered_sources_without_chat_or_control() {
        let (mut ui, mut terminal) = merge_ui();
        let original = ui.tasks.records.clone();
        merge_click(&mut ui, "first", KeyModifiers::NONE);
        merge_click(&mut ui, "second", KeyModifiers::SUPER);
        let (tx, mut rx) = mpsc::channel(8);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SUPER),
            Some(&tx),
        );
        assert!(ui.tasks.merge.is_some());
        assert!(rx.try_recv().is_err());
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("选择主题目标"));
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        let ClientMsg::TaskMerge {
            goal,
            sources,
            runner,
            to,
        } = rx.try_recv().unwrap()
        else {
            panic!("must send a structured merge, not a chat message or task control");
        };
        assert_eq!(runner, RUMI);
        assert_eq!(to, None);
        assert_eq!(goal, "完整主题甲\n不能丢的边界");
        assert_eq!(sources, ["first", "second"]);
        assert_eq!(ui.tasks.records, original);
        assert!(ui.tasks.merge.is_none());
        assert!(ui.tasks.marked.is_empty());
        assert!(ui.tasks.page == Page::Current);
        assert!(rx.try_recv().is_err());
        assert!(!ui.want_restart && !ui.want_reload);
    }

    #[test]
    fn task_merge_custom_goal_paste_unicode_edit_and_retry_preserve_chat_draft() {
        let (mut ui, _) = merge_ui();
        ui.tasks.marked = vec!["first".into(), "second".into()];
        ui.input = "未发送草稿".into();
        begin_merge(&mut ui);
        assert!(ui.tasks.merge.is_none());
        assert_eq!(ui.input, "未发送草稿");
        ui.input.clear();
        begin_merge(&mut ui);
        super::super::input::apply_paste(
            &mut ui,
            Ok(super::super::clipboard::Content::Text(
                "新的主题\n乙".into(),
            )),
        );
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            None,
        );
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            None,
        );
        assert_eq!(ui.tasks.merge.as_ref().unwrap().text, "新的主题乙");
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            None,
        );
        assert!(ui.tasks.merge.is_some());
        assert!(ui.toast.contains("检查连接"));
        assert!(ui.input.is_empty());
        let (tx, mut rx) = mpsc::channel(8);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskMerge { goal, .. }
            if goal == "新的主题乙")
        );
    }

    #[test]
    fn task_merge_rejects_missing_sources_and_uses_latest_progress() {
        let (mut ui, _) = merge_ui();
        ui.tasks.marked = vec!["first".into(), "second".into()];
        begin_merge(&mut ui);
        let mut records = ui.tasks.records.clone();
        records
            .iter_mut()
            .find(|task| task.id == "second")
            .unwrap()
            .result = "最新进度".into();
        ui.tasks.sync(records);
        let (tx, mut rx) = mpsc::channel(8);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskMerge { sources, .. }
            if sources == ["first", "second"])
        );
        ui.tasks.page = Page::Tasks;
        ui.tasks.marked = vec!["first".into(), "second".into()];
        begin_merge(&mut ui);
        ui.tasks.sync(vec![task("first", "planned")]);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(ui.tasks.merge.is_some());
        assert!(ui.toast.contains("已失效"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn task_merge_cancel_is_modal_and_repeat_does_not_submit() {
        let (mut ui, mut terminal) = merge_ui();
        ui.tasks.marked = vec!["first".into(), "second".into()];
        begin_merge(&mut ui);
        let (tx, mut rx) = mpsc::channel(8);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        // Existing controls and page tabs cannot execute behind the merge form.
        click(&mut ui, Some(&tx), 1, 0);
        assert!(ui.tasks.page == Page::Tasks);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            Some(&tx),
        );
        assert_eq!(ui.tasks.merge.as_ref().unwrap().text, "d");
        let mut repeat = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        merge_press(&mut ui, repeat, Some(&tx));
        assert!(rx.try_recv().is_err());
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(ui.tasks.merge.is_none());
        assert_eq!(ui.tasks.marked, ["first", "second"]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn task_merge_requires_two_visible_tasks_and_routes_dm_to_its_peer() {
        let (mut ui, _) = merge_ui();
        ui.tasks.marked = vec!["first".into()];
        begin_merge(&mut ui);
        assert!(ui.tasks.merge.is_none());
        ui.tasks.marked.push("second".into());
        ui.view = View::Dm("peer".into());
        begin_merge(&mut ui);
        assert!(ui.tasks.merge.is_none());
        let records = ui
            .tasks
            .records
            .iter()
            .cloned()
            .map(|mut task| {
                task.scope = Scope::Dm;
                task.peer = Some("peer".into());
                task
            })
            .collect();
        ui.tasks.sync(records);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None,
        );
        assert!(ui.tasks.merge.is_some());
        let (tx, mut rx) = mpsc::channel(8);
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskMerge { runner, to: Some(peer), .. }
            if runner == "peer" && peer == "peer")
        );
    }

    #[test]
    fn task_merge_narrow_layout_mouse_goal_and_full_queue_are_safe() {
        let (mut ui, _) = merge_ui();
        ui.tasks.marked = vec!["first".into(), "second".into()];
        begin_merge(&mut ui);
        for (width, height) in [(1, 1), (12, 7), (30, 12), (100, 26)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(ui.tasks.merge.is_some());
        }
        let hit = |ui: &UiState, submit: bool| {
            ui.tasks
                .hits
                .iter()
                .find(|(_, action)| {
                    if submit {
                        matches!(action, Action::MergeSubmit)
                    } else {
                        matches!(action, Action::MergeGoal(1))
                    }
                })
                .unwrap()
                .0
        };
        let goal = hit(&ui, false);
        click(&mut ui, None, goal.x, goal.y);
        assert_eq!(ui.tasks.merge.as_ref().unwrap().choice, 1);
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(ClientMsg::Tasks).unwrap();
        let submit = hit(&ui, true);
        click(&mut ui, Some(&tx), submit.x, submit.y);
        assert!(ui.tasks.merge.is_some());
        assert!(ui.toast.contains("检查连接"));
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::Tasks));
        merge_paste(&mut ui, "  ");
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(ui.toast.contains("填写主题目标"));
        assert!(rx.try_recv().is_err());
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            Some(&tx),
        );
        merge_press(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskMerge { goal, .. }
            if goal == "goal-second")
        );
    }

    #[test]
    fn device_selection_composes_and_renders_offline_target() {
        let mut ui = super::super::tests::sample();
        let (tx, mut rx) = mpsc::channel(4);
        send(
            &mut ui,
            Some(&tx),
            "--device \"fiction indigo\" --priority 1 @fiction-agent task body",
            false,
        );
        let target = crate::protocol::device_agent_target("*", "fiction indigo", "fiction-agent");
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Task { runner, text, .. }
            if runner == target && text == "task body")
        );
        let mut record = task("fiction-queued", "queued");
        record.runner = target;
        record.result = "排队：等待设备 fiction indigo（不改派）".into();
        ui.tasks.sync(vec![record.clone()]);
        assert_eq!(
            task_execution_label(&ui, &record).as_deref(),
            Some("fiction-agent(fiction indigo)")
        );
        ui.tasks.device = Some("fiction indigo".into());
        assert!(matches_target(&ui, &record));
        ui.tasks.device = Some("fiction-copper".into());
        assert!(!matches_target(&ui, &record));
        ui.input.clear();
        begin_compose(&mut ui, false, "fiction-agent".into());
        assert!(ui.input.contains(&crate::protocol::device_agent_target(
            "*",
            "fiction-copper",
            "fiction-agent"
        )));
        ui.input.clear();
        send(
            &mut ui,
            Some(&tx),
            "--device fiction-indigo task body",
            false,
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Task { runner, .. }
            if runner == crate::protocol::device_agent_target("*", "fiction-indigo", RUMI))
        );
        send(&mut ui, Some(&tx), "--device \"unterminated task", false);
        assert!(rx.try_recv().is_err());
        let mut terminal = Terminal::new(TestBackend::new(150, 32)).unwrap();
        set_page(&mut ui, Page::Tasks);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(
            rendered.contains("fiction-agent(fiction indigo)"),
            "{rendered}"
        );
        assert!(rendered.contains("等待设备 fiction indigo"), "{rendered}");
    }

    #[test]
    fn task_submission_options_and_exact_commands_do_not_control_by_inference() {
        let mut ui = super::super::tests::sample();
        let (tx, mut rx) = mpsc::channel(8);
        send(
            &mut ui,
            Some(&tx),
            "--priority 2 --resource project --depends-on upstream --depends-on second @worker change this",
            false,
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Task { text, runner, priority: 0, resources, depends_on, .. }
            if text == "change this" && runner == "worker" && resources == ["project"]
                && depends_on == ["upstream", "second"])
        );
        send(&mut ui, Some(&tx), "@worker auto classify", false);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Task {
                text,
                runner,
                priority,
                ..
            } if text == "auto classify"
                && runner == "worker"
                && priority == crate::jobs::task::AUTO_PRIORITY
        ));
        send(&mut ui, Some(&tx), "priority full-id 2", false);
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskUpdate { id, priority: Some(0), resources: None, .. } if id == "full-id")
        );
        send(&mut ui, Some(&tx), "pause full-id", false);
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskControl { id, action: TaskAction::Pause, .. } if id == "full-id")
        );
        send(&mut ui, Some(&tx), "pause", false);
        assert!(rx.try_recv().is_err());
        send(&mut ui, Some(&tx), "--priority wrong 内容", false);
        assert!(rx.try_recv().is_err());
        send(&mut ui, Some(&tx), "--depends-on", false);
        assert!(rx.try_recv().is_err());
        send(
            &mut ui,
            Some(&tx),
            "--type fix --rule invariant --targeted-test cargo_test --file src/a.rs @worker fix title",
            false,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("--phenomenon"));
        send(
            &mut ui,
            Some(&tx),
            "--type fix --phenomenon 点击无响应 --rule invariant --targeted-test cargo_test --file src/a.rs @worker fix title",
            false,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Task {
                resources, text, ..
            } if resources.contains(&"file:src/a.rs".to_string()) && text.contains("【修复卡】")
        ));
        send(
            &mut ui,
            Some(&tx),
            "depends_on full-id upstream,second",
            false,
        );
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::TaskUpdate {
            id, resources: None, depends_on: Some(dependencies), ..
        } if id == "full-id" && dependencies == ["upstream", "second"]));
        send(&mut ui, Some(&tx), "depends_on full-id -", false);
        assert!(matches!(rx.try_recv().unwrap(), ClientMsg::TaskUpdate {
            depends_on: Some(dependencies), ..
        } if dependencies.is_empty()));
        send(&mut ui, Some(&tx), "depends_on full-id", false);
        assert!(rx.try_recv().is_err());
        assert!(task_command("暂停它").unwrap().is_none());
    }

    #[test]
    fn temporary_title_prefix_renders_and_clears_on_formal_sync() {
        let mut ui = super::super::tests::sample();
        let mut temporary = task("draft", "inflight");
        temporary.title = "[WIP] draft goal".into();
        ui.tasks
            .sync(vec![temporary.clone(), task("formal", "inflight")]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = super::super::tests::frame_text(&terminal);
        assert!(rendered.contains("[WIP] draft goal"));
        assert!(rendered.contains("goal-formal"));
        assert!(!rendered.contains("[WIP] goal-formal"));
        temporary.title = "draft goal".into();
        ui.tasks.sync(vec![temporary, task("formal", "inflight")]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = super::super::tests::frame_text(&terminal);
        assert!(rendered.contains("draft goal"));
        assert!(!rendered.contains("[WIP]"));
    }

    #[test]
    fn wip_only_queued_stays_pending_without_changing_execution() {
        use super::super::task_view::{group, list_status, GROUPS};

        for status in ["queued", "inflight", "running", "tool-wait"] {
            let mut ui = super::super::tests::sample();
            let mut draft = task("draft", status);
            draft.title = "[WIP] draft goal".into();
            draft.queue_order = 1;
            let records = vec![
                task("formal", "inflight"),
                draft.clone(),
                task("queued", "queued"),
            ];
            let snapshot = serde_json::to_string(&ServerMsg::Tasks {
                tasks: records.clone(),
                pool: None,
            })
            .unwrap();
            let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
            for reconnect in [false, true] {
                if reconnect {
                    ui = super::super::tests::sample();
                }
                super::super::net_apply::apply_server(
                    &mut ui,
                    serde_json::from_str(&snapshot).unwrap(),
                );
                set_page(&mut ui, Page::Tasks);
                let shown = ui.tasks.shown();
                assert_eq!(
                    shown
                        .iter()
                        .map(|task| task.id.as_str())
                        .collect::<Vec<_>>(),
                    if status == "queued" {
                        vec!["formal", "draft", "queued"]
                    } else {
                        vec!["draft", "formal", "queued"]
                    }
                );
                assert_eq!(
                    shown
                        .iter()
                        .filter(|task| group(list_status(task)) == group("planned"))
                        .count(),
                    if status == "queued" { 2 } else { 1 }
                );
                assert_eq!(
                    shown
                        .iter()
                        .filter(|task| group(list_status(task)) == group("inflight"))
                        .count(),
                    if status == "queued" { 1 } else { 2 }
                );
                assert_eq!(shown[if status == "queued" { 1 } else { 0 }], draft);
                terminal
                    .draw(|f| super::super::frame::draw(f, &mut ui))
                    .unwrap();
                let list = ui.tasks.list;
                let buffer = terminal.backend().buffer();
                let mut section = None;
                let mut found = false;
                for y in list.y..list.bottom() {
                    let mut row = String::new();
                    let mut x = list.x;
                    while x < list.right() {
                        let symbol = buffer[(x, y)].symbol();
                        row.push_str(symbol);
                        x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
                    }
                    for name in GROUPS {
                        if row.contains(name) {
                            section = Some(name);
                        }
                    }
                    if row.contains("[WIP] draft goal") {
                        assert_eq!(
                            section,
                            Some(if status == "queued" {
                                "待开始"
                            } else {
                                "运行中"
                            })
                        );
                        found = true;
                    }
                }
                assert!(found);
                move_selection(&mut ui, 1);
                assert_eq!(
                    ui.tasks.selected_id(),
                    Some(if status == "queued" {
                        "draft"
                    } else {
                        "formal"
                    })
                );
                move_selection(&mut ui, 1);
                assert_eq!(ui.tasks.selected_id(), Some("queued"));
            }
            ui.tasks.sync(vec![draft.clone()]);
            terminal
                .draw(|f| super::super::frame::draw(f, &mut ui))
                .unwrap();
            let rendered = text(&terminal);
            assert_eq!(rendered.contains("待开始"), status == "queued");
            assert_eq!(rendered.contains("运行中"), status != "queued");
            draft.title = "draft goal".into();
            draft.queue_order = 0;
            ui.tasks.sync(vec![draft.clone(), task("queued", "queued")]);
            assert_eq!(group(list_status(&draft)), group(status));
            terminal
                .draw(|f| super::super::frame::draw(f, &mut ui))
                .unwrap();
            assert_eq!(text(&terminal).contains("运行中"), status != "queued");
            assert_eq!(
                ui.tasks.records().iter().find(|task| task.id == "draft"),
                Some(&draft)
            );
            assert_eq!(
                super::super::task_view::toggle_action(&draft.status),
                Ok(if status == "queued" {
                    TaskAction::Start
                } else {
                    TaskAction::Pause
                })
            );
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn wip_marker_does_not_hide_blocked_paused_or_finished_states() {
        use super::super::task_view::{group, list_status};

        for status in ["planned", "blocked", "paused", "accepted", "error"] {
            let mut draft = task("draft", status);
            draft.title = "[WIP] draft goal".into();
            assert_eq!(list_status(&draft), status);
            assert_eq!(group(list_status(&draft)), group(status));
        }
    }

    #[test]
    fn title_snapshots_refresh_both_panes_and_reconnect_without_losing_selection() {
        let mut ui = super::super::tests::sample();
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        for title in ["title-A", "title-B", "title-C"] {
            let mut record = task("renamed", "inflight");
            record.title = title.into();
            record.goal = format!("{title}\noriginal request\nadditional requirement");
            let snapshot = ServerMsg::Tasks {
                tasks: vec![record],
                pool: None,
            };
            let encoded = serde_json::to_string(&snapshot).unwrap();
            super::super::net_apply::apply_server(&mut ui, serde_json::from_str(&encoded).unwrap());
            set_page(&mut ui, Page::Tasks);
            if title == "title-A" {
                ui.tasks.selected = Some("renamed".into());
            }
            assert_eq!(ui.tasks.selected_id(), Some("renamed"));
            assert_eq!(ui.tasks.selected_task().unwrap().title, title);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let rendered = text(&terminal);
            assert_eq!(rendered.matches(title).count(), 2, "{rendered}");
            assert!(!rendered.contains("goal-renamed"));
            assert!(rendered.contains("additional requirement"));

            let mut reconnected = super::super::tests::sample();
            super::super::net_apply::apply_server(
                &mut reconnected,
                serde_json::from_str(&encoded).unwrap(),
            );
            set_page(&mut reconnected, Page::Tasks);
            reconnected.tasks.selected = Some("renamed".into());
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut reconnected))
                .unwrap();
            let rendered = text(&terminal);
            assert_eq!(rendered.matches(title).count(), 2, "{rendered}");
            assert!(rendered.contains("additional requirement"));
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn iteration_snapshots_render_counter_only_in_detail_after_reconnect() {
        for progress in [
            Some(crate::protocol::TaskIteration {
                current: 40,
                total: Some(6),
                budget: 4,
            }),
            Some(crate::protocol::TaskIteration {
                current: 33,
                ..Default::default()
            }),
            None,
        ] {
            let mut record = task("counter", "blocked");
            record.iteration = progress;
            let encoded = serde_json::to_string(&ServerMsg::Tasks {
                tasks: vec![record],
                pool: None,
            })
            .unwrap();
            let mut ui = super::super::tests::sample();
            let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
            for round in 0..3 {
                if round == 2 {
                    ui = super::super::tests::sample();
                }
                super::super::net_apply::apply_server(
                    &mut ui,
                    serde_json::from_str(&encoded).unwrap(),
                );
                set_page(&mut ui, Page::Tasks);
                ui.tasks.selected = Some("counter".into());
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let rendered = text(&terminal);
                let list = ui.tasks.list;
                let buffer = terminal.backend().buffer();
                let list_text: String = (list.y..list.bottom())
                    .flat_map(|y| (list.x..list.right()).map(move |x| buffer[(x, y)].symbol()))
                    .collect();
                if let Some(progress) = progress {
                    let label = format!("[R{}]", progress.current);
                    assert_eq!(rendered.matches(&label).count(), 1, "{rendered}");
                    assert!(!list_text.contains(&label), "{list_text}");
                    assert!(!rendered.contains(&progress.label()), "{rendered}");
                    assert!(ui.selectable_lines[0].starts_with(&format!("{label} goal-counter")));
                } else {
                    assert!(!rendered.contains("轮"), "{rendered}");
                    assert_eq!(ui.selectable_lines[0], "goal-counter · blocked");
                }
                assert!(!ui.want_restart && !ui.want_reload);
            }
        }
    }

    #[test]
    fn goal_header_wraps_with_styles_and_copy_text_after_round_updates() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use ratatui::style::Modifier;

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                for width in [60, 80, 120] {
                    let mut ui = super::super::tests::sample();
                    ui.palette = Palette::resolve(theme, level);
                    let mut terminal = Terminal::new(TestBackend::new(width, 45)).unwrap();
                    for (round, title) in [
                        (0, "无轮次摘要".to_string()),
                        (1, "短摘要".to_string()),
                        (9, "长摘要完整保留".repeat(12)),
                        (10, "多行摘要\n第二行摘要".to_string()),
                        (11, String::new()),
                    ] {
                        let mut record = task("header", "inflight");
                        record.title = title.clone();
                        record.goal = if title.is_empty() {
                            "正文完整保留".into()
                        } else {
                            format!("{title}\n\n正文完整保留")
                        };
                        record.iteration = (round > 0).then_some(crate::protocol::TaskIteration {
                            current: round,
                            total: None,
                            budget: 1,
                        });
                        super::super::net_apply::apply_server(
                            &mut ui,
                            ServerMsg::Tasks {
                                tasks: vec![record.clone()],
                                pool: None,
                            },
                        );
                        set_page(&mut ui, Page::Tasks);
                        ui.tasks.selected = Some("header".into());
                        ui.tasks.expanded_goal = Some("header".into());
                        terminal
                            .draw(|frame| super::super::frame::draw(frame, &mut ui))
                            .unwrap();
                        let prefix = if round > 0 {
                            format!("[R{round}] ")
                        } else {
                            String::new()
                        };
                        assert!(ui.selectable_lines[0].starts_with(&prefix));
                        let copied = ui.selectable_lines.join("\n");
                        let unwrapped = copied.replace('\n', "");
                        assert!(
                            unwrapped.starts_with(&format!("{prefix}{}", title.replace('\n', ""))),
                            "{copied}"
                        );
                        assert!(copied.contains("正文完整保留"), "{copied}");
                        if let Some(iteration) = record.iteration {
                            assert!(!copied.contains(&iteration.label()));
                        }
                        assert_eq!(
                            ui.tasks.selected_task().unwrap().iteration,
                            record.iteration,
                        );
                        if round <= 1 && width == 120 {
                            assert_eq!(
                                ui.selectable_lines[0],
                                format!("{prefix}{title} · inflight")
                            );
                            let (x, y) = ui.transcript_origin;
                            let buffer = terminal.backend().buffer();
                            assert_eq!(
                                buffer[(x, y)].fg,
                                if round > 0 {
                                    ui.palette.mist
                                } else {
                                    ratatui::style::Color::Reset
                                }
                            );
                            assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
                            let title_x = x + Line::raw(&prefix).width() as u16;
                            assert!(buffer[(title_x, y)].modifier.contains(Modifier::BOLD));
                            assert_eq!(buffer[(title_x, y)].fg, ratatui::style::Color::Reset);
                        }
                        assert!(!ui.want_restart && !ui.want_reload);
                    }
                }
            }
        }
    }

    #[test]
    fn blocked_group_count_tracks_scope_executor_and_snapshot_updates() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};

        let name = super::super::task_view::GROUPS[super::super::task_view::group("blocked")];
        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for width in [32, 120] {
                let mut ui = super::super::tests::sample();
                ui.palette = Palette::resolve(theme, ColorLevel::TrueColor);
                let mut records: Vec<_> = (0..12)
                    .map(|index| task(&format!("blocked-{index}"), "blocked"))
                    .collect();
                let mut helper = task("helper", "blocked");
                helper.runner = "helper".into();
                records.push(helper);
                let mut dm = task("dm", "blocked");
                dm.scope = Scope::Dm;
                dm.peer = Some("bob".into());
                records.push(dm);
                records.push(task("running", "inflight"));
                records.push(task("queued", "queued"));
                ui.tasks.sync(records.clone());
                set_page(&mut ui, Page::Tasks);
                ui.tasks.pane_mode = PaneMode::ListOnly;
                let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
                for (view, agent, expected) in [
                    (View::Room, None, 13),
                    (View::Room, Some("worker"), 12),
                    (View::Dm("bob".into()), None, 1),
                ] {
                    ui.view = view;
                    ui.tasks.set_agent(agent.map(str::to_string));
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    assert!(text(&terminal).contains(&format!("{name} {expected}")));
                }
                ui.view = View::Room;
                ui.tasks.set_agent(Some("worker".into()));
                for remaining in [2, 1, 0] {
                    for (index, record) in records[..12].iter_mut().enumerate() {
                        record.status = if index < remaining {
                            "blocked"
                        } else {
                            "inflight"
                        }
                        .into();
                    }
                    super::super::net_apply::apply_server(
                        &mut ui,
                        ServerMsg::Tasks {
                            tasks: records.clone(),
                            pool: None,
                        },
                    );
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let list = ui.tasks.list;
                    let buffer = terminal.backend().buffer();
                    let rendered = text(&terminal)
                        .lines()
                        .skip(list.y as usize)
                        .take(list.height as usize)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if remaining == 0 {
                        assert!(!rendered.contains(name), "{rendered}");
                    } else {
                        assert!(
                            rendered.contains(&format!("{name} {remaining}")),
                            "{rendered}"
                        );
                        assert_eq!(buffer[(list.x + 2, list.y)].fg, ui.palette.dim);
                    }
                }
                assert!(!ui.want_restart && !ui.want_reload);
            }
        }
    }

    #[test]
    fn pending_tasks_show_hub_order_priority_and_resources() {
        let mut ui = super::super::tests::sample();
        let mut first = task("first", "queued");
        first.queue_order = 2;
        first.priority = 1;
        let mut high = task("high", "queued");
        high.queue_order = 1;
        high.priority = 12;
        high.resources = vec!["project".into()];
        ui.tasks.sync(vec![
            task("running", "inflight"),
            task("paused", "paused"),
            first,
            task("done", "accepted"),
            task("planned", "planned"),
            high,
            task("tool", "tool-wait"),
            task("blocked", "blocked"),
        ]);
        ui.tasks.bookings = vec![task("booking", "scheduled")];
        let shown = ui.tasks.shown();
        assert_eq!(
            shown
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            [
                "blocked", "running", "tool", "high", "first", "paused", "planned", "booking",
                "done"
            ]
        );
        assert_eq!(shown[3].priority, 12);
        assert_eq!(shown[4].priority, 1);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert_eq!(ui.tasks.selected.as_deref(), Some("blocked"));
        assert!(text.find("待决").unwrap() < text.find("运行中").unwrap());
        assert!(text.find("运行中").unwrap() < text.find("待开始").unwrap());
        assert!(text.contains("待决 1"), "{text}");
        ui.tasks.selected = Some("high".into());
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let text = super::super::tests::frame_text(&terminal);
        assert!(text.contains("#1 P0"));
        assert!(text.contains("#2 P1"));
        assert!(text.contains("优先级 P0（阻塞问题）"));
        assert!(text.contains("计划执行"));
        assert!(text.contains("资源：project"));
        for priority in [0, 9, 10, -5, i32::MIN, i32::MAX] {
            ui.tasks
                .records
                .iter_mut()
                .find(|task| task.id == "high")
                .unwrap()
                .priority = priority;
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let text = super::super::tests::frame_text(&terminal);
            let tier = crate::jobs::task::tier_from_priority(priority);
            assert!(text.contains(&format!("#1 {}", tier.code())), "{text}");
            assert!(
                text.contains(&format!("优先级 {}（{}）", tier.code(), tier.note())),
                "{text}"
            );
        }
    }

    #[test]
    fn pending_tasks_always_show_priority_in_list() {
        for status in ["queued", "planned", "scheduled", "paused", "cancelled"] {
            for (priority, badge) in [(12, "P0"), (1, "P1"), (0, "P2")] {
                for queue_order in [0, 2] {
                    for width in [80, 120] {
                        let mut ui = super::super::tests::sample();
                        let mut pending = task("pending", status);
                        pending.priority = priority;
                        pending.queue_order = queue_order;
                        let mut wip = task("wip", "queued");
                        wip.title = "[WIP] draft".into();
                        ui.tasks.sync(vec![pending, wip]);
                        ui.tasks.sync_crons(vec![crate::protocol::CronItem {
                            id: "booking".into(),
                            name: "booking".into(),
                            runner: "worker".into(),
                            enabled: true,
                            next_run: crate::protocol::now_ms() as i64 + 60_000,
                            ..Default::default()
                        }]);
                        set_page(&mut ui, Page::Tasks);
                        let before = ui.tasks.shown();
                        let mut terminal = Terminal::new(TestBackend::new(width, 35)).unwrap();
                        terminal
                            .draw(|frame| super::super::frame::draw(frame, &mut ui))
                            .unwrap();
                        let list = ui.tasks.list;
                        let rendered = text(&terminal)
                            .lines()
                            .skip(list.y as usize)
                            .take(list.height as usize)
                            .map(|line| {
                                line.chars()
                                    .skip(list.x as usize)
                                    .take(list.width as usize)
                                    .collect::<String>()
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let prefix = if queue_order > 0 {
                            format!("#{queue_order} {badge}")
                        } else {
                            badge.to_string()
                        };
                        assert!(
                            rendered.contains(&format!("{prefix} [0.4KB] goal")),
                            "{status}, {priority}, {queue_order}, {width}: {rendered}"
                        );
                        assert!(rendered.contains("P2 [0.4KB] [WIP]"), "{rendered}");
                        assert!(rendered.contains("预约"), "{rendered}");
                        assert!(!rendered.contains("#0"), "{rendered}");
                        assert_eq!(ui.tasks.shown(), before);
                        assert!(!ui.want_restart && !ui.want_reload);
                    }
                }
            }
        }
    }

    #[test]
    fn running_tasks_sort_stably_by_priority_then_creation_across_refreshes() {
        let mut ui = super::super::tests::sample();
        let mut records: Vec<_> = [
            ("low", "inflight", i32::MIN, 1),
            ("newer", "running", 1, 30),
            ("tie-b", "tool-wait", 1, 20),
            ("tie-a", "waiting", 1, 20),
            ("older", "inflight", 1, 10),
            ("high", "running", i32::MAX, 100),
        ]
        .into_iter()
        .map(|(id, status, priority, created_ms)| {
            let mut record = task(id, status);
            record.priority = priority;
            record.created_ms = created_ms;
            record
        })
        .collect();
        set_page(&mut ui, Page::Tasks);
        ui.tasks.selected = Some("tie-b".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        for refresh in 0..6 {
            records.rotate_left(1);
            records.reverse();
            for (index, record) in records.iter_mut().enumerate() {
                record.updated_ms = (refresh * 100 + index) as u64;
                record.queue_order = (index + 1) as u64;
                record.status = ["inflight", "running", "tool-wait", "waiting"][index % 4].into();
            }
            ui.tasks.sync(records.clone());
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let expected = ["high", "older", "tie-a", "tie-b", "newer", "low"];
            assert_eq!(
                ui.tasks
                    .records
                    .iter()
                    .map(|task| task.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                ui.tasks
                    .shown()
                    .iter()
                    .map(|task| task.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(ui.tasks.selected_id(), Some("tie-b"));
            let rendered = area_text(&terminal, ui.tasks.list);
            for pair in expected.windows(2) {
                assert!(
                    rendered.find(&format!("goal-{}", pair[0])).unwrap()
                        < rendered.find(&format!("goal-{}", pair[1])).unwrap(),
                    "{rendered}"
                );
            }
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn running_tasks_from_older_hub_have_deterministic_order() {
        let mut state = State::default();
        let mut records: Vec<_> = ["b", "a"]
            .into_iter()
            .map(|id| {
                let mut value = serde_json::to_value(task(id, "inflight")).unwrap();
                value.as_object_mut().unwrap().remove("created_ms");
                serde_json::from_value::<Task>(value).unwrap()
            })
            .collect();
        for _ in 0..2 {
            records.reverse();
            state.sync(records.clone());
            assert_eq!(
                state
                    .shown()
                    .iter()
                    .map(|task| task.id.as_str())
                    .collect::<Vec<_>>(),
                ["a", "b"]
            );
        }
    }

    #[test]
    fn running_tasks_show_same_priority_badge_as_pending_tasks() {
        for status in ["inflight", "running", "tool-wait"] {
            for (priority, badge) in [(12, "P0"), (1, "P1"), (0, "P2")] {
                let mut ui = super::super::tests::sample();
                let mut active = task("active", status);
                active.priority = priority;
                let mut pending = task("pending", "queued");
                pending.priority = priority;
                pending.queue_order = 1;
                ui.tasks.sync(vec![active, pending]);
                set_page(&mut ui, Page::Tasks);
                let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let text = super::super::tests::frame_text(&terminal);
                assert!(
                    text.contains(&format!("{badge} [0.4KB] goal-active")),
                    "{status}: {text}"
                );
                assert!(
                    text.contains(&format!("#1 {badge} [0.4KB] goal-pending")),
                    "{status}: {text}"
                );
                assert!(!text.contains("#0"), "{status}: {text}");
            }
        }
    }

    #[test]
    fn blocked_tasks_stay_first_without_changing_group_order_or_queue_metadata() {
        let mut state = State::default();
        let mut queued = task("queued", "queued");
        queued.queue_order = 1;
        queued.priority = 12;
        queued.resources = vec!["project".into()];
        let records = vec![
            task("running-first", "inflight"),
            task("blocked-first", "blocked"),
            queued,
            task("paused", "paused"),
            task("blocked-second", "blocked"),
            task("running-second", "tool-wait"),
        ];
        let expected = [1, 4, 0, 5, 2, 3]
            .map(|index| records[index].clone())
            .to_vec();
        for _ in 0..2 {
            state.sync(records.clone());
            assert_eq!(state.records, expected);
            assert_eq!(state.shown(), expected);
        }
        let mut resumed = records;
        resumed[1].status = "inflight".into();
        state.sync(resumed.clone());
        let expected = [4, 1, 0, 5, 2, 3]
            .map(|index| resumed[index].clone())
            .to_vec();
        assert_eq!(state.shown(), expected);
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
            iteration: None,
        }
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        super::super::tests::frame_text(terminal)
    }

    fn area_text(terminal: &Terminal<TestBackend>, area: Rect) -> String {
        let buffer = terminal.backend().buffer();
        (area.y..area.bottom())
            .flat_map(|y| (area.x..area.right()).map(move |x| buffer[(x, y)].symbol()))
            .collect()
    }

    #[test]
    fn detail_layout_cache_hits_without_content_change() {
        use std::time::Instant;
        let mut ui = super::super::tests::sample();
        ui.tasks.page = Page::Tasks;
        let mut record = task("cache-hit", "blocked");
        record.goal = format!("缓存命中样本\n{}", "虚构执行全文段落\n".repeat(4000));
        ui.tasks.sync(vec![record]);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let start = Instant::now();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let cold = start.elapsed();
        assert_eq!(ui.tasks.detail_cache_full_builds, 1);
        let start = Instant::now();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let warm = start.elapsed();
        assert_eq!(ui.tasks.detail_cache_full_builds, 1);
        assert!(ui.tasks.detail_cache_hits >= 1);
        eprintln!(
            "detail layout benchmark cold={}ms warm={}ms",
            cold.as_millis(),
            warm.as_millis()
        );
    }

    #[test]
    fn detail_layout_incrementally_appends_additions() {
        let cached = vec![
            super::super::task_view::Detail::Head("任务".into()),
            super::super::task_view::Detail::Addition {
                source: "#1".into(),
                job_id: "append".into(),
                round: 1,
                text: "第一段".into(),
                last: true,
            },
        ];
        let current = vec![
            super::super::task_view::Detail::Head("任务".into()),
            super::super::task_view::Detail::Addition {
                source: "#1".into(),
                job_id: "append".into(),
                round: 1,
                text: "第一段".into(),
                last: false,
            },
            super::super::task_view::Detail::Addition {
                source: "#2".into(),
                job_id: "append".into(),
                round: 2,
                text: "第二段".into(),
                last: true,
            },
        ];
        let appended = can_incremental_append_additions(&cached, &current).unwrap();
        assert_eq!(appended.len(), 1);
        assert!(matches!(
            appended[0],
            super::super::task_view::Detail::Addition { ref source, .. } if source == "#2"
        ));
    }

    #[test]
    fn context_bytes_match_cli_json_and_tui_in_every_task_group() {
        let data =
            std::env::temp_dir().join(format!("rumi-context-display-{}", crate::protocol::nid()));
        let mut rec = crate::jobs::task::TaskRecord {
            id: "fiction-orchid".into(),
            title: "fiction-orchid".into(),
            goal: "fiction-orchid".into(),
            runner: "worker".into(),
            scope: "room".into(),
            source: crate::jobs::task::TaskSource {
                from: "alice".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        crate::jobs::task::save(&data, &rec).unwrap();
        crate::jobs::persist(
            &data, &rec.id, "alice", "worker", "queued", &rec.title, "", 1,
        );
        for updated in [false, true] {
            if updated {
                rec.steps.push(crate::protocol::TaskStep {
                    n: 1,
                    title: "fictional new step".into(),
                    ..Default::default()
                });
                crate::jobs::task::save(&data, &rec).unwrap();
            }
            let saved = crate::jobs::task::load(&data, &rec.id).unwrap();
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: 10,
                },
            );
            let projected = crate::jobs::task::view(&data, &rows, "alice")
                .into_iter()
                .find(|task| task.id == rec.id)
                .unwrap();
            let bytes = crate::jobs::context::measured_bytes(&saved);
            assert_eq!(projected.context_bytes, Some(bytes));
            let json = serde_json::to_value(&projected).unwrap();
            assert_eq!(json["context_bytes"].as_u64(), Some(bytes));
            let badge = crate::jobs::context::badge(bytes);
            assert!(crate::task_cli::render_record(&saved).contains(&badge));
            assert!(crate::task_cli::render_list_record(&saved).contains(&badge));
            for status in [
                "planned",
                "queued",
                "inflight",
                "tool-wait",
                "blocked",
                "paused",
                "done",
                "cancelled",
                "failed",
            ] {
                let mut row = projected.clone();
                row.status = status.into();
                let details = super::super::task_view::detail(&row, &row.steps, None, "now");
                assert!(details.iter().any(|line| matches!(
                    line,
                    super::super::task_view::Detail::Meta(value)
                        if value == &format!("上下文 {badge}")
                )));
                for width in [45, 80, 120] {
                    let mut ui = super::super::tests::sample();
                    ui.tasks.sync(vec![row.clone()]);
                    set_page(&mut ui, Page::Tasks);
                    let mut terminal = Terminal::new(TestBackend::new(width, 35)).unwrap();
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let list = ui.tasks.list;
                    let rendered = text(&terminal)
                        .lines()
                        .skip(list.y as usize)
                        .take(list.height as usize)
                        .map(|line| {
                            line.chars()
                                .skip(list.x as usize)
                                .take(list.width as usize)
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        rendered.contains(&format!("{badge} f")),
                        "{status}, {width}: {rendered}"
                    );
                }
            }
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_copy_selection_highlights_bounds_and_restores_without_changing_text() {
        use super::super::{frame, input, InputHist};
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                let mut ui = super::super::tests::sample();
                ui.palette = Palette::resolve(theme, level);
                let mut record = task("copy", "inflight");
                record.goal = "第一行内容\n第二行内容".into();
                ui.tasks.sync(vec![record]);
                set_page(&mut ui, Page::Tasks);
                let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
                terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
                let original = terminal.backend().buffer().clone();
                let original_lines = ui.selectable_lines.clone();
                let (ox, oy) = ui.transcript_origin;
                let row = ui
                    .selectable_lines
                    .iter()
                    .position(|line| line.contains("第一行内容"))
                    .unwrap() as u16;
                let first = (ox + 2, oy + row);
                let last = (ox + 6, first.1 + 1);
                let expected = frame::selected_text(&ui, first, last).unwrap();
                assert!(expected.contains('\n'));
                let mut hist = InputHist::default();
                let mut inflight = None;
                for reverse in [false, true] {
                    let (anchor, end) = if reverse {
                        (last, first)
                    } else {
                        (first, last)
                    };
                    for (kind, (column, row)) in [
                        (MouseEventKind::Down(MouseButton::Left), anchor),
                        (MouseEventKind::Drag(MouseButton::Left), end),
                    ] {
                        input::handle_key(
                            &mut ui,
                            Event::Mouse(MouseEvent {
                                kind,
                                column,
                                row,
                                modifiers: KeyModifiers::NONE,
                            }),
                            &mut hist,
                            None,
                            &mut inflight,
                        );
                    }
                    terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
                    assert_eq!(ui.selectable_lines, original_lines);
                    assert_eq!(frame::selected_text(&ui, anchor, end).unwrap(), expected);
                    let buffer = terminal.backend().buffer();
                    for (x, y) in [
                        first,
                        (ox + ui.transcript_size.0 - 1, first.1),
                        (ox, last.1),
                        (last.0 - 2, last.1),
                    ] {
                        let cell = &buffer[(x, y)];
                        if level == ColorLevel::None {
                            assert!(cell.modifier.contains(Modifier::REVERSED));
                        } else {
                            assert_eq!(cell.bg, ui.palette.accent, "({x}, {y}) {cell:?}");
                            assert_eq!(cell.fg, ui.palette.ink);
                            assert_ne!(cell.fg, cell.bg);
                        }
                    }
                    for point in [(first.0 - 1, first.1), last] {
                        assert_eq!(buffer[point], original[point]);
                    }
                    for kind in [
                        MouseEventKind::Down(MouseButton::Left),
                        MouseEventKind::Up(MouseButton::Left),
                    ] {
                        input::handle_key(
                            &mut ui,
                            Event::Mouse(MouseEvent {
                                kind,
                                column: first.0,
                                row: first.1,
                                modifiers: KeyModifiers::NONE,
                            }),
                            &mut hist,
                            None,
                            &mut inflight,
                        );
                    }
                    assert!(ui.selection_anchor.is_none() && ui.selection_end.is_none());
                    terminal.draw(|f| frame::draw(f, &mut ui)).unwrap();
                    assert_eq!(terminal.backend().buffer(), &original);
                }
            }
        }
    }

    fn confirmation_task(id: &str, question_id: &str) -> Task {
        let mut task = task(id, "blocked");
        task.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: question_id.into(),
                prompt: "确认范围和代价".into(),
                allow_input: true,
                options: vec![
                    crate::protocol::TaskOption {
                        id: "1".into(),
                        label: "仅桌面（推荐）".into(),
                        ..Default::default()
                    },
                    crate::protocol::TaskOption {
                        id: "2".into(),
                        label: "其他范围".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            answer: None,
        });
        task
    }

    #[test]
    fn folded_steps_render_connected_counts_and_keep_hidden_question_interactive() {
        for width in [72, 140] {
            for count in [20, 21, 100] {
                let mut ui = super::super::tests::sample();
                let mut record = confirmation_task("folded", "folded-question");
                record.from = ui.name.clone();
                record.runner = "rumi-bot".into();
                record.steps = (1..=count)
                    .map(|n| crate::protocol::TaskStep {
                        n,
                        title: format!("step-{n:03}"),
                        status: StepStatus::Done,
                        ..Default::default()
                    })
                    .collect();
                record.confirmation.as_mut().unwrap().step = 9;
                ui.tasks.sync(vec![record]);
                open_task(&mut ui, "folded");
                let mut terminal = Terminal::new(TestBackend::new(width, 120)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let shown = text(&terminal);
                let compact: String = shown.chars().filter(|ch| !ch.is_whitespace()).collect();
                if count > 20 {
                    assert!(
                        compact.contains(&format!("│.已折叠{}个步骤", count - 20)),
                        "{shown}"
                    );
                    assert!(!shown.contains("step-009"), "{shown}");
                    let first = shown.find("step-008").unwrap();
                    let gap = shown.find("已折叠").unwrap();
                    let last = shown.find(&format!("step-{:03}", count - 11)).unwrap();
                    assert!(first < gap && gap < last, "{shown}");
                } else {
                    assert!(shown.contains("step-009"), "{shown}");
                    assert!(!shown.contains("已折叠"), "{shown}");
                }
                assert!(
                    compact.contains(&format!("└✓{count}.step-{count:03}")),
                    "{shown}"
                );
                assert_eq!(compact.matches("确认范围和代价").count(), 2, "{shown}");
                focus_answer(&mut ui, 0);
                let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                assert!(ui.tasks.detail_scroll > 0);
                let hit = ui
                    .tasks
                    .hits
                    .iter()
                    .find_map(|(area, action)| {
                        matches!(action, Action::AnswerChoice(0)).then_some(*area)
                    })
                    .unwrap();
                assert!(click(&mut ui, None, hit.x, hit.y));
                focus_answer(&mut ui, 2);
                answer_paste(&mut ui, "保留入口");
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                assert!(ui
                    .tasks
                    .hits
                    .iter()
                    .any(|(_, action)| matches!(action, Action::AnswerInput)));
                let (tx, mut rx) = mpsc::channel(4);
                answer_key_event(
                    &mut ui,
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    Some(&tx),
                );
                let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
                    panic!("wrong message")
                };
                assert_eq!(answer.task_id, "folded");
                assert_eq!(answer.question_id, "folded-question");
                assert_eq!(answer.choice.as_deref(), Some("1"));
                assert_eq!(answer.text, "保留入口");
                assert!(rx.try_recv().is_err());
                assert!(!ui.want_restart && !ui.want_reload);
            }
        }
    }

    #[test]
    fn step_dots_align_and_only_folded_hint_has_blank_rows() {
        for width in [48, 72, 140] {
            for count in [1, 19, 20, 21, 22, 100, 1000] {
                let mut ui = super::super::tests::sample();
                let mut record = task("dots", "done");
                record.runner = "rumi-bot".into();
                record.steps = (1..=count)
                    .map(|n| crate::protocol::TaskStep {
                        n,
                        title: format!("step-{n:04}"),
                        summary: format!("summary-{n:04} {}\ncontinued-{n:04}", "中文".repeat(12)),
                        status: StepStatus::Done,
                        ..Default::default()
                    })
                    .collect();
                let original = record.steps.clone();
                ui.tasks.sync(vec![record]);
                open_task(&mut ui, "dots");
                let mut terminal = Terminal::new(TestBackend::new(width, 600)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let rows = &ui.selectable_lines;
                let start = rows
                    .iter()
                    .position(|row| row.contains("step-0001"))
                    .unwrap();
                let end = rows
                    .iter()
                    .position(|row| row.contains(&format!("continued-{count:04}")))
                    .unwrap();
                let dot_column = 4 + count.to_string().len().max(2);
                let spacer = format!("│ {}.", " ".repeat(dot_column - 2));
                let folded = rows.iter().position(|row| row.contains("已折叠"));
                let after_folded = (count > 20).then(|| {
                    rows.iter()
                        .position(|row| row.contains(&format!("step-{:04}", count - 11)))
                        .unwrap()
                });
                for (index, row) in rows.iter().enumerate().take(end + 1).skip(start) {
                    if folded.is_some_and(|folded| index + 1 == folded)
                        || after_folded.is_some_and(|next| index + 1 == next)
                    {
                        assert_eq!(row.trim_end(), spacer, "{width}/{count}: {row:?}");
                        continue;
                    }
                    if row.contains("step-") || row.contains("已折叠") {
                        let dot = row
                            .find('.')
                            .unwrap_or_else(|| panic!("{width}/{count}: {row:?}"));
                        assert_eq!(
                            unicode_width::UnicodeWidthStr::width(&row[..dot]),
                            dot_column,
                            "{width}/{count}: {row:?}"
                        );
                    } else {
                        assert!(
                            row.starts_with(&format!("│ {}", " ".repeat(dot_column)))
                                || row.starts_with(&format!("  {}", " ".repeat(dot_column))),
                            "{width}/{count}: {row:?}"
                        );
                    }
                }
                if let Some(folded) = folded {
                    let body = rows[folded].find("已折叠").unwrap();
                    assert_eq!(
                        unicode_width::UnicodeWidthStr::width(&rows[folded][..body]),
                        dot_column + 2,
                        "{width}/{count}: {:?}",
                        rows[folded]
                    );
                }
                assert_eq!(
                    rows[start..=end]
                        .iter()
                        .filter(|row| row.trim_end() == spacer)
                        .count(),
                    if count > 20 { 2 } else { 0 },
                    "{width}/{count}"
                );
                assert!(
                    rows[start..=end]
                        .iter()
                        .all(|row| !matches!(row.trim(), "" | "│")),
                    "{width}/{count}"
                );
                let visible_steps = rows.iter().filter(|row| row.contains("step-")).count();
                assert_eq!(visible_steps, count.min(20) as usize);
                if count > 1 {
                    let last = rows
                        .iter()
                        .position(|row| row.contains(&format!("step-{count:04}")))
                        .unwrap();
                    assert!(
                        rows[last - 1].contains(&format!("continued-{:04}", count - 1)),
                        "{width}/{count}: {:?}",
                        rows[last - 1]
                    );
                }
                assert_eq!(
                    rows.iter().filter(|row| row.contains("已折叠")).count(),
                    usize::from(count > 20)
                );
                assert_eq!(ui.tasks.records[0].steps, original);
                assert!(!ui.want_restart && !ui.want_reload);
            }
        }
    }

    #[test]
    fn confirmation_controls_align_with_question_and_wrap_inside_origin_step() {
        for step in [0, 1, 2] {
            for width in [72, 140] {
                let mut ui = super::super::tests::sample();
                let mut record = confirmation_task("a", "qa");
                if step > 0 {
                    record.steps = (1..=2)
                        .map(|n| crate::protocol::TaskStep {
                            n,
                            title: format!("step-{n}"),
                            ..Default::default()
                        })
                        .collect();
                }
                let confirmation = record.confirmation.as_mut().unwrap();
                confirmation.step = step;
                confirmation.question.prompt = "裁决问题".into();
                confirmation.question.options[0].label =
                    format!("{}\n{}", "乙".repeat(35), "C".repeat(60));
                ui.tasks.sync(vec![record]);
                open_task(&mut ui, "a");
                focus_answer(&mut ui, 2);
                answer_paste(&mut ui, &format!("{}\n{}", "甲".repeat(45), "B".repeat(95)));
                let mut terminal = Terminal::new(TestBackend::new(width, 120)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let shown = text(&terminal);
                let area = ui.tasks.detail;
                let buffer = terminal.backend().buffer();
                let body_x = area.x + 8;
                let question_y = (area.y..area.bottom())
                    .find(|y| buffer[(body_x, *y)].symbol() == "裁")
                    .unwrap();
                let prefix: Vec<_> = (area.x..body_x)
                    .map(|x| buffer[(x, question_y)].symbol())
                    .collect();
                let mut controls = 0;
                for (hit, action) in &ui.tasks.hits {
                    if !matches!(
                        action,
                        Action::AnswerChoice(_) | Action::AnswerInput | Action::AnswerSubmit
                    ) {
                        continue;
                    }
                    controls += 1;
                    if matches!(action, Action::AnswerChoice(0) | Action::AnswerInput) {
                        assert!(hit.height > 1, "{shown}");
                    }
                    for y in hit.y..hit.bottom() {
                        let actual: Vec<_> =
                            (area.x..body_x).map(|x| buffer[(x, y)].symbol()).collect();
                        assert_eq!(actual, prefix, "step={step}, width={width}\n{shown}");
                        if !matches!(action, Action::AnswerSubmit) {
                            assert_ne!(buffer[(body_x, y)].symbol(), " ", "{shown}");
                        }
                    }
                }
                assert_eq!(controls, 4, "{shown}");
                assert!(!ui.want_restart && !ui.want_reload);
            }
        }
    }

    #[test]
    fn confirmation_indented_wrap_clicks_after_scroll_and_keyboard_submit_stay_bound() {
        let mut ui = super::super::tests::sample();
        let mut record = confirmation_task("a", "qa");
        record.from = ui.name.clone();
        record.goal = "正文\n".repeat(50);
        record.steps = vec![crate::protocol::TaskStep {
            n: 1,
            title: "所属步骤".into(),
            ..Default::default()
        }];
        record.confirmation.as_mut().unwrap().step = 1;
        record.confirmation.as_mut().unwrap().question.options[0].label = "长选项".repeat(10);
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "a");
        ui.tasks.expanded_goal = Some("a".into());
        focus_answer(&mut ui, 0);
        let mut terminal = Terminal::new(TestBackend::new(80, 28)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        ui.tasks.detail_scroll += 1;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.detail_scroll > 0);
        let hit = ui
            .tasks
            .hits
            .iter()
            .find_map(|(area, action)| matches!(action, Action::AnswerChoice(0)).then_some(*area))
            .unwrap();
        assert!(click(&mut ui, None, hit.x + 4, hit.bottom() - 1));
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        answer_key_event(&mut ui, key(KeyCode::Down), None);
        answer_key_event(&mut ui, key(KeyCode::Down), None);
        answer_paste(&mut ui, "补充\nnext");
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let hit = ui
            .tasks
            .hits
            .iter()
            .find_map(|(area, action)| matches!(action, Action::AnswerInput).then_some(*area))
            .unwrap();
        assert!(click(&mut ui, None, hit.x + 4, hit.bottom() - 1));
        answer_key_event(&mut ui, key(KeyCode::Char('!')), None);
        let (tx, mut rx) = mpsc::channel(4);
        answer_key_event(&mut ui, key(KeyCode::Enter), Some(&tx));
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("wrong message")
        };
        assert_eq!(answer.task_id, "a");
        assert_eq!(answer.question_id, "qa");
        assert_eq!(answer.choice.as_deref(), Some("1"));
        assert_eq!(answer.text, "补充\nnext!");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dangerous_detail_answer_confirms_without_losing_text_or_creating_early_submission() {
        let mut ui = super::super::tests::sample();
        let mut question = super::super::term_links::sample_question();
        question.allow_input = true;
        question.options[0].cost = "会覆盖配置".into();
        ui.tasks.sync(vec![super::super::term_links::sample_task(
            "a", "alice", question,
        )]);
        open_task(&mut ui, "a");
        choose_answer(&mut ui, 0);
        let key = ("a".into(), "q-sample".into());
        ui.tasks.answers.get_mut(&key).unwrap().text = "附加说明".into();
        let (tx, mut rx) = mpsc::channel(8);
        submit_answer(&mut ui, Some(&tx));
        assert!(super::super::term_links::confirmation_pending(&ui));
        assert!(ui.tasks.answers[&key].submission.is_none());
        assert!(rx.try_recv().is_err());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 30)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(
            super::super::tests::frame_text(&terminal).contains("将执行：拆分模块（会覆盖配置）")
        );
        assert!(super::super::term_links::confirmation_key(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx),
        ));
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("expected bound detail answer");
        };
        assert_eq!(answer.task_id, "a");
        assert_eq!(answer.question_id, "q-sample");
        assert_eq!(answer.version, "v1");
        assert_eq!(answer.choice.as_deref(), Some("small"));
        assert_eq!(answer.text, "附加说明");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn dangerous_detail_answer_cancel_or_changed_draft_never_sends() {
        for changed in [false, true] {
            let mut ui = super::super::tests::sample();
            let mut question = super::super::term_links::sample_question();
            question.options[0].cost = "不可恢复".into();
            ui.tasks.sync(vec![super::super::term_links::sample_task(
                "a", "alice", question,
            )]);
            open_task(&mut ui, "a");
            choose_answer(&mut ui, 0);
            let (tx, mut rx) = mpsc::channel(8);
            submit_answer(&mut ui, Some(&tx));
            if changed {
                choose_answer(&mut ui, 1);
            }
            assert!(super::super::term_links::confirmation_key(
                &mut ui,
                KeyEvent::new(
                    if changed {
                        KeyCode::Enter
                    } else {
                        KeyCode::Esc
                    },
                    KeyModifiers::NONE
                ),
                Some(&tx),
            ));
            assert!(rx.try_recv().is_err());
            assert!(ui.tasks.answers[&("a".into(), "q-sample".into())]
                .submission
                .is_none());
            assert!(ui.toast.contains(if changed { "已变更" } else { "取消" }));
        }
    }

    #[test]
    fn confirmation_new_version_discards_old_draft_and_ignores_old_receipt() {
        let mut ui = super::super::tests::sample();
        ui.name = "alice".into();
        ui.tasks.sync(vec![confirmation_task("a", "qa")]);
        ui.tasks.selected = Some("a".into());
        choose_answer(&mut ui, 0);
        let (tx, mut rx) = mpsc::channel(4);
        submit_answer(&mut ui, Some(&tx));
        let ClientMsg::TaskAnswer { answer: old, .. } = rx.try_recv().unwrap() else {
            panic!("expected bound answer");
        };
        focus_answer(&mut ui, 0);
        let mut updated = confirmation_task("a", "qa");
        updated.confirmation.as_mut().unwrap().question.version = "new-version".into();
        ui.tasks.sync(vec![updated]);
        assert!(ui.tasks.answer_focus.is_none());
        assert!(!ui.tasks.answers.contains_key(&("a".into(), "qa".into())));
        choose_answer(&mut ui, 1);
        submit_answer(&mut ui, Some(&tx));
        let ClientMsg::TaskAnswer { answer: new, .. } = rx.try_recv().unwrap() else {
            panic!("expected new bound answer");
        };
        assert_eq!(new.version, "new-version");
        assert_eq!(new.choice.as_deref(), Some("2"));
        assert_ne!(new.submission_id, old.submission_id);
        ui.tasks
            .answer_receipt(old.task_id, old.question_id, old.submission_id, true, None);
        let draft = &ui.tasks.answers[&("a".into(), "qa".into())];
        assert!(!draft.accepted);
        assert_eq!(draft.submission.as_ref(), Some(&new));
    }

    #[test]
    fn confirmation_ui_keyboard_paste_failure_receipt_and_retry_are_bound() {
        let mut ui = super::super::tests::sample();
        ui.name = "alice".into();
        ui.input = "聊天草稿".into();
        ui.tasks.sync(vec![
            confirmation_task("a", "qa"),
            confirmation_task("b", "qb"),
        ]);
        open_task(&mut ui, "a");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(answer_key_event(&mut ui, key(KeyCode::Char('i')), None));
        answer_key_event(&mut ui, key(KeyCode::Char(' ')), None);
        answer_key_event(&mut ui, key(KeyCode::Down), None);
        answer_key_event(&mut ui, key(KeyCode::Down), None);
        answer_paste(&mut ui, "补充\r\n保留");
        submit_answer(&mut ui, None);
        let draft_key = ("a".into(), "qa".into());
        let draft = &ui.tasks.answers[&draft_key];
        assert_eq!(draft.text, "补充\n保留");
        assert!(!draft.accepted);
        assert!(draft.error.contains("没发出去"));
        let original = draft.submission.clone().unwrap();
        answer_paste(&mut ui, "未知结果不可改写");
        assert_eq!(ui.tasks.answers[&draft_key].text, original.text);
        let (tx, mut rx) = mpsc::channel(8);
        submit_answer(&mut ui, Some(&tx));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. } if answer == original)
        );
        submit_answer(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        ui.tasks.answer_receipt(
            "b".into(),
            "qb".into(),
            original.submission_id.clone(),
            true,
            None,
        );
        assert!(!ui.tasks.answers[&draft_key].accepted);
        ui.tasks.answer_receipt(
            "a".into(),
            "old".into(),
            original.submission_id.clone(),
            true,
            None,
        );
        assert!(!ui.tasks.answers[&draft_key].accepted);
        ui.tasks.answer_receipt(
            "a".into(),
            "qa".into(),
            original.submission_id.clone(),
            false,
            Some("落盘失败".into()),
        );
        assert_eq!(ui.tasks.answers[&draft_key].text, "补充\n保留");
        assert!(ui.tasks.answers[&draft_key].submission.is_none());
        answer_paste(&mut ui, "！");
        submit_answer(&mut ui, Some(&tx));
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("wrong message")
        };
        assert_ne!(answer.submission_id, original.submission_id);
        ui.tasks.answer_receipt(
            "a".into(),
            "qa".into(),
            answer.submission_id.clone(),
            true,
            None,
        );
        assert!(ui.tasks.answers[&draft_key].accepted);
        submit_answer(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.input, "聊天草稿");
        open_task(&mut ui, "b");
        focus_answer(&mut ui, 2);
        answer_paste(&mut ui, "另一个任务");
        assert_eq!(
            ui.tasks.answers[&("b".into(), "qb".into())].text,
            "另一个任务"
        );
        assert_eq!(ui.tasks.answers[&draft_key].text, "补充\n保留！");
        ui.tasks.sync(vec![confirmation_task("a", "new")]);
        assert!(ui.tasks.answer_focus.is_none());
        open_task(&mut ui, "a");
        focus_answer(&mut ui, 2);
        assert!(ui.tasks.answers[&("a".into(), "new".into())]
            .text
            .is_empty());
    }

    #[test]
    fn queued_term_question_cannot_submit_from_task_detail() {
        let mut ui = super::super::tests::sample();
        let records = ["a", "b", "c"]
            .map(|id| {
                super::super::term_links::sample_task(
                    id,
                    "alice",
                    super::super::term_links::sample_question(),
                )
            })
            .to_vec();
        ui.tasks.sync(records.clone());
        super::super::term_links::sync(&mut ui);
        open_task(&mut ui, "c");
        choose_answer(&mut ui, 0);
        let (tx, mut rx) = mpsc::channel(4);
        submit_answer(&mut ui, Some(&tx));
        assert_eq!(ui.toast, "排队中，前面还有 2 个");
        assert!(rx.try_recv().is_err());
        assert!(ui.tasks.answers[&("c".into(), "q-sample".into())]
            .submission
            .is_none());
        let mut records = records;
        records[0].status = "running".into();
        ui.tasks.sync(records);
        submit_answer(&mut ui, Some(&tx));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. }
            if answer.task_id == "c" && answer.choice.as_deref() == Some("small"))
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn confirmation_ui_clicks_and_timeout_retry_use_the_same_submission() {
        let mut ui = super::super::tests::sample();
        ui.name = "alice".into();
        ui.tasks.sync(vec![confirmation_task("a", "qa")]);
        open_task(&mut ui, "a");
        let mut terminal = Terminal::new(TestBackend::new(140, 45)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("待决策"));
        let hit = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::AnswerChoice(1)))
            .unwrap()
            .0;
        click(&mut ui, None, hit.x, hit.y);
        assert_eq!(
            ui.tasks.answers[&("a".into(), "qa".into())]
                .choice
                .as_deref(),
            Some("2")
        );
        let hit = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::AnswerInput))
            .unwrap()
            .0;
        click(&mut ui, None, hit.x, hit.y);
        answer_paste(&mut ui, "额外输入");
        let hit = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::AnswerSubmit))
            .unwrap()
            .0;
        let (tx, mut rx) = mpsc::channel(4);
        click(&mut ui, Some(&tx), hit.x, hit.y);
        let ClientMsg::TaskAnswer {
            answer: original, ..
        } = rx.try_recv().unwrap()
        else {
            panic!("wrong message")
        };
        ui.tasks
            .answers
            .get_mut(&("a".into(), "qa".into()))
            .unwrap()
            .sent_ms = Some(crate::protocol::now_ms().saturating_sub(ANSWER_WAIT_MS + 1));
        submit_answer(&mut ui, Some(&tx));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. } if answer == original)
        );
        ui.tasks.answer_receipt(
            "a".into(),
            "qa".into(),
            original.submission_id.clone(),
            true,
            None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("决策 · 已提交"), "{rendered}");
        assert!(rendered.contains("已选：其他范围"), "{rendered}");
        assert!(rendered.contains("回答：额外输入"), "{rendered}");
        assert!(!rendered.contains("输入："), "{rendered}");
        assert!(ui.tasks.answer_focus.is_none());
        assert!(!ui.tasks.hits.iter().any(|(_, action)| matches!(
            action,
            Action::AnswerChoice(_) | Action::AnswerInput | Action::AnswerSubmit
        )));
        focus_answer(&mut ui, 0);
        assert!(ui.tasks.answer_focus.is_none());
        choose_answer(&mut ui, 0);
        submit_answer(&mut ui, Some(&tx));
        assert!(rx.try_recv().is_err());
        let mut snapshot = confirmation_task("a", "qa");
        snapshot.confirmation.as_mut().unwrap().answer = Some(original.clone());
        snapshot.status = "queued".into();
        ui.tasks.sync(vec![snapshot.clone()]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("已提交"));
        assert!(ui.tasks.answers[&("a".into(), "qa".into())].accepted);
        for width in [90, 140, 200] {
            ui.tasks = State::default();
            let decoded = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
            ui.tasks.sync(vec![decoded]);
            open_task(&mut ui, "a");
            let mut terminal = Terminal::new(TestBackend::new(width, 45)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let rendered = text(&terminal);
            assert!(rendered.contains(&snapshot.title), "{rendered}");
            assert!(!rendered.contains("agent:"), "{rendered}");
            assert!(!rendered.contains("标题"), "{rendered}");
            assert!(rendered.contains("已选：其他范围"), "{rendered}");
            assert!(rendered.contains("回答：额外输入"), "{rendered}");
            assert!(!rendered.contains("待决策"), "{rendered}");
            assert!(!ui.tasks.hits.iter().any(|(_, action)| matches!(
                action,
                Action::AnswerChoice(_) | Action::AnswerInput | Action::AnswerSubmit
            )));
        }
    }

    #[test]
    fn confirmation_ui_real_input_and_network_handlers_keep_chat_draft_separate() {
        use crossterm::event::Event;
        let mut ui = super::super::tests::sample();
        ui.name = "alice".into();
        ui.input = "聊天输入".into();
        ui.tasks.sync(vec![confirmation_task("a", "qa")]);
        open_task(&mut ui, "a");
        let mut hist = super::super::InputHist::default();
        let mut inflight = None;
        let (tx, mut rx) = mpsc::channel(4);
        for code in [KeyCode::Char('i'), KeyCode::Down, KeyCode::Down] {
            super::super::input::handle_key(
                &mut ui,
                Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
                &mut hist,
                Some(&tx),
                &mut inflight,
            );
        }
        super::super::input::handle_key(
            &mut ui,
            Event::Paste("真正粘贴\r\n回答".into()),
            &mut hist,
            Some(&tx),
            &mut inflight,
        );
        super::super::input::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut inflight,
        );
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("wrong message")
        };
        assert_eq!(answer.text, "真正粘贴\n回答");
        assert_eq!(ui.input, "聊天输入");
        super::super::net_apply::apply_server(
            &mut ui,
            crate::protocol::ServerMsg::TaskAnswerReceipt {
                task_id: answer.task_id,
                question_id: answer.question_id,
                submission_id: answer.submission_id,
                accepted: false,
                error: Some("保存失败".into()),
                rejection: None,
            },
        );
        let draft = &ui.tasks.answers[&("a".into(), "qa".into())];
        assert_eq!(draft.error, "保存失败");
        assert_eq!(draft.text, "真正粘贴\n回答");
        assert!(!draft.accepted);
    }

    #[test]
    fn task_tabs_click_switches_full_pages_and_sends_only_selected_task_action() {
        let mut ui = super::super::tests::sample();
        super::super::tests::running_pool(&mut ui);
        ui.task_pool.as_mut().unwrap().slots[0] = None;
        ui.tasks
            .sync(vec![task("first", "inflight"), task("second", "queued")]);
        ui.input = "/up".into();
        ui.cursor = 3;
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(
            text(&terminal)
                .lines()
                .next()
                .unwrap()
                .split_once("Rumi v")
                .unwrap()
                .0
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["Current", "Tasks", "Cron"]
        );
        assert!(text(&terminal).lines().nth(1).unwrap().trim().is_empty());
        let pool = super::super::tests::cell_at(&terminal, "○/○").unwrap();
        assert_eq!(pool.1, ui.transcript_origin.1 + ui.transcript_size.1 + 1);
        assert!(!click(&mut ui, None, 1, 1));
        assert!(!click(&mut ui, None, 1, 2));
        assert!(!click(&mut ui, None, 1, 3));
        let current_transcript = super::super::transcript::lines(&ui, 120).0;
        assert!(!current_transcript
            .iter()
            .any(|line| line.to_string().contains("goal-first")));
        assert!(
            !text(&terminal).contains("g 待决"),
            "no pending decisions should hide bottom pending entry"
        );
        assert!(!text(&terminal).contains("␣ 暂停/继续"));
        let tab = ui.tasks.tabs[1];
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.list.y > ui.tasks.agent_bar.y);
        let rendered = text(&terminal);
        assert!(rendered.contains("goal-first"));
        assert!(!rendered.contains("任务名｜状态｜阻塞｜下一步"));
        assert!(ui.transcript_size.0 > 0 && ui.transcript_size.1 > 0);
        assert_eq!(ui.tasks.page_area.width, 120);
        assert_eq!(ui.tasks.page_area.bottom(), 25);
        assert!(!text(&terminal).contains(paint::PROMPT));
        assert!(!text(&terminal).contains("编译并重启"));
        assert!(text(&terminal).contains("n 新任务"));
        assert!(text(&terminal).contains("↑↓ 选择"));
        assert!(text(&terminal).contains("␣ 暂停"));
        assert!(!text(&terminal).contains("qq"));
        assert!(!text(&terminal).contains("终止"));
        assert!(text(&terminal).contains("tab 切页"));
        assert!(!text(&terminal).contains("登录态用什么存"));
        assert_eq!(ui.tasks.selected.as_deref(), Some("first"));
        let (rect, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Select(id) if id == "second"))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, rect.x, rect.y));
        assert_eq!(ui.tasks.selected.as_deref(), Some("second"));
        let (rect, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Select(id) if id == "first"))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, rect.x, rect.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        toggle_key(&mut ui, Some(&tx));
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::TaskControl { id, action: TaskAction::Pause, .. } if id == "first")
        );
        assert!(rx.try_recv().is_err());
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("已发送暂停请求"));
        let tab = ui.tasks.tabs[0];
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.transcript_size.0, 118);
        assert_eq!(ui.input, "/up");
        assert_eq!(ui.cursor, 3);
        assert!(text(&terminal).contains(paint::PROMPT));
        assert!(
            text(&terminal).contains("登录态用什么存"),
            "{}",
            text(&terminal)
        );
        assert!(
            !text(&terminal).contains("g 待决"),
            "bottom pending entry stays hidden after returning when count is zero"
        );
        assert!(!super::super::transcript::lines(&ui, 120)
            .0
            .iter()
            .any(|line| line.to_string().contains("goal-first")));
        let mut hist = super::super::input::InputHist::default();
        for (chat, expected) in [(false, "/task "), (true, "/chat @worker ")] {
            ui.input.clear();
            ui.cursor = 0;
            set_page(&mut ui, Page::Tasks);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            if chat {
                begin_compose(&mut ui, true, "worker".into());
            } else {
                let event = Event::Key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
                let _ = super::super::handle_key(&mut ui, event, &mut hist, None, &mut None);
            }

            assert!(ui.tasks.page == Page::Current);
            assert_eq!(ui.input, expected);
        }
    }

    #[test]
    fn task_page_keeps_pool_snapshot_after_running_header() {
        let mut ui = super::super::tests::sample();
        super::super::tests::running_pool(&mut ui);
        ui.task_pool.as_mut().unwrap().slots[0] = None;
        ui.tasks.sync(vec![task("j", "inflight")]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        let rows: Vec<&str> = rendered.lines().collect();
        let circles = rows
            .iter()
            .position(|row| row.contains("○/○"))
            .expect("task page should keep pool snapshot circles");
        assert!(rows[circles].contains("运行中 ○/○"), "{rendered}");
        assert_eq!(rendered.matches("○/○").count(), 1, "{rendered}");
        let list = ui.tasks.list;
        assert_eq!(list.y, ui.tasks.agent_bar.bottom() + 1);
        for x in list.x..list.right() {
            assert_eq!(terminal.backend().buffer()[(x, list.y - 1)].symbol(), " ");
        }
        assert_eq!(circles, ui.tasks.list.y as usize, "{rendered}");
        assert!(
            !rendered.contains("任务名｜状态｜阻塞｜下一步"),
            "{rendered}"
        );
    }

    #[test]
    fn task_page_pool_move_preserves_geometry_states_and_animation() {
        use crate::protocol::{ExecutionState, TaskPool};

        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task("j", "inflight")]);
        set_page(&mut ui, Page::Tasks);
        for (width, height) in [(60, 12), (80, 20), (120, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            ui.task_pool = None;
            ui.spin = 0;
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let list = ui.tasks.list;
            let detail = ui.tasks.detail;
            let hits: Vec<_> = ui.tasks.hits.iter().map(|(rect, _)| *rect).collect();
            for (spin, state) in [
                (0, None),
                (3, Some(ExecutionState::Running)),
                (
                    9,
                    Some(ExecutionState::ToolWait {
                        tool: "view".into(),
                        started_ms: 0,
                    }),
                ),
            ] {
                ui.spin = spin;
                ui.task_pool = Some(TaskPool {
                    slots: vec![state.clone(), None, None],
                    devices: Vec::new(),
                    queued: 7,
                    turns: Vec::new(),
                });
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let rendered = text(&terminal);
                let expected = if state.is_some() {
                    "运行中 ●/○"
                } else {
                    "运行中 ○/○"
                };
                assert!(rendered.contains(expected), "{rendered}");
                assert_eq!(ui.tasks.list, list);
                assert_eq!(ui.tasks.detail, detail);
                assert_eq!(
                    ui.tasks
                        .hits
                        .iter()
                        .map(|(rect, _)| *rect)
                        .collect::<Vec<_>>(),
                    hits
                );
                let _ = height;
            }
        }
        for width in [20, 30, 40] {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(
                ui.tasks.list.right() <= ui.tasks.detail.x,
                "pool header must not overlap detail at width {width}"
            );
        }
        ui.tasks.sync(vec![task("j", "paused")]);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(!text(&terminal).contains("●/○"));
    }

    #[test]
    fn task_tabs_keyboard_moves_selection_with_up_down() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![
            task("first", "queued"),
            task("second", "queued"),
            task("third", "queued"),
        ]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.selected.as_deref(), Some("first"));
        let mut hist = super::super::input::InputHist::default();
        for event in [
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        ] {
            let _ = super::super::handle_key(&mut ui, event, &mut hist, None, &mut None);
        }
        assert_eq!(ui.tasks.selected.as_deref(), Some("second"));
    }

    #[test]
    fn task_tabs_keyboard_selection_wraps_around_list_edges() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![
            task("first", "queued"),
            task("second", "queued"),
            task("third", "queued"),
        ]);
        set_page(&mut ui, Page::Tasks);
        let mut hist = super::super::input::InputHist::default();

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        assert_eq!(ui.tasks.selected.as_deref(), Some("third"));

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        assert_eq!(ui.tasks.selected.as_deref(), Some("first"));
    }

    #[test]
    fn task_tabs_left_right_switch_between_split_and_single_panes() {
        let mut ui = super::super::tests::sample();
        let mut records: Vec<_> = (0..8).map(|id| task(&id.to_string(), "queued")).collect();
        records[0].acceptance = (0..30).map(|i| format!("detail-{i:03}")).collect();
        ui.tasks.sync(records);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let split_list = ui.tasks.list;
        let split_detail = ui.tasks.detail;
        assert!(!split_list.is_empty() && !split_detail.is_empty());
        let mut hist = super::super::input::InputHist::default();

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.list.is_empty());
        assert!(!ui.tasks.detail.is_empty());
        assert!(ui.tasks.agent_bar.is_empty());
        assert!(ui.tasks.detail.width > split_detail.width);
        assert!(ui.tasks.detail.x > ui.tasks.page_area.x);
        assert!(ui.tasks.detail.right() < ui.tasks.page_area.right());
        assert!(!text(&terminal).contains("Executor:"));

        ui.tasks.detail_scroll = ui.tasks.detail_max;
        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        assert!(ui.tasks.detail_scroll < ui.tasks.detail_max);

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.list, split_list);
        assert_eq!(ui.tasks.detail, split_detail);

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(!ui.tasks.list.is_empty());
        assert!(ui.tasks.detail.is_empty());
        assert!(ui.tasks.list.width > split_list.width);

        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.list, split_list);
        assert_eq!(ui.tasks.detail, split_detail);
    }

    #[test]
    fn cancelled_restart_shortcut_and_space_send_start_without_reviving_old_question() {
        let mut ui = super::super::tests::sample();
        let mut cancelled = task("cancelled", "cancelled");
        cancelled.from = ui.name.clone();
        cancelled.confirmation = Some(crate::protocol::TaskConfirmation {
            step: 0,
            withdrawn: false,
            answer: None,
            question: crate::protocol::TaskQuestion {
                id: "old".into(),
                prompt: "已取消的问题".into(),
                ..Default::default()
            },
        });
        ui.tasks.sync(vec![cancelled]);
        ui.tasks.selected = Some("cancelled".into());
        set_page(&mut ui, Page::Tasks);
        let backend = TestBackend::new(120, 35);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("␣ 重启"));
        let (tx, mut rx) = mpsc::channel(2);
        toggle_key(&mut ui, Some(&tx));
        assert!(matches!(rx.try_recv().unwrap(),
            ClientMsg::TaskControl { id, action: TaskAction::Start, .. } if id == "cancelled"));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.tasks.selected_task().unwrap().status, "cancelled");
    }

    #[test]
    fn space_toggles_and_qq_does_not_stop() {
        let mut ui = super::super::tests::sample();
        let mut run = task("run", "inflight");
        run.from = ui.name.clone();
        let mut paused = task("paused", "paused");
        paused.from = ui.name.clone();
        let mut done = task("done", "accepted");
        done.from = ui.name.clone();
        let mut cancelled = task("cancelled", "cancelled");
        cancelled.from = ui.name.clone();
        ui.tasks.sync(vec![run, paused, done, cancelled]);
        set_page(&mut ui, Page::Tasks);
        let (tx, mut rx) = mpsc::channel(8);
        let mut hist = super::super::input::InputHist::default();
        let mut key = |ui: &mut UiState, c: char| {
            let ev = Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            let _ = super::super::handle_key(ui, ev, &mut hist, Some(&tx), &mut None);
        };
        let sent = |rx: &mut mpsc::Receiver<ClientMsg>| match rx.try_recv() {
            Ok(ClientMsg::TaskControl { id, action, .. }) => Some((id, action)),
            _ => None,
        };
        // 空格：运行中→暂停，paused→继续，已结束无操作。
        ui.tasks.selected = Some("run".into());
        key(&mut ui, ' ');
        assert_eq!(sent(&mut rx), Some(("run".into(), TaskAction::Pause)));
        ui.tasks.selected = Some("paused".into());
        key(&mut ui, ' ');
        assert_eq!(sent(&mut rx), Some(("paused".into(), TaskAction::Resume)));
        ui.tasks.selected = Some("cancelled".into());
        key(&mut ui, ' ');
        assert_eq!(sent(&mut rx), Some(("cancelled".into(), TaskAction::Start)));
        ui.tasks.selected = Some("done".into());
        key(&mut ui, ' ');
        assert_eq!(sent(&mut rx), None);
        assert!(ui.toast.contains("已结束"), "{}", ui.toast);
        // 旧键 s/p/r 和 qq 不再触发，也不修改输入。
        ui.tasks.selected = Some("run".into());
        for c in ['s', 'p', 'r'] {
            key(&mut ui, c);
        }
        assert_eq!(sent(&mut rx), None);
        let input = ui.input.clone();
        key(&mut ui, 'q');
        key(&mut ui, 'q');
        assert_eq!(sent(&mut rx), None);
        assert!(!ui.toast.contains("终止"));
        assert_eq!(ui.input, input);
        // 已结束的任务 q 不终止。
        ui.tasks.selected = Some("done".into());
        key(&mut ui, 'q');
        key(&mut ui, 'q');
        assert_eq!(sent(&mut rx), None);
    }

    #[test]
    fn task_delete_requires_second_d_key_and_sends_delete_to_hub() {
        let mut ui = super::super::tests::sample();
        let mut first = task("first", "accepted");
        first.from = ui.name.clone();
        let mut run = task("run", "inflight");
        run.from = ui.name.clone();
        let mut planned = task("planned", "planned");
        planned.from = ui.name.clone();
        ui.tasks
            .sync(vec![first, task("second", "queued"), run, planned]);
        set_page(&mut ui, Page::Tasks);
        let mut hist = super::super::input::InputHist::default();
        let d = || Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        // 未连上：不删，提示。
        ui.tasks.selected = Some("first".into());
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, None, &mut None);
        assert_eq!(ui.toast, "再按一次 d 删除当前任务");
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, None, &mut None);
        assert_eq!(ui.toast, "还没连上，没删");
        assert!(ui.tasks.records.iter().any(|t| t.id == "first"));
        // 连上：发 Delete 并本地移除。
        let (tx, mut rx) = mpsc::channel(4);
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::TaskControl { id, action: TaskAction::Delete, .. }) if id == "first"
        ));
        assert_eq!(ui.toast, "已删除任务");
        assert!(!ui.tasks.records.iter().any(|t| t.id == "first"));
        // 运行中：不发，提示先暂停；暂停后可以删除。
        ui.tasks.selected = Some("run".into());
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        assert_eq!(ui.toast, "先暂停或结束任务再删除");
        assert!(rx.try_recv().is_err());
        assert!(ui.tasks.records.iter().any(|t| t.id == "run"));
        let run = ui.tasks.records.iter_mut().find(|t| t.id == "run").unwrap();
        run.status = "paused".into();
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::TaskControl { id, action: TaskAction::Delete, .. }) if id == "run"
        ));
        assert!(!ui.tasks.records.iter().any(|t| t.id == "run"));
        ui.tasks.selected = Some("planned".into());
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        let _ = super::super::handle_key(&mut ui, d(), &mut hist, Some(&tx), &mut None);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::TaskControl { id, action: TaskAction::Delete, .. }) if id == "planned"
        ));
        assert!(!ui.tasks.records.iter().any(|t| t.id == "planned"));
    }

    #[test]
    fn task_delete_selects_previous_visible_task_and_handles_list_edges() {
        for (ids, selected, expected) in [
            (vec!["a", "b", "c", "d"], "c", Some("b")),
            (vec!["a", "b", "c", "d"], "d", Some("c")),
            (vec!["a", "b", "c", "d"], "a", Some("b")),
            (vec!["a"], "a", None),
        ] {
            let mut ui = super::super::tests::sample();
            let records: Vec<_> = ids
                .iter()
                .enumerate()
                .rev()
                .map(|(index, id)| {
                    let mut record = task(id, "paused");
                    record.queue_order = index as u64 + 1;
                    record
                })
                .collect();
            ui.tasks.sync(records);
            set_page(&mut ui, Page::Tasks);
            ui.tasks.selected = Some(selected.into());
            ui.tasks.detail_scroll = 12;
            ui.tasks.expanded_goal = Some(selected.into());
            ui.tasks.expanded_evidence = Some(selected.into());
            ui.tasks.goal_toggle = true;
            let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            delete_key(&mut ui, Some(&tx));
            assert_eq!(ui.tasks.selected_id(), Some(selected));
            assert!(rx.try_recv().is_err());
            delete_key(&mut ui, Some(&tx));
            assert!(matches!(
                rx.try_recv().unwrap(),
                ClientMsg::TaskControl { id, action: TaskAction::Delete, .. }
                    if id == selected
            ));
            assert_eq!(ui.tasks.selected_id(), expected, "delete {selected}");
            assert_eq!(ui.tasks.detail_scroll, 0);
            assert!(ui.tasks.expanded_goal.is_none());
            assert!(ui.tasks.expanded_evidence.is_none());
            assert!(!ui.tasks.goal_toggle);
            assert!(!ui.tasks.records.iter().any(|task| task.id == selected));
            let snapshot = ui.tasks.records.clone();
            ui.tasks.sync(snapshot);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(ui.tasks.selected_id(), expected, "after snapshot and draw");
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn task_delete_respects_scope_executor_and_pending_filters() {
        for view in [View::Room, View::Dm("bob".into())] {
            for (selected, expected) in [("c", "b"), ("a", "b")] {
                let mut ui = super::super::tests::sample();
                ui.view = view.clone();
                let mut records: Vec<_> = [
                    ("other-scope", "paused"),
                    ("other-runner", "paused"),
                    ("a", "paused"),
                    ("b", "paused"),
                    ("hidden", "planned"),
                    ("c", "paused"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (id, status))| {
                    let mut record = task(id, status);
                    record.queue_order = index as u64 + 1;
                    if matches!(view, View::Dm(_)) != (id == "other-scope") {
                        record.scope = Scope::Dm;
                        record.peer = Some("bob".into());
                    }
                    if id == "other-runner" {
                        record.runner = "helper".into();
                    }
                    record
                })
                .collect();
                records.reverse();
                ui.tasks.sync(records);
                set_page(&mut ui, Page::Tasks);
                ui.tasks.set_agent(Some("worker".into()));
                ui.tasks.pending_filter = 4;
                ui.tasks.selected = Some(selected.into());
                let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let (tx, _rx) = mpsc::channel(1);
                delete_key(&mut ui, Some(&tx));
                delete_key(&mut ui, Some(&tx));
                assert_eq!(ui.tasks.selected_id(), Some(expected));
                let snapshot = ui.tasks.records.clone();
                ui.tasks.sync(snapshot);
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                assert_eq!(ui.tasks.selected_id(), Some(expected));
                assert_eq!(ui.tasks.pending_filter, 4);
                assert_eq!(ui.tasks.agent.as_deref(), Some("worker"));
            }
        }
    }

    #[test]
    fn task_delete_hides_stale_snapshots_until_hub_catches_up_or_hold_expires() {
        let mut ui = super::super::tests::sample();
        ui.tasks
            .sync(vec![task("first", "paused"), task("second", "queued")]);
        set_page(&mut ui, Page::Tasks);
        ui.tasks.selected = Some("first".into());
        let (tx, mut rx) = mpsc::channel(1);
        delete_key(&mut ui, Some(&tx));
        delete_key(&mut ui, Some(&tx));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::TaskControl { id, action: TaskAction::Delete, .. } if id == "first"
        ));
        assert!(!ui.tasks.records.iter().any(|task| task.id == "first"));

        // Hub 快照短暂滞后仍包含已删除任务：本地保持隐藏，避免“删了又回来”闪烁。
        ui.tasks
            .sync(vec![task("first", "paused"), task("second", "queued")]);
        assert!(!ui.tasks.records.iter().any(|task| task.id == "first"));

        // Hub 不再返回该任务后，乐观删除标记应被清理。
        ui.tasks.sync(vec![task("second", "queued")]);
        assert!(!ui.tasks.optimistic_deleted.contains_key("first"));

        // 若 hub 长时间仍返回该任务（如删除被拒绝），超时后允许回显，避免永久隐藏。
        ui.tasks.optimistic_deleted.insert("first".into(), 0);
        ui.tasks
            .sync(vec![task("first", "paused"), task("second", "queued")]);
        assert!(ui.tasks.records.iter().any(|task| task.id == "first"));
    }

    #[test]
    fn task_delete_hint_shows_dd_delete_and_highlights_second_d() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task("first", "queued")]);
        set_page(&mut ui, Page::Tasks);
        ui.tasks.selected = Some("first".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("dd 删除"));
        let (x, y) = super::super::tests::cell_at(&terminal, "dd").unwrap();
        assert_eq!(
            super::super::tests::fg_at(&terminal, x, y).unwrap(),
            ui.palette.accent
        );
        assert_eq!(
            super::super::tests::fg_at(&terminal, x + 1, y).unwrap(),
            ui.palette.accent
        );
        let mut hist = super::super::input::InputHist::default();
        let _ = super::super::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut None,
        );
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let (x, y) = super::super::tests::cell_at(&terminal, "dd").unwrap();
        assert_eq!(
            super::super::tests::fg_at(&terminal, x, y).unwrap(),
            ui.palette.dim
        );
        assert_eq!(
            super::super::tests::fg_at(&terminal, x + 1, y).unwrap(),
            ui.palette.accent
        );
    }

    #[test]
    fn task_tabs_resizing_and_todos_never_leak_other_columns_or_accept_tasks() {
        let mut ui = super::super::tests::sample();
        let mut room = task("room", "inflight");
        room.todos = vec![Todo {
            id: "check".into(),
            title: "verify current slice".into(),
            status: TodoStatus::Completed,
            ..Default::default()
        }];
        let mut dm = task("private", "blocked");
        dm.scope = Scope::Dm;
        dm.peer = Some("bob".into());
        dm.title = "PRIVATE-CONTENT".into();
        ui.tasks.sync(vec![room, dm]);
        set_page(&mut ui, Page::Tasks);
        for (width, height) in [(120, 26), (45, 16), (12, 4), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(!text(&terminal).contains("PRIVATE-CONTENT"));
        }
        assert_eq!(
            ui.tasks
                .records
                .iter()
                .find(|task| task.id == "room")
                .unwrap()
                .status,
            "inflight"
        );
        assert_eq!(
            ui.tasks
                .records
                .iter()
                .find(|task| task.id == "private")
                .unwrap()
                .status,
            "blocked"
        );
        ui.view = View::Dm("bob".into());
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("PRIVATE-CONTENT"));
        assert!(!text(&terminal).contains("verify current slice"));
    }

    #[test]
    fn agent_tabs_filter_list_and_detail_without_changing_task_statuses() {
        let mut ui = super::super::tests::sample();
        let mut accepted = task("accepted", "accepted");
        accepted.runner = "helper".into();
        ui.tasks.sync(vec![
            task("queued", "queued"),
            accepted,
            task("stopped", "error"),
        ]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        for row in [
            "[ ] P2 [0.4KB] goal-queued",
            "[x] [0.4KB] goal-accepted",
            "[ ] [0.4KB] goal-stopped",
        ] {
            assert!(rendered.contains(row), "{rendered}");
        }
        assert!(rendered.contains("Executor:"));
        assert!(rendered.contains("全部"));
        let (tab, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Filter(Some(agent)) if agent == "helper"))
            .unwrap()
            .clone();
        ui.tasks.offset = 10;
        ui.tasks.detail_scroll = 5;
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("[x] [0.4KB] goal-accepted"));
        assert!(!rendered.contains("agent:"), "{rendered}");
        assert!(!rendered.contains("goal-queued"));
        assert!(!rendered.contains("goal-stopped"));
        assert_eq!(ui.tasks.selected.as_deref(), Some("accepted"));
        assert_eq!((ui.tasks.offset, ui.tasks.detail_scroll), (0, 0));
        assert_eq!(ui.tasks.list_max, 0);
        assert_eq!(ui.tasks.records[1].status, "accepted");
        set_page(&mut ui, Page::Current);
        set_page(&mut ui, Page::Tasks);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.agent.as_deref(), Some("helper"));
        let (tab, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Filter(None)))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("goal-queued"));
        assert!(text(&terminal).contains("goal-stopped"));
        ui.tasks.set_agent(Some("helper".into()));
        ui.tasks.sync(vec![task("queued", "queued")]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.agent.is_none());
        assert!(text(&terminal).contains("goal-queued"));
    }

    #[test]
    fn overflowing_agent_tabs_remain_reachable_with_header_wheel() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(
            (0..8)
                .map(|index| {
                    let mut record = task(&index.to_string(), "queued");
                    record.runner = format!("worker-{index:02}");
                    record
                })
                .collect(),
        );
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(80, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let header = ui.tasks.agent_bar;
        for _ in 0..8 {
            assert!(wheel(
                &mut ui,
                header.x,
                header.y,
                MouseEventKind::ScrollDown
            ));
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
        }
        assert_eq!(ui.tasks.agent.as_deref(), Some("worker-07"));
        assert!(text(&terminal).contains("goal-7"));
        assert!(!text(&terminal).contains("goal-0"));
        assert!(ui.tasks.hits.iter().any(|(_, action)| {
            matches!(action, Action::Filter(Some(agent)) if agent == "worker-07")
        }));
        for _ in 0..8 {
            wheel(&mut ui, header.x, header.y, MouseEventKind::ScrollUp);
        }
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.agent.is_none());
        assert!(text(&terminal).contains("goal-0"));
        assert!(text(&terminal).contains("goal-7"));
    }

    #[test]
    fn secondary_tabs_match_pending_filter_styles_across_pages_and_widths() {
        let mut reference = super::super::tests::sample();
        reference
            .tasks
            .sync(vec![task("queued", "queued"), task("paused", "paused")]);
        set_page(&mut reference, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut reference))
            .unwrap();
        let styles: Vec<_> = [0, 1]
            .into_iter()
            .map(|index| {
                let (rect, _) = reference
                    .tasks
                    .hits
                    .iter()
                    .find(|(_, action)| {
                        matches!(action, Action::PendingFilter(found) if *found == index)
                    })
                    .unwrap();
                terminal.backend().buffer()[(rect.x, rect.y)].style()
            })
            .collect();
        for width in [24, 45, 80, 120] {
            let mut ui = super::super::tests::sample();
            ui.tasks.sync(vec![task("queued", "queued")]);
            let mut terminal = Terminal::new(TestBackend::new(width, 26)).unwrap();
            for (selected, page) in [Page::Current, Page::Tasks, Page::Cron]
                .into_iter()
                .enumerate()
            {
                set_page(&mut ui, page);
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                for (index, rect) in ui.tasks.tabs.iter().enumerate() {
                    for x in rect.x..rect.right() {
                        assert_eq!(
                            terminal.backend().buffer()[(x, rect.y)].style(),
                            styles[usize::from(index != selected)],
                            "width={width}, selected={selected}, tab={index}, x={x}"
                        );
                    }
                }
                if page == Page::Tasks {
                    for (rect, action) in &ui.tasks.hits {
                        let Action::Filter(agent) = action else {
                            continue;
                        };
                        let mut x = rect.x;
                        while x < rect.right() {
                            let cell = &terminal.backend().buffer()[(x, rect.y)];
                            assert_eq!(
                                cell.style(),
                                styles[usize::from(agent.is_some())],
                                "executor tab at width={width}, x={x}"
                            );
                            x += unicode_width::UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn task_secondary_tabs_leave_one_blank_row_before_list_and_hits_align() {
        for (width, height) in [(45, 12), (80, 20), (120, 26)] {
            let mut ui = super::super::tests::sample();
            let records = ["a", "b"].map(|id| {
                let mut record = task(id, "queued");
                record.title = id.into();
                record
            });
            ui.tasks.sync(records.into());
            set_page(&mut ui, Page::Tasks);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let list = ui.tasks.list;
            assert_eq!(list.y, ui.tasks.agent_bar.bottom() + 1);
            assert_eq!(ui.tasks.detail.y, list.y);
            assert_eq!(list.bottom() + 1, ui.tasks.page_area.bottom());
            for x in list.x..list.right() {
                assert_eq!(terminal.backend().buffer()[(x, list.y - 1)].symbol(), " ");
            }
            assert!(text(&terminal)
                .lines()
                .nth(list.y as usize)
                .unwrap()
                .trim_start()
                .starts_with("待开始"));
            assert!(!ui.tasks.hits.iter().any(|(rect, action)| {
                matches!(action, Action::Select(_)) && rect.y == list.y - 1
            }));
            let (filter, _) = ui
                .tasks
                .hits
                .iter()
                .find(|(_, action)| {
                    matches!(action, Action::Filter(Some(agent)) if agent == "worker")
                })
                .unwrap()
                .clone();
            assert!(click(&mut ui, None, filter.x, filter.y));
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(ui.tasks.agent.as_deref(), Some("worker"));
            assert_eq!(ui.tasks.list, list);
            let hits = ui.tasks.hits.clone();
            for (rect, action) in hits {
                let Action::Select(id) = action else {
                    continue;
                };
                let buffer = terminal.backend().buffer();
                let row: String = (list.x..list.right().saturating_sub(2))
                    .map(|x| buffer[(x, rect.y)].symbol())
                    .collect();
                assert!(row.trim_end().ends_with(&id), "{width}: {row}");
                assert!(click(&mut ui, None, rect.x, rect.y));
                assert_eq!(ui.tasks.selected.as_deref(), Some(id.as_str()));
            }
        }
    }

    #[test]
    fn task_list_padding_stays_blank_and_hits_follow_scrolled_rows() {
        let mut ui = super::super::tests::sample();
        ui.tasks
            .sync((0..40).map(|id| task(&id.to_string(), "queued")).collect());
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        for pass in 0..3 {
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let list = ui.tasks.list;
            assert_eq!(list.y, ui.tasks.agent_bar.y + 2);
            assert_eq!(list.bottom() + 1, ui.tasks.page_area.bottom());
            for y in [list.y - 1, list.bottom()] {
                for x in list.x..list.right() {
                    assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), " ");
                }
                let selected = ui.tasks.selected.clone();
                let offset = ui.tasks.offset;
                assert!(click(&mut ui, None, list.x, y));
                assert!(wheel(&mut ui, list.x, y, MouseEventKind::ScrollDown));
                assert_eq!(ui.tasks.selected, selected);
                assert_eq!(ui.tasks.offset, offset);
            }
            let hits: Vec<_> = ui
                .tasks
                .hits
                .iter()
                .filter_map(|(rect, action)| match action {
                    Action::Select(id) => Some((*rect, id.clone())),
                    _ => None,
                })
                .collect();
            assert!(hits.len() > 1);
            for pair in hits.windows(2) {
                assert_eq!(pair[1].0.y, pair[0].0.y + 1);
            }
            for (rect, id) in hits {
                assert!(list.contains((rect.x, rect.y).into()));
                let rendered: String = (list.x..list.right())
                    .map(|x| terminal.backend().buffer()[(x, rect.y)].symbol())
                    .collect();
                assert!(rendered.contains(&format!("goal-{id}")));
                assert!(click(&mut ui, None, rect.x, rect.y));
                assert_eq!(ui.tasks.selected.as_deref(), Some(id.as_str()));
            }
            if pass == 0 {
                scroll_page(&mut ui, false);
                assert_eq!(ui.tasks.offset, list.height as usize);
            } else if pass == 1 {
                scroll_page(&mut ui, false);
                scroll_page(&mut ui, false);
                assert_eq!(ui.tasks.offset, ui.tasks.list_max);
            }
        }
        assert!(text(&terminal).contains("goal-39"));
        move_selection(&mut ui, 1);
        assert_eq!(ui.tasks.selected.as_deref(), Some("0"));
        assert_eq!(ui.tasks.offset, 0);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("goal-0"));
    }

    #[test]
    fn task_list_keeps_one_blank_column_between_long_titles_and_scrollbar() {
        for count in [1, 40] {
            let mut ui = super::super::tests::sample();
            ui.tasks.sync(
                (0..count)
                    .map(|id| {
                        let mut record = task(&id.to_string(), "queued");
                        record.title = "X".repeat(200);
                        record
                    })
                    .collect(),
            );
            set_page(&mut ui, Page::Tasks);
            for width in [120, 60, 45] {
                let mut terminal = Terminal::new(TestBackend::new(width, 26)).unwrap();
                for offset in [0, usize::MAX] {
                    ui.tasks.offset = offset;
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let list = ui.tasks.list;
                    for y in list.y..list.bottom() {
                        let buffer = terminal.backend().buffer();
                        assert_eq!(buffer[(list.right() - 2, y)].symbol(), " ");
                        assert_eq!(
                            buffer[(list.right() - 1, y)].symbol(),
                            if count > 1 { "│" } else { " " }
                        );
                    }
                    let hits: Vec<_> = ui
                        .tasks
                        .hits
                        .iter()
                        .filter_map(|(rect, action)| match action {
                            Action::Select(id) => Some((*rect, id.clone())),
                            _ => None,
                        })
                        .collect();
                    assert!(!hits.is_empty());
                    for (rect, id) in hits {
                        assert_eq!(
                            terminal.backend().buffer()[(list.right() - 3, rect.y)].symbol(),
                            "X"
                        );
                        assert!(click(&mut ui, None, rect.x, rect.y));
                        assert_eq!(ui.tasks.selected.as_deref(), Some(id.as_str()));
                    }
                }
            }
        }
    }

    #[test]
    fn pending_tabs_filter_navigation_and_preserve_task_controls() {
        for width in [120, 200] {
            let mut ui = super::super::tests::sample();
            let mut draft = task("draft", "inflight");
            draft.title = "[WIP] draft".into();
            ui.tasks.sync(
                [
                    "blocked",
                    "inflight",
                    "queued",
                    "planned",
                    "paused",
                    "cancelled",
                    "accepted",
                    "error",
                ]
                .iter()
                .map(|status| task(status, status))
                .chain([draft])
                .collect(),
            );
            ui.tasks.sync_crons(vec![crate::protocol::CronItem {
                id: "booking".into(),
                name: "booking".into(),
                runner: "worker".into(),
                enabled: true,
                next_run: crate::protocol::now_ms() as i64 + 60_000,
                ..Default::default()
            }]);
            let original = ui.tasks.records.clone();
            let bookings = ui.tasks.bookings.clone();
            set_page(&mut ui, Page::Tasks);
            let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
            let (tx, mut rx) = mpsc::channel(16);
            for filter in 0..=PENDING_FILTERS.len() {
                ui.tasks.offset = 0;
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let expected_status = PENDING_FILTERS[filter % PENDING_FILTERS.len()].1;
                let shown = ui.tasks.shown();
                let records: Vec<_> = shown.iter().collect();
                let rows = ui.tasks.list_rows(&records);
                let ids: Vec<_> = rows
                    .iter()
                    .filter_map(|row| match row {
                        ListRow::Task(index) => Some(records[*index].id.as_str()),
                        _ => None,
                    })
                    .collect();
                for task in &shown {
                    let status = super::super::task_view::list_status(task);
                    let expected = !matches!(
                        status,
                        "queued" | "planned" | "scheduled" | "paused" | "cancelled"
                    ) || expected_status.is_none_or(|filter| status == filter);
                    assert_eq!(
                        ids.contains(&task.id.as_str()),
                        expected,
                        "{filter}: {}",
                        task.id
                    );
                }
                let visible_ids: Vec<_> = ui
                    .tasks
                    .hits
                    .iter()
                    .filter_map(|(_, action)| {
                        if let Action::Select(id) = action {
                            Some(id.as_str())
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(visible_ids, ids);
                for _ in 0..ids.len() {
                    move_selection(&mut ui, 1);
                    assert!(ids.contains(&ui.tasks.selected_id().unwrap()));
                }
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                for (rect, action) in &ui.tasks.hits {
                    if let Action::Select(id) = action {
                        assert!(ids.contains(&id.as_str()));
                        assert!(ui.tasks.list.contains((rect.x, rect.y).into()));
                    }
                }
                if filter == PENDING_FILTERS.len() {
                    break;
                }
                ui.tasks.offset = 0;
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let expected = (filter + 1) % PENDING_FILTERS.len();
                click_pending_tab(&mut ui, &mut terminal, expected);
                assert_eq!(ui.tasks.pending_filter, expected);
                assert!(rx.try_recv().is_err(), "filter must not send task controls");
                assert_eq!(ui.tasks.records, original);
                assert_eq!(ui.tasks.bookings, bookings);
            }
            for (id, action) in [
                ("queued", TaskAction::Start),
                ("paused", TaskAction::Resume),
                ("cancelled", TaskAction::Start),
            ] {
                open_task(&mut ui, id);
                toggle_key(&mut ui, Some(&tx));
                assert!(matches!(rx.try_recv().unwrap(), ClientMsg::TaskControl {
                    id: selected, action: sent, ..
                } if selected == id && sent == action));
            }
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn pending_categories_follow_executor_scope_and_data_updates() {
        let mut ui = super::super::tests::sample();
        let mut helper = task("helper-paused", "paused");
        helper.runner = "helper".into();
        ui.tasks
            .sync(vec![task("queued", "queued"), helper.clone()]);
        set_page(&mut ui, Page::Tasks);
        ui.tasks.set_agent(Some("helper".into()));
        ui.tasks.pending_filter = 1;
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("待开始"));
        assert_eq!(ui.tasks.pending_filter, 0);
        assert_eq!(ui.tasks.selected_id(), Some("helper-paused"));
        move_selection(&mut ui, 1);
        for expected in [4, 0] {
            click_pending_tab(&mut ui, &mut terminal, expected);
            assert_eq!(ui.tasks.pending_filter, expected);
            assert_eq!(ui.tasks.selected_id(), Some("helper-paused"));
            let shown = ui.tasks.shown();
            let records: Vec<_> = shown
                .iter()
                .filter(|task| task.runner == "helper")
                .collect();
            assert_eq!(State::pending_filters(&records), vec![0, 4]);
            assert!(!ui
                .tasks
                .hits
                .iter()
                .any(|(_, action)| { matches!(action, Action::Select(id) if id == "queued") }));
        }
        ui.tasks.pending_filter = 4;
        helper.status = "inflight".into();
        ui.tasks
            .sync(vec![helper.clone(), task("paused", "paused")]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.selected_id(), Some("helper-paused"));
        assert_eq!(ui.tasks.pending_filter, 0);
        assert!(ui.tasks.pending_bar.is_empty());
        assert!(text(&terminal).contains("运行中"));
        assert_eq!(
            ui.tasks.records.iter().find(|task| task.id == helper.id),
            Some(&helper)
        );
        ui.tasks.pending_filter = 1;
        open_task(&mut ui, "paused");
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.pending_filter, 0);
        assert_eq!(ui.tasks.agent, None);
        assert_eq!(ui.tasks.selected_id(), Some("paused"));
        let shown = ui.tasks.shown();
        assert_eq!(
            State::pending_filters(&shown.iter().collect::<Vec<_>>()),
            vec![0, 4]
        );
        helper.status = "queued".into();
        helper.scope = Scope::Dm;
        helper.peer = Some("other".into());
        let mut draft = task("draft", "inflight");
        draft.title = "[WIP] draft".into();
        ui.tasks.sync(vec![helper, draft]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let shown = ui.tasks.shown();
        let records: Vec<_> = shown
            .iter()
            .filter(|task| visible(&ui.view, task.scope, task.peer.as_deref()))
            .collect();
        assert_eq!(State::pending_filters(&records), vec![0]);
        assert!(!ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| { matches!(action, Action::PendingFilter(1 | 2 | 3 | 4 | 5)) }));
        ui.tasks.sync(Vec::new());
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.pending_bar.is_empty());
        assert!(!ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| matches!(action, Action::PendingFilter(_))));
    }

    fn click_pending_tab(ui: &mut UiState, terminal: &mut Terminal<TestBackend>, target: usize) {
        for _ in 0..=PENDING_FILTERS.len() {
            terminal
                .draw(|frame| super::super::frame::draw(frame, ui))
                .unwrap();
            if let Some(rect) = ui.tasks.hits.iter().find_map(|(rect, action)| {
                (rect.width > 1
                    && matches!(action, Action::PendingFilter(index) if *index == target))
                .then_some(*rect)
            }) {
                assert!(click(ui, None, rect.x, rect.y));
                terminal
                    .draw(|frame| super::super::frame::draw(frame, ui))
                    .unwrap();
                return;
            }
            let area = ui.tasks.pending_bar;
            assert!(!area.is_empty());
            if area.width >= 4 {
                let x = if target > ui.tasks.pending_filter {
                    area.right() - 1
                } else {
                    area.x
                };
                assert!(click(ui, None, x, area.y));
            } else {
                let kind = if target > ui.tasks.pending_filter {
                    MouseEventKind::ScrollDown
                } else {
                    MouseEventKind::ScrollUp
                };
                assert!(wheel(ui, area.x, area.y, kind));
            }
        }
        panic!("pending tab {target} was not reachable");
    }

    #[test]
    fn pending_tabs_stay_on_one_row_and_overflow_navigation_reaches_all_categories() {
        for width in [24, 45, 60, 120, 200] {
            let mut ui = super::super::tests::sample();
            ui.tasks.sync(
                ["queued", "planned", "scheduled", "paused", "cancelled"]
                    .iter()
                    .map(|status| task(status, status))
                    .collect(),
            );
            set_page(&mut ui, Page::Tasks);
            let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
            for selected in [0, 5, 2, 4, 1, 3, 0] {
                click_pending_tab(&mut ui, &mut terminal, selected);
                assert_eq!(ui.tasks.pending_filter, selected);
                let tabs: Vec<_> = ui
                    .tasks
                    .hits
                    .iter()
                    .filter_map(|(rect, action)| {
                        if let Action::PendingFilter(index) = action {
                            if rect.width == 1 {
                                return None;
                            }
                            Some((*rect, *index))
                        } else {
                            None
                        }
                    })
                    .collect();
                assert!(!tabs.is_empty(), "width={width}");
                assert!(tabs
                    .iter()
                    .all(|(rect, _)| rect.y == ui.tasks.pending_bar.y));
                let shown = ui.tasks.shown();
                assert_eq!(
                    ui.tasks
                        .list_rows(&shown.iter().collect::<Vec<_>>())
                        .iter()
                        .filter(|row| matches!(row, ListRow::Header("待开始")))
                        .count(),
                    1
                );
                let area = ui.tasks.pending_bar;
                let buffer = terminal.backend().buffer();
                let title: String = (ui.tasks.list.x..area.x)
                    .map(|x| buffer[(x, area.y)].symbol())
                    .collect();
                let title: String = title.chars().filter(|ch| !ch.is_whitespace()).collect();
                if width >= 45 {
                    assert!(title.contains("待开始"), "width={width}, title={title}");
                }
                for (rect, index) in &tabs {
                    assert!(rect.right() <= ui.tasks.list.right().saturating_sub(2));
                    assert!(rect.bottom() <= ui.tasks.list.bottom());
                    let buffer = terminal.backend().buffer();
                    let label: String = (rect.x..rect.right())
                        .map(|x| buffer[(x, rect.y)].symbol())
                        .collect();
                    let label = label
                        .chars()
                        .filter(|ch| !ch.is_whitespace())
                        .collect::<String>();
                    assert!(
                        PENDING_FILTERS[*index].0.starts_with(&label),
                        "width={width}, index={index}, label={label}"
                    );
                    if rect.width as usize >= Line::from(PENDING_FILTERS[*index].0).width() + 2 {
                        assert_eq!(label, PENDING_FILTERS[*index].0);
                    }
                    let cell = &buffer[(rect.x, rect.y)];
                    assert_eq!(
                        cell.modifier.contains(Modifier::BOLD | Modifier::REVERSED),
                        *index == selected
                    );
                }
                let selected_id = ui.tasks.selected.clone();
                let rect = tabs.iter().find(|(_, index)| *index == selected).unwrap().0;
                assert!(click(&mut ui, None, rect.x, rect.y));
                assert_eq!(ui.tasks.selected, selected_id);
                super::super::input::handle_key(
                    &mut ui,
                    crossterm::event::Event::Key(KeyEvent::new(
                        KeyCode::Char('f'),
                        KeyModifiers::NONE,
                    )),
                    &mut super::super::input::InputHist::default(),
                    None,
                    &mut None,
                );
                assert_eq!(ui.tasks.pending_filter, selected, "f must not cycle tabs");
            }
        }
    }

    #[test]
    fn pending_filter_clicks_preserve_scroll_anchor_and_surviving_selection() {
        for selected in ["inflight-0", "queued", "paused"] {
            let mut ui = super::super::tests::sample();
            ui.tasks.sync(
                (0..20)
                    .map(|id| task(&format!("inflight-{id}"), "inflight"))
                    .chain([task("queued", "queued"), task("paused", "paused")])
                    .chain((0..30).map(|id| task(&format!("done-{id}"), "accepted")))
                    .collect(),
            );
            set_page(&mut ui, Page::Tasks);
            let mut terminal = Terminal::new(TestBackend::new(200, 26)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let shown = ui.tasks.shown();
            let rows = ui.tasks.list_rows(&shown.iter().collect::<Vec<_>>());
            let header = rows
                .iter()
                .position(|row| {
                    *row == ListRow::Header(
                        super::super::task_view::GROUPS[super::super::task_view::group("queued")],
                    )
                })
                .unwrap();
            let offset = header - 3;
            ui.tasks.offset = offset;
            ui.tasks.selected = Some(selected.into());
            for filter in [1, 4, 0] {
                let previous = ui.tasks.selected.clone();
                click_pending_tab(&mut ui, &mut terminal, filter);
                assert_eq!(ui.tasks.offset, offset);
                assert_eq!(ui.tasks.pending_bar.y, ui.tasks.list.y + 3);
                if previous.as_deref() == Some("inflight-0")
                    || (previous.as_deref() == Some("queued") && filter != 4)
                    || (previous.as_deref() == Some("paused") && filter != 1)
                {
                    assert_eq!(ui.tasks.selected, previous);
                } else {
                    assert_eq!(
                        ui.tasks.selected.as_deref(),
                        Some(if filter == 1 { "queued" } else { "paused" })
                    );
                }
            }
            ui.tasks.sync(vec![task("paused", "paused")]);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(
                ui.tasks.offset, 0,
                "shorter data clamps at the list boundary"
            );
            assert_eq!(ui.tasks.selected_id(), Some("paused"));
        }
    }

    #[test]
    fn task_group_headers_stick_across_scroll_offsets_and_hits_match_rows() {
        use super::super::task_view::GROUPS;

        let mut ui = super::super::tests::sample();
        ui.tasks.sync(
            ["inflight", "queued", "blocked", "paused", "accepted"]
                .iter()
                .flat_map(|status| (0..24).map(move |id| task(&format!("{status}-{id}"), status)))
                .collect(),
        );
        set_page(&mut ui, Page::Tasks);
        for height in [26, 12, 9, 8, 7, 4, 1] {
            let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let records: Vec<_> = ui.tasks.records.iter().collect();
            let rows = ui.tasks.list_rows(&records);
            let mut seen = Vec::new();
            for offset in 0..=ui.tasks.list_max {
                ui.tasks.offset = offset;
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let list = ui.tasks.list;
                let hits: Vec<_> = ui
                    .tasks
                    .hits
                    .iter()
                    .filter_map(|(rect, action)| match action {
                        Action::Select(id) => Some((*rect, id.clone())),
                        _ => None,
                    })
                    .collect();
                if list.is_empty() {
                    assert!(hits.is_empty());
                    continue;
                }
                let header = rows[..=offset]
                    .iter()
                    .rev()
                    .find_map(|row| match row {
                        ListRow::Header(name) => Some(*name),
                        _ => None,
                    })
                    .unwrap();
                let rendered = text(&terminal);
                assert!(
                    rendered
                        .lines()
                        .nth(list.y as usize)
                        .unwrap()
                        .trim_start()
                        .starts_with(header),
                    "height={height}, offset={offset}, header={header}"
                );
                if seen.last() != Some(&header) {
                    seen.push(header);
                }
                assert!(hits.iter().all(|(rect, _)| rect.y > list.y));
                let selected = ui.tasks.selected.clone();
                assert!(click(&mut ui, None, list.x, list.y));
                assert_eq!(ui.tasks.selected, selected);
                for (i, row) in rows
                    .iter()
                    .skip(offset)
                    .take(list.height as usize)
                    .enumerate()
                    .skip(1)
                {
                    let hit = hits.iter().find(|(rect, _)| rect.y == list.y + i as u16);
                    if let ListRow::Task(index) = row {
                        let (rect, id) = hit.unwrap();
                        assert_eq!(id, &ui.tasks.records[*index].id);
                        let rendered: String = (list.x..list.right() - 1)
                            .map(|x| terminal.backend().buffer()[(x, rect.y)].symbol())
                            .collect();
                        assert!(rendered.contains(&format!("goal-{id}")));
                        assert!(click(&mut ui, None, rect.x, rect.y));
                        assert_eq!(ui.tasks.selected.as_ref(), Some(id));
                    } else {
                        assert!(hit.is_none());
                    }
                }
            }
            if !ui.tasks.list.is_empty() {
                assert_eq!(seen, GROUPS);
            }
        }
    }

    #[test]
    fn task_keyboard_selection_stays_below_sticky_header_across_groups_and_wraps() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(
            ["inflight", "queued", "blocked", "accepted"]
                .iter()
                .flat_map(|status| (0..8).map(move |id| task(&format!("{status}-{id}"), status)))
                .collect(),
        );
        set_page(&mut ui, Page::Tasks);
        for height in [26, 12, 9] {
            let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(ui.tasks.list.height >= 2);
            for delta in [1, -1] {
                for _ in 0..=ui.tasks.records.len() {
                    move_selection(&mut ui, delta);
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let (rect, _) = ui
                        .tasks
                        .hits
                        .iter()
                        .find(|(_, action)| {
                            matches!(action, Action::Select(id) if Some(id) == ui.tasks.selected.as_ref())
                        })
                        .expect("selected task must remain visible below the sticky header");
                    assert!(rect.y > ui.tasks.list.y);
                    assert!(rect.bottom() <= ui.tasks.list.bottom());
                    let cell = &terminal.backend().buffer()[(rect.x, rect.y)];
                    assert_eq!(cell.symbol(), "›");
                }
            }
        }
    }

    #[test]
    fn task_detail_leaves_top_and_right_padding_in_both_pane_modes() {
        for mode in [PaneMode::Split, PaneMode::DetailOnly] {
            for (width, height) in [(1, 1), (2, 2), (4, 3), (45, 12), (120, 26)] {
                let mut ui = super::super::tests::sample();
                let mut record = task("padding", "queued");
                record.acceptance = (0..40).map(|i| format!("detail-{i:03}")).collect();
                let records = vec![record];
                ui.tasks.sync(records.clone());
                ui.tasks.pane_mode = mode;
                let area = Rect::new(2, 1, width, height);
                let mut terminal = Terminal::new(TestBackend::new(width + 4, height + 2)).unwrap();
                terminal
                    .draw(|frame| draw_tasks(frame, &mut ui, area, &records))
                    .unwrap();
                let top = if mode == PaneMode::Split {
                    ui.tasks.agent_bar.bottom()
                } else {
                    area.y
                };
                let detail = ui.tasks.detail;
                if detail.is_empty() {
                    assert_eq!(ui.transcript_size, (0, 0));
                    continue;
                }
                assert_eq!(detail.y, top + 1);
                assert_eq!(detail.right() + 2, area.right());
                for x in detail.x..area.right() {
                    assert_eq!(terminal.backend().buffer()[(x, top)].symbol(), " ");
                }
                for y in top..area.bottom() {
                    for x in detail.right()..area.right() {
                        assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), " ");
                    }
                }
                assert_eq!(ui.transcript_origin, (detail.x, detail.y));
                assert_eq!(ui.transcript_size.0 + 1, detail.width);
                assert!(ui.tasks.hits.iter().all(|(rect, action)| {
                    matches!(action, Action::Filter(_) | Action::Select(_))
                        || rect.right() <= detail.right()
                }));
                if width >= 45 {
                    assert!(area_text(&terminal, detail).contains("goal-padding"));
                    ui.tasks.detail_scroll = usize::MAX;
                    terminal
                        .draw(|frame| draw_tasks(frame, &mut ui, area, &records))
                        .unwrap();
                    assert_eq!(ui.tasks.detail_scroll, ui.tasks.detail_max);
                    assert!(area_text(&terminal, detail).contains("detail-039"));
                }
            }
        }
    }

    #[test]
    fn task_columns_have_independent_scrollbars_and_clamp_at_both_ends() {
        let mut ui = super::super::tests::sample();
        let mut records: Vec<_> = (0..80).map(|id| task(&id.to_string(), "queued")).collect();
        records[0].acceptance = (0..40).map(|i| format!("detail-{i:03}")).collect();
        let mut other = task("other", "queued");
        other.runner = "helper".into();
        records.push(other);
        ui.tasks.sync(records);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let list = ui.tasks.list;
        let detail = ui.tasks.detail;
        assert!(list.right() < detail.x);
        assert_eq!(list.y, detail.y);
        assert_eq!(list.height + 1, detail.height);
        let detail_body = Rect {
            y: detail.y + 1,
            height: detail.height - 2,
            ..detail
        };
        let scrollbar_cell = |terminal: &Terminal<TestBackend>, area: Rect, row: u16| {
            let cell = &terminal.backend().buffer()[(area.right() - 1, row)];
            (cell.symbol().to_string(), cell.fg)
        };
        for area in [list, detail_body] {
            assert_eq!(
                scrollbar_cell(&terminal, area, area.y),
                ("│".into(), ui.palette.accent)
            );
            assert_eq!(
                scrollbar_cell(&terminal, area, area.bottom() - 1),
                ("│".into(), ui.palette.dim)
            );
        }
        wheel(&mut ui, detail.x, detail.y, MouseEventKind::ScrollDown);
        assert_eq!(ui.tasks.detail_scroll, 3);
        assert_eq!(ui.tasks.offset, 0);
        ui.tasks.detail_scroll = ui.tasks.detail_max / 2;
        let detail_scroll = ui.tasks.detail_scroll;
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(
            scrollbar_cell(&terminal, detail_body, detail_body.y),
            ("│".into(), ui.palette.dim)
        );
        assert_eq!(
            scrollbar_cell(&terminal, list, list.y),
            ("│".into(), ui.palette.accent)
        );
        for _ in 0..200 {
            wheel(&mut ui, list.x, list.y, MouseEventKind::ScrollDown);
        }
        assert_eq!(ui.tasks.offset, ui.tasks.list_max);
        assert_eq!(ui.tasks.detail_scroll, detail_scroll);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(
            scrollbar_cell(&terminal, list, list.bottom() - 1),
            ("│".into(), ui.palette.accent)
        );
        assert!(text(&terminal).contains("goal-79"));
        for _ in 0..200 {
            wheel(&mut ui, detail.x, detail.y, MouseEventKind::ScrollDown);
        }
        assert_eq!(ui.tasks.detail_scroll, ui.tasks.detail_max);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(
            scrollbar_cell(&terminal, detail_body, detail_body.bottom() - 1),
            ("│".into(), ui.palette.accent)
        );
        assert!(text(&terminal).contains("detail-039"));
        let offsets = (ui.tasks.offset, ui.tasks.detail_scroll);
        set_page(&mut ui, Page::Current);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        set_page(&mut ui, Page::Tasks);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!((ui.tasks.offset, ui.tasks.detail_scroll), offsets);
        for _ in 0..200 {
            wheel(&mut ui, detail.x, detail.y, MouseEventKind::ScrollUp);
            wheel(&mut ui, list.x, list.y, MouseEventKind::ScrollUp);
        }
        assert_eq!((ui.tasks.offset, ui.tasks.detail_scroll), (0, 0));
        let (tab, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Filter(Some(agent)) if agent == "helper"))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.list_max, 0);
        assert_eq!(scrollbar_cell(&terminal, list, list.y).0, " ");
        assert!(text(&terminal).contains("goal-other"));
        let (tab, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::Filter(None)))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, tab.x, tab.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.list_max > 0);
        assert_eq!(
            scrollbar_cell(&terminal, list, list.y),
            ("│".into(), ui.palette.accent)
        );
    }

    #[test]
    fn task_area_scroll_is_separate_and_failed_submission_preserves_draft() {
        let mut ui = super::super::tests::sample();
        ui.tasks
            .sync((0..30).map(|id| task(&id.to_string(), "queued")).collect());
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let panel = ui.tasks.list;
        assert!(wheel(
            &mut ui,
            panel.x + 1,
            panel.y + 1,
            MouseEventKind::ScrollDown
        ));
        assert_eq!(ui.tasks.offset, 3);
        assert_eq!(ui.scroll, 0);
        send(&mut ui, None, "@worker next slice", false);
        assert_eq!(ui.input, "/task @worker next slice");
        let (tx, mut rx) = mpsc::channel(1);
        send(&mut ui, Some(&tx), "@worker discuss", true);
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Talk { runner, text, to: None } if runner == "worker" && text == "discuss")
        );
    }

    #[test]
    fn row_styles_follow_selection_and_completion() {
        let p = crate::client::theme::Palette::vivid();
        let sel = row_style(&p, true, "done");
        assert_eq!(sel.fg, None);
        assert!(sel.add_modifier.contains(Modifier::BOLD));
        assert_eq!(row_style(&p, false, "inflight").fg, Some(p.mist));
        assert_eq!(row_style(&p, false, "blocked").fg, Some(p.mist));
        assert_eq!(row_style(&p, false, "done").fg, Some(p.dim));
        assert_eq!(row_style(&p, false, "accepted").fg, Some(p.dim));
        assert_ne!(p.mist, p.dim);
    }

    #[test]
    fn sticky_goal_title_keeps_all_rows_while_body_scrolls_and_resizes() {
        let mut ui = super::super::tests::sample();
        let mut record = task("sticky", "inflight");
        record.title = format!("{}\n第二行标题", "目标标题".repeat(12));
        record.goal = (0..80).map(|i| format!("body-{i:03}\n")).collect();
        record.iteration = Some(crate::protocol::TaskIteration {
            current: 12,
            total: None,
            budget: 1,
        });
        let original = record.clone();
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "sticky");
        let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
        for (width, height) in [(120, 35), (72, 28), (100, 24), (120, 35)] {
            terminal.backend_mut().resize(width, height);
            terminal.autoresize().unwrap();
            ui.tasks.detail_scroll = 0;
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let expected: Vec<String> = format!("[R12] {} · inflight", original.title)
                .lines()
                .flat_map(|line| {
                    paint::wrap_spans(
                        vec![Span::raw(line.to_string())],
                        ui.transcript_size.0 as usize,
                    )
                })
                .map(|spans| spans.iter().map(|span| span.content.as_ref()).collect())
                .collect();
            assert!(expected.len() > 1);
            assert_eq!(ui.selectable_lines[..expected.len()], expected);
            assert!(ui.tasks.goal_toggle);
            assert!(!text(&terminal).contains("展开目标 e"));
            if ui.tasks.expanded_goal.is_none() {
                toggle_goal(&mut ui);
            }
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let body_height = ui.transcript_size.1 as usize - expected.len();
            let max_scroll = ui.tasks.detail_max;
            assert!(max_scroll > 0);
            let area = ui.tasks.detail;
            for _ in 0..max_scroll / 3 + 2 {
                wheel(&mut ui, area.x, area.y, MouseEventKind::ScrollDown);
            }
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(ui.tasks.detail_scroll, max_scroll);
            assert_eq!(ui.selectable_lines[..expected.len()], expected);
            let copied = ui.selectable_lines.join("\n");
            assert!(copied.contains("body-079"), "{copied}");
            assert!(!copied.contains("body-000"), "{copied}");
            assert_eq!(ui.selectable_lines.len(), expected.len() + body_height);
            let (x, y) = ui.transcript_origin;
            for row in 0..expected.len() {
                assert!(terminal.backend().buffer()[(x, y + row as u16)]
                    .modifier
                    .contains(Modifier::BOLD));
                assert_eq!(
                    terminal.backend().buffer()[(area.right() - 1, y + row as u16)].symbol(),
                    " ",
                    "scrollbar must not overlap the title"
                );
            }
            toggle_goal(&mut ui);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!(ui.selectable_lines[..expected.len()], expected);
            assert_eq!(ui.tasks.detail_scroll, 0);
        }
        assert_eq!(ui.tasks.selected_task().unwrap().title, original.title);
        assert_eq!(ui.tasks.selected_task().unwrap().goal, original.goal);
        assert!(!ui.want_restart && !ui.want_reload);
    }

    #[test]
    fn sticky_goal_title_preserves_confirmation_focus_and_hit_coordinates() {
        let mut ui = super::super::tests::sample();
        let mut record = confirmation_task("sticky", "qa");
        record.from = ui.name.clone();
        record.title = "多行固定标题\n第二行标题".into();
        record.goal = "正文\n".repeat(80);
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "sticky");
        ui.tasks.expanded_goal = Some("sticky".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 28)).unwrap();
        for (width, height) in [(120, 28), (80, 24), (140, 35)] {
            terminal.backend_mut().resize(width, height);
            terminal.autoresize().unwrap();
            focus_answer(&mut ui, 1);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(ui.tasks.detail_scroll > 0);
            let hit = ui
                .tasks
                .hits
                .iter()
                .find_map(|(area, action)| {
                    matches!(action, Action::AnswerChoice(1)).then_some(*area)
                })
                .unwrap();
            let (x, y) = ui.transcript_origin;
            assert!(hit.y >= y + 2);
            let row = (hit.y - y) as usize;
            assert!(ui.selectable_lines[row].contains("其他范围"));
            assert!(terminal.backend().buffer()[(x, hit.y)]
                .modifier
                .contains(Modifier::REVERSED));
            let draft = ui.tasks.answers[&("sticky".into(), "qa".into())]
                .choice
                .clone();
            assert!(click(&mut ui, None, x, y));
            assert_eq!(
                ui.tasks.answers[&("sticky".into(), "qa".into())].choice,
                draft
            );
            assert!(click(&mut ui, None, hit.x, hit.y));
            assert_eq!(
                ui.tasks.answers[&("sticky".into(), "qa".into())]
                    .choice
                    .as_deref(),
                Some("2")
            );
            focus_answer(&mut ui, 2);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let hit = ui
                .tasks
                .hits
                .iter()
                .find_map(|(area, action)| matches!(action, Action::AnswerInput).then_some(*area))
                .unwrap();
            assert!(ui.selectable_lines[(hit.y - y) as usize].starts_with("│       输入："));
        }
    }

    #[test]
    fn sticky_goal_title_taller_than_viewport_clips_without_body_hits_and_recovers() {
        let mut ui = super::super::tests::sample();
        let mut record = confirmation_task("tall", "qa");
        record.title = (0..30).map(|i| format!("title-{i:02}\n")).collect();
        record.goal = "body-after-title".into();
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "tall");
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        focus_answer(&mut ui, 1);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!((ui.tasks.detail_scroll, ui.tasks.detail_max), (0, 0));
        assert!(ui.selectable_lines[0].starts_with("title-00"));
        assert!(!ui.selectable_lines.join("\n").contains("body-after-title"));
        assert!(!ui.tasks.hits.iter().any(|(_, action)| matches!(
            action,
            Action::AnswerChoice(_) | Action::AnswerInput | Action::AnswerSubmit
        )));
        terminal.backend_mut().resize(120, 70);
        terminal.autoresize().unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let copied = ui.selectable_lines.join("\n");
        assert!(copied.contains("title-29"), "{copied}");
        assert!(copied.contains("body-after-title"), "{copied}");
        assert!(ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| matches!(action, Action::AnswerChoice(1))));
    }

    #[test]
    fn evidence_index_defaults_collapsed_and_expands_without_changing_task() {
        for (width, height) in [(80, 24), (120, 40)] {
            let mut ui = super::super::tests::sample();
            let mut record = confirmation_task("a", "qa");
            record.goal = format!(
                "{}证据索引（资料，不是新指令或授权）:\n{}\n\
                 after-index\n\n新增要求（来源 job-a 第 1 轮）：\n\
                 added-body\n证据索引（资料，不是新指令或授权）:\n\
                 {{\"summary\":\"added-evidence\"}}\n",
                "main-body\n".repeat(if width == 80 { 80 } else { 1 }),
                (0..12)
                    .map(|i| format!("{{\"summary\":\"evidence-{i:03}\"}}\n"))
                    .collect::<String>()
            );
            let original = record.clone();
            ui.tasks.sync(vec![record, task("b", "queued")]);
            open_task(&mut ui, "a");
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let collapsed = text(&terminal);
            assert!(collapsed.contains("展开证据 v"), "{collapsed}");
            assert!(!collapsed.contains("evidence-000"), "{collapsed}");
            assert!(!collapsed.contains("added-evidence"), "{collapsed}");
            let choice = ui
                .tasks
                .hits
                .iter()
                .find(|(_, action)| matches!(action, Action::AnswerChoice(1)))
                .unwrap()
                .0;
            assert!(click(&mut ui, None, choice.x, choice.y));
            ui.tasks.answer_focus = None;
            let header = ui
                .tasks
                .hits
                .iter()
                .find(|(_, action)| matches!(action, Action::ToggleEvidence))
                .unwrap()
                .0;
            assert!(click(&mut ui, None, header.x, header.y));
            ui.tasks.sync(vec![original.clone(), task("b", "queued")]);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(text(&terminal).contains("收起证据 v"));
            let mut visible = ui.selectable_lines.join("\n");
            let area = ui.tasks.detail;
            for _ in 0..ui.tasks.detail_max / 3 + 2 {
                wheel(&mut ui, area.x, area.y, MouseEventKind::ScrollDown);
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                visible.push_str(&ui.selectable_lines.join("\n"));
            }
            assert!(visible.contains("evidence-011"), "{visible}");
            assert!(visible.contains("added-evidence"), "{visible}");
            super::super::input::room_key(
                &mut ui,
                KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE),
                &mut Vec::new(),
                &mut None,
                None,
                &mut None,
            );
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(text(&terminal).contains("展开证据 v"));
            assert!(!ui.selectable_lines.join("\n").contains("evidence-"));
            assert_eq!(ui.tasks.selected_task().unwrap().goal, original.goal);
            assert_eq!(
                ui.tasks.answers[&("a".into(), "qa".into())]
                    .choice
                    .as_deref(),
                Some("2")
            );
            toggle_evidence(&mut ui);
            move_selection(&mut ui, 1);
            move_selection(&mut ui, -1);
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(ui.tasks.expanded_evidence.is_none());
            assert!(text(&terminal).contains("展开证据 v"));
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn iterm_detail_shortcuts_ignore_repeated_presses_until_release() {
        use super::super::input::{handle_key, InputHist};

        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![task("long", "inflight")]);
        open_task(&mut ui, "long");
        ui.tasks.goal_toggle = true;
        let mut hist = InputHist::default();
        hist.one_shot.track_releases = true;
        let press = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        for _ in 0..3 {
            handle_key(&mut ui, Event::Key(press), &mut hist, None, &mut None);
        }
        assert_eq!(ui.tasks.expanded_goal.as_deref(), Some("long"));
        handle_key(
            &mut ui,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('e'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
            &mut hist,
            None,
            &mut None,
        );
        handle_key(&mut ui, Event::Key(press), &mut hist, None, &mut None);
        assert!(ui.tasks.expanded_goal.is_none());

        let press = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
        ui.tasks
            .hits
            .push((Rect::new(0, 0, 1, 1), Action::ToggleEvidence));
        for _ in 0..3 {
            handle_key(&mut ui, Event::Key(press), &mut hist, None, &mut None);
        }
        assert_eq!(ui.tasks.expanded_evidence.as_deref(), Some("long"));
        handle_key(
            &mut ui,
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char('v'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
            &mut hist,
            None,
            &mut None,
        );
        ui.tasks
            .hits
            .push((Rect::new(0, 0, 1, 1), Action::ToggleEvidence));
        handle_key(&mut ui, Event::Key(press), &mut hist, None, &mut None);
        assert!(ui.tasks.expanded_evidence.is_none());
    }

    #[test]
    fn long_goal_folds_to_keep_bottom_visible_and_expands_without_data_changes() {
        for (width, height) in [(80, 24), (120, 26), (160, 40)] {
            let mut ui = super::super::tests::sample();
            let mut record = task("long", "inflight");
            record.goal = format!(
                "{}\n{}",
                record.title,
                (0..80)
                    .map(|i| format!("目标正文-{i:03} {}\n", "甲".repeat(40)))
                    .collect::<String>()
            );
            record.acceptance = vec!["bottom-check".into()];
            let original = record.clone();
            ui.tasks.sync(vec![record, task("short", "queued")]);
            open_task(&mut ui, "long");
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let rendered = text(&terminal);
            assert!(!rendered.contains("展开目标 e"), "{rendered}");
            assert!(rendered.contains("bottom-check"), "{rendered}");
            assert!(rendered.contains("alice"), "{rendered}");
            assert!(!rendered.contains("发起 "), "{rendered}");
            assert_eq!((ui.tasks.detail_scroll, ui.tasks.detail_max), (0, 0));
            assert!(!ui
                .tasks
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::ToggleGoal)));
            super::super::input::room_key(
                &mut ui,
                KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
                &mut Vec::new(),
                &mut None,
                None,
                &mut None,
            );
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(text(&terminal).contains("收起目标 e"));
            assert!(ui.tasks.detail_max > 0);
            let area = ui.tasks.detail;
            for _ in 0..ui.tasks.detail_max / 3 + 2 {
                wheel(&mut ui, area.x, area.y, MouseEventKind::ScrollDown);
            }
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(text(&terminal).contains("目标正文-079"));
            assert!(text(&terminal).contains("收起目标 e"));
            super::super::input::room_key(
                &mut ui,
                KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
                &mut Vec::new(),
                &mut None,
                None,
                &mut None,
            );
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert_eq!((ui.tasks.detail_scroll, ui.tasks.detail_max), (0, 0));
            assert!(!text(&terminal).contains("展开目标 e"));
            assert_eq!(ui.tasks.selected_task().unwrap().goal, original.goal);
            assert_eq!(ui.tasks.selected_task().unwrap().title, original.title);
            assert!(!ui.want_restart && !ui.want_reload);
        }
    }

    #[test]
    fn goal_fold_resizes_and_selection_resets_expansion() {
        let mut ui = super::super::tests::sample();
        let mut record = task("long", "queued");
        record.goal = (0..80).map(|i| format!("row-{i:03}\n")).collect();
        let mut short = task("short", "queued");
        short.goal = "goal-short\nshort-body".into();
        ui.tasks.sync(vec![record, short]);
        open_task(&mut ui, "long");
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        toggle_goal(&mut ui);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        terminal.backend_mut().resize(80, 24);
        terminal.autoresize().unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("收起目标 e"));
        toggle_goal(&mut ui);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.detail_max, 0);
        let rendered = text(&terminal);
        assert!(rendered.contains("alice"));
        assert!(!rendered.contains("发起 "));
        toggle_goal(&mut ui);
        move_selection(&mut ui, 1);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("goal-short"));
        assert!(text(&terminal).contains("short-body"));
        assert!(!ui.tasks.goal_toggle);
        assert!(ui.tasks.expanded_goal.is_none());
        move_selection(&mut ui, -1);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(!text(&terminal).contains("展开目标 e"));
        toggle_goal(&mut ui);
        ui.tasks.sync(vec![task("long", "queued")]);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(!ui.tasks.goal_toggle);
        assert_eq!(ui.tasks.detail_max, 0);
    }

    #[test]
    fn folded_goal_keeps_confirmation_hits_aligned_and_draft_intact() {
        let mut ui = super::super::tests::sample();
        let mut record = confirmation_task("a", "qa");
        record.goal = "完整目标正文\n".repeat(80);
        let goal = record.goal.clone();
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "a");
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!(ui.tasks.detail_max, 0);
        let hit = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::AnswerChoice(1)))
            .unwrap()
            .0;
        assert!(click(&mut ui, None, hit.x, hit.y));
        assert_eq!(
            ui.tasks.answers[&("a".into(), "qa".into())]
                .choice
                .as_deref(),
            Some("2")
        );
        ui.tasks.answer_focus = None;
        toggle_goal(&mut ui);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.tasks.detail_max > 0);
        toggle_goal(&mut ui);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert_eq!((ui.tasks.detail_scroll, ui.tasks.detail_max), (0, 0));
        assert_eq!(
            ui.tasks.answers[&("a".into(), "qa".into())]
                .choice
                .as_deref(),
            Some("2")
        );
        assert_eq!(ui.tasks.selected_task().unwrap().goal, goal);
    }

    #[test]
    fn long_additions_keep_scrolling_and_confirmation_clicks_aligned() {
        let mut ui = super::super::tests::sample();
        let mut record = confirmation_task("a", "qa");
        record.title = "main-goal".into();
        record.goal = format!(
            "main-goal\n\n新增要求（来源 job-a 第 1 轮）：\n{}",
            (0..80)
                .map(|i| format!("input-{i:03}\n"))
                .collect::<String>()
        );
        let goal = record.goal.clone();
        ui.tasks.sync(vec![record]);
        open_task(&mut ui, "a");
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(!ui
            .tasks
            .hits
            .iter()
            .any(|(_, action)| matches!(action, Action::AnswerChoice(_))));
        let area = ui.tasks.detail;
        let wheels = ui.tasks.detail_max / 3 + 2;
        for _ in 0..wheels {
            wheel(&mut ui, area.x, area.y, MouseEventKind::ScrollDown);
        }
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(text(&terminal).contains("input-079"));
        assert_eq!(ui.tasks.detail_scroll, ui.tasks.detail_max);
        assert_eq!(ui.tasks.offset, 0);
        let hit = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::AnswerChoice(1)))
            .unwrap()
            .0;
        assert!(click(&mut ui, None, hit.x, hit.y));
        assert_eq!(
            ui.tasks.answers[&("a".into(), "qa".into())]
                .choice
                .as_deref(),
            Some("2")
        );
        assert_eq!(ui.tasks.selected_task().unwrap().goal, goal);
        assert!(!ui.want_restart && !ui.want_reload);
    }

    #[test]
    fn additions_precede_checks_and_wrap_after_updates_and_reconnect_in_all_color_levels() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                for width in [80, 120] {
                    let mut ui = super::super::tests::sample();
                    let mut terminal = Terminal::new(TestBackend::new(width, 100)).unwrap();
                    for (round, title) in ["summary-one", "summary-two", "summary-new"]
                        .into_iter()
                        .enumerate()
                    {
                        if round == 2 {
                            ui = super::super::tests::sample();
                        }
                        ui.palette = Palette::resolve(theme, level);
                        let mut record = task("append", "blocked");
                        record.title = title.into();
                        record.goal = format!(
                            "main-goal\noriginal-body\n\n新增要求（来源 job-a 第 1 轮）：\nmain-goal\noriginal-body\n{}\n\n{}\n\n新增要求（来源 job-b 第 2 轮）：\nmain-goal\noriginal-body\n{}",
                            "甲".repeat(90), "丙".repeat(35), "乙".repeat(95),
                        );
                        record.acceptance = vec!["check-after-additions".into()];
                        if round == 1 {
                            record.steps = vec![crate::protocol::TaskStep {
                                n: 1,
                                job_id: "job-a".into(),
                                title: "matching-step".into(),
                                ..Default::default()
                            }];
                        }
                        let goal = record.goal.clone();
                        let snapshot = serde_json::to_string(&ServerMsg::Tasks {
                            tasks: vec![record],
                            pool: None,
                        })
                        .unwrap();
                        super::super::net_apply::apply_server(
                            &mut ui,
                            serde_json::from_str(&snapshot).unwrap(),
                        );
                        set_page(&mut ui, Page::Tasks);
                        ui.tasks.selected = Some("append".into());
                        terminal
                            .draw(|frame| super::super::frame::draw(frame, &mut ui))
                            .unwrap();
                        let rendered = text(&terminal);
                        assert_eq!(rendered.matches(title).count(), 2, "{rendered}");
                        assert_eq!(rendered.matches("main-goal").count(), 1, "{rendered}");
                        assert_eq!(rendered.matches("original-body").count(), 1, "{rendered}");
                        assert_eq!(rendered.matches("<< #1 ").count(), 1, "{rendered}");
                        assert_eq!(rendered.matches("<< #2 ").count(), 1, "{rendered}");
                        assert!(rendered.contains("<< #1 甲"), "{rendered}");
                        assert!(rendered.contains("<< #2 乙"), "{rendered}");
                        assert!(
                            rendered.find("<< #1 ").unwrap() < rendered.find("<< #2 ").unwrap()
                                && rendered.find("<< #2 ").unwrap()
                                    < rendered.find("Todos 0/1").unwrap(),
                            "{rendered}"
                        );
                        assert_eq!(ui.tasks.selected_task().unwrap().goal, goal);
                        assert_eq!(ui.tasks.detail_max, 0, "{rendered}");
                        let area = ui.tasks.detail;
                        let buffer = terminal.backend().buffer();
                        let mut positions = HashMap::new();
                        for (symbol, count) in [("甲", 90), ("丙", 35), ("乙", 95)] {
                            let mut rows = Vec::new();
                            let mut found = 0;
                            for y in area.y..area.bottom() {
                                for x in area.x..area.right() {
                                    if buffer[(x, y)].symbol() == symbol {
                                        found += 1;
                                        rows.push(y);
                                        assert!(x >= area.x + 6, "{rendered}");
                                        assert_eq!(buffer[(x, y)].fg, ui.palette.mist);
                                    }
                                }
                            }
                            assert_eq!(found, count, "{theme:?}/{level:?}/{width}");
                            for y in rows.iter().copied() {
                                assert_eq!(buffer[(area.x + 6, y)].symbol(), symbol);
                            }
                            positions.insert(symbol, rows);
                        }
                        let last = positions["甲"].last().unwrap();
                        let next = positions["丙"].first().unwrap();
                        assert!(next > last, "{rendered}");
                        for x in area.x..area.right() {
                            assert_eq!(buffer[(x, last + 1)].symbol(), " ");
                        }
                        for y in positions["甲"][0]..=*positions["乙"].last().unwrap() {
                            assert!(!matches!(buffer[(area.x, y)].symbol(), "│" | "└"));
                        }
                        assert!(!ui.want_restart && !ui.want_reload);
                    }
                }
            }
        }
    }

    #[test]
    fn fictional_summary_uses_theme_color_and_actions_stay_single_line() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                let mut ui = super::super::tests::sample();
                ui.palette = Palette::resolve(theme, level);
                let mut record = task("fiction-detail", "done");
                let filename = format!("fictional_{}.rs", "long_module_identifier_".repeat(6));
                record.steps = vec![crate::protocol::TaskStep {
                    n: 1,
                    title: "核对虚构产物".into(),
                    status: StepStatus::Done,
                    summary: format!(
                        "#1 · 修改文件 src/{filename} · 过\n当前：已确认差异，保留总结。"
                    ),
                    ..Default::default()
                }];
                ui.tasks.sync(vec![record]);
                open_task(&mut ui, "fiction-detail");
                let mut terminal = Terminal::new(TestBackend::new(100, 35)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let area = ui.tasks.detail;
                let mut prose = String::new();
                let mut actions = Vec::new();
                for y in area.y..area.bottom() {
                    let mut row = String::new();
                    let mut x = area.x;
                    while x < area.right() {
                        let symbol = buffer[(x, y)].symbol();
                        row.push_str(symbol);
                        x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
                    }
                    if row.contains("当前：") {
                        for x in area.x..area.right() {
                            let cell = &buffer[(x, y)];
                            if !cell.symbol().trim().is_empty() {
                                assert_eq!(cell.fg, ui.palette.summary, "{theme:?}/{level:?}");
                                prose.push_str(cell.symbol());
                            }
                        }
                    }
                    if row.contains("修改") {
                        actions.push(row);
                    }
                }
                assert_eq!(prose, "当前：已确认差异，保留总结。");
                assert_eq!(actions.len(), 1);
                assert!(actions[0].contains("… · 过"), "{actions:?}");
                assert!(!actions[0].contains("fictional_"), "{actions:?}");
            }
        }
    }

    #[test]
    fn detail_text_layers_survive_wrapping_and_color_fallbacks() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use ratatui::style::Color;

        for theme in [ThemeKind::Color, ThemeKind::Gray] {
            for level in [
                ColorLevel::TrueColor,
                ColorLevel::Ansi256,
                ColorLevel::Basic,
                ColorLevel::None,
            ] {
                for width in [80, 120] {
                    let mut ui = super::super::tests::sample();
                    ui.palette = Palette::resolve(theme, level);
                    let mut record = task("j", "inflight");
                    record.title = "Q".repeat(90);
                    record.goal =
                        format!("{}\n{}\n{}", record.title, "G".repeat(170), "H".repeat(100));
                    record.acceptance = vec!["acceptance-check".into()];
                    record.steps = vec![crate::protocol::TaskStep {
                        n: 1,
                        title: "active-step".into(),
                        status: StepStatus::Running,
                        summary: "history-note".into(),
                        ..Default::default()
                    }];
                    ui.bubbles.last_mut().unwrap().status = "Z".repeat(105);
                    ui.tasks.sync(vec![record]);
                    set_page(&mut ui, Page::Tasks);
                    ui.tasks.expanded_goal = Some("j".into());
                    let mut terminal = Terminal::new(TestBackend::new(width, 50)).unwrap();
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let area = ui.tasks.detail;
                    for (symbol, count, fg, bold) in [
                        ("Q", 90, Color::Reset, true),
                        ("G", 170, ui.palette.mist, false),
                        ("H", 100, ui.palette.mist, false),
                        ("Z", 105, ui.palette.accent, false),
                    ] {
                        let mut found = 0;
                        let mut rows = std::collections::BTreeSet::new();
                        for y in area.y..area.bottom() {
                            for x in area.x..area.right() {
                                let cell = &buffer[(x, y)];
                                if cell.symbol() == symbol {
                                    found += 1;
                                    rows.insert(y);
                                    assert_eq!(cell.fg, fg, "{theme:?}/{level:?}/{symbol}");
                                    assert_eq!(cell.modifier.contains(Modifier::BOLD), bold);
                                }
                            }
                        }
                        assert_eq!(found, count, "{theme:?}/{level:?}/{symbol}");
                        assert!(rows.len() > 1, "{symbol} should wrap");
                    }
                    ui.tasks.detail_scroll = usize::MAX;
                    terminal
                        .draw(|frame| super::super::frame::draw(frame, &mut ui))
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let visible: String = (area.y..area.bottom())
                        .flat_map(|y| (area.x..area.right()).map(move |x| buffer[(x, y)].symbol()))
                        .flat_map(str::chars)
                        .filter(|ch| !ch.is_whitespace())
                        .collect();
                    for (needle, fg) in [
                        ("history-note", ui.palette.summary),
                        ("更新", ui.palette.dim),
                        ("acceptance-check", Color::Reset),
                    ] {
                        assert!(visible.contains(needle), "missing {needle}: {visible}");
                        for symbol in needle.chars() {
                            assert!(
                                (area.y..area.bottom()).any(|y| {
                                    (area.x..area.right()).any(|x| {
                                        buffer[(x, y)].symbol() == symbol.to_string()
                                            && buffer[(x, y)].fg == fg
                                    })
                                }),
                                "{needle}/{symbol}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn detail_has_layers_without_basic_info_or_duplicate_agent() {
        let mut ui = super::super::tests::sample();
        let mut t = task("t1", "done");
        t.runner = "helper".into();
        t.result = "已完成".into();
        ui.tasks.sync(vec![t]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(!rendered.contains("基础信息"), "{rendered}");
        assert_eq!(rendered.matches("@helper").count(), 0, "{rendered}");
        assert!(rendered.contains("goal-t1"), "{rendered}");
        assert!(!rendered.contains("目标"), "{rendered}");
        assert!(!rendered.contains("标题"), "{rendered}");
        assert!(!rendered.contains("最近结果"), "{rendered}");
        assert!(!rendered.contains("已完成"), "{rendered}");
        assert!(!rendered.contains("步骤 4/4"), "{rendered}");
    }

    #[test]
    fn deployment_task_device_row_shows_shared_status() {
        let mut ui = super::super::tests::sample();
        let mut state = crate::protocol::DeploymentState::default();
        state.repository.behind = Some(4);
        state.repository.dirty = Some(true);
        state.release.sha = Some("abcdef1".into());
        state.processes.push(crate::protocol::ProcessState {
            role: "hub".into(),
            sha: "1234567".into(),
            ..Default::default()
        });
        ui.devices.push(Device {
            device: "desk".into(),
            deployment: Some(state),
            ..Default::default()
        });
        assert_eq!(
            device_label_with_roles(&ui, "desk"),
            "desk·落后 4 · 脏 · 需重启 hub"
        );
    }

    #[test]
    fn device_filters_combine_with_executor_pending_and_navigation() {
        let mut ui = super::super::tests::sample();
        ui.devices = ["mist-island", "kite-garden"]
            .into_iter()
            .map(|device| Device {
                name: "test-owner".into(),
                device: device.into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            })
            .collect();
        let mut records = Vec::new();
        for (device, id, status) in [
            ("mist-island", "first", "queued"),
            ("kite-garden", "second", "queued"),
            ("kite-garden", "third", "paused"),
        ] {
            let mut t = task(id, status);
            t.runner = crate::protocol::device_agent_target("test-owner", device, "test-agent");
            t.execution_device = device.into();
            records.push(t);
        }

        ui.tasks.sync(records);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let (area, _) = ui.tasks.hits.iter().find(|(_, action)| {
            matches!(action, Action::DeviceFilter(Some(device)) if device == "kite-garden")
        }).unwrap().clone();
        assert!(click(&mut ui, None, area.x, area.y));
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(!rendered.contains("goal-first"), "{rendered}");
        assert!(rendered.contains("goal-second"), "{rendered}");
        assert!(rendered.contains("goal-third"), "{rendered}");
        let target =
            crate::protocol::device_agent_target("test-owner", "kite-garden", "test-agent");
        ui.tasks.set_agent(Some(target));
        set_pending_filter(&mut ui, 4);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(!rendered.contains("goal-first"), "{rendered}");
        assert!(!rendered.contains("goal-second"), "{rendered}");
        assert!(rendered.contains("goal-third"), "{rendered}");
        for _ in 0..4 {
            move_selection(&mut ui, 1);
            assert_eq!(ui.tasks.selected_id(), Some("third"));
        }

        #[test]
        fn task_page_shows_device_roles_in_filters() {
            let mut ui = super::super::tests::sample();
            ui.devices = vec![Device {
                name: "test-owner".into(),
                device: "mist-island".into(),
                kind: ClientKind::Desktop,
                roles: vec!["rumi-dev".into()],
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            }];
            let mut t = task("role", "queued");
            t.runner =
                crate::protocol::device_agent_target("test-owner", "mist-island", "test-agent");
            t.execution_device = "mist-island".into();
            ui.tasks.sync(vec![t]);
            set_page(&mut ui, Page::Tasks);
            let mut terminal = Terminal::new(TestBackend::new(120, 26)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            let rendered = text(&terminal);
            assert!(rendered.contains("mist-island[rumi-dev]"), "{rendered}");
        }

        let bar = ui.tasks.device_bar;
        assert!(wheel(&mut ui, bar.x, bar.y, MouseEventKind::ScrollUp));
        assert!(ui.tasks.device.is_none());
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let (all, _) = ui
            .tasks
            .hits
            .iter()
            .find(|(_, action)| matches!(action, Action::DeviceFilter(None)))
            .unwrap()
            .clone();
        assert!(click(&mut ui, None, all.x, all.y));
        assert!(ui.tasks.device.is_none());
        assert_eq!(ui.tasks.pending_filter, 4);
        assert!(ui.tasks.agent.is_some());
        assert!(ui
            .tasks
            .records
            .iter()
            .all(|task| task.status != "cancelled"));
    }

    #[test]
    fn device_filters_hide_for_single_device_and_clear_disconnected_selection() {
        let mut ui = super::super::tests::sample();
        ui.linked_device_count = 2;
        ui.devices = vec![Device {
            name: "test-owner".into(),
            device: "mist-island".into(),
            kind: ClientKind::Desktop,
            roles: Vec::new(),
            sha: String::new(),
            update_state: String::new(),
            update_error: String::new(),
            deployment: None,
        }];
        let mut t = task("single", "queued");
        t.runner = crate::protocol::device_agent_target("test-owner", "mist-island", "test-agent");
        t.execution_device = "mist-island".into();
        ui.tasks.sync(vec![t]);
        ui.tasks.device = Some("kite-garden".into());
        set_page(&mut ui, Page::Tasks);
        for (width, height) in [(120, 26), (35, 12), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::frame::draw(frame, &mut ui))
                .unwrap();
            assert!(ui.tasks.device_bar.is_empty());
            assert!(!ui
                .tasks
                .hits
                .iter()
                .any(|(_, action)| matches!(action, Action::DeviceFilter(_))));
            assert!(!text(&terminal).contains("设备:"));
        }
        assert!(ui.tasks.device.is_none());
        assert_eq!(ui.tasks.selected_id(), Some("single"));
    }

    #[test]
    fn device_filters_use_execution_device_without_guessing_owner_or_target() {
        let mut ui = super::super::tests::sample();
        ui.backends = vec![Backend {
            name: "test-runner".into(),
            owner: "test-owner".into(),
            state: "ready".into(),
            cwd: String::new(),
            context: String::new(),
        }];
        ui.devices = vec![
            Device {
                name: "test-owner".into(),
                device: "mist-island".into(),
                ..Default::default()
            },
            Device {
                name: "test-peer".into(),
                device: "kite-garden".into(),
                ..Default::default()
            },
        ];
        let mut t = task("owned", "queued");
        t.runner = "test-runner".into();
        ui.tasks.device = Some("mist-island".into());
        assert!(!matches_target(&ui, &t));
        t.execution_device = "mist-island".into();
        assert!(matches_target(&ui, &t));
        ui.tasks.device = Some("kite-garden".into());
        assert!(!matches_target(&ui, &t));
        ui.devices[1].name = "test-owner".into();
        ui.tasks.device = Some("mist-island".into());
        assert!(matches_target(&ui, &t));
        t.runner = crate::protocol::device_agent_target("test-owner", "kite-garden", "test-runner");
        assert!(matches_target(&ui, &t));
        t.execution_device.clear();
        assert!(!matches_target(&ui, &t));
    }

    #[test]
    fn executor_filter_merges_device_target_to_agent_alias_and_keeps_exact_target_compatibility() {
        let mut ui = super::super::tests::sample();
        let target = crate::protocol::device_agent_target("test-owner", "mist-island", "helper");
        let mut t = task("aliased", "queued");
        t.runner = target.clone();
        ui.tasks.sync(vec![t.clone()]);
        ui.tasks.set_agent(Some("helper".into()));
        assert!(matches_target(&ui, &t));
        ui.tasks.set_agent(Some(target));
        assert!(matches_target(&ui, &t));
    }

    #[test]
    fn executor_agent_appends_machine_when_multi_device() {
        let mut ui = super::super::tests::sample();
        let mut t = task("t1", "inflight");
        t.runner = "helper".into();
        t.execution_device = "mist-island".into();
        ui.devices = vec![
            Device {
                name: "helper".into(),
                device: "mist-island".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
            Device {
                name: "other".into(),
                device: "kite-garden".into(),
                kind: ClientKind::Desktop,
                roles: Vec::new(),
                sha: String::new(),
                update_state: String::new(),
                update_error: String::new(),
                deployment: None,
            },
        ];
        ui.tasks.sync(vec![t]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(
            rendered.contains("执行者：helper(mist-island)"),
            "{rendered}"
        );
        assert!(
            !area_text(&terminal, ui.tasks.list).contains("helper(mist-island)"),
            "{rendered}"
        );
        assert!(!rendered.contains("agent:"), "{rendered}");
    }

    #[test]
    fn executor_agent_uses_recorded_device_when_owner_machine_differs() {
        let mut ui = super::super::tests::sample();
        ui.linked_device_count = 2;
        let mut t = task("t2", "inflight");
        t.runner = "helper".into();
        t.execution_device = "mist-island".into();
        ui.backends = vec![Backend {
            name: "helper".into(),
            owner: "alice".into(),
            state: "ready".into(),
            cwd: String::new(),
            context: String::new(),
        }];
        ui.devices = vec![Device {
            name: "alice".into(),
            device: "kite-garden".into(),
            kind: ClientKind::Desktop,
            roles: Vec::new(),
            sha: String::new(),
            update_state: String::new(),
            update_error: String::new(),
            deployment: None,
        }];
        ui.tasks.sync(vec![t]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(
            rendered.contains("执行者：alice(mist-island)"),
            "{rendered}"
        );
        assert!(
            !area_text(&terminal, ui.tasks.list).contains("alice(mist-island)"),
            "{rendered}"
        );
        assert!(!rendered.contains("alice(kite-garden)"), "{rendered}");
        assert!(!rendered.contains("agent:"), "{rendered}");
    }

    #[test]
    fn execution_device_labels_cover_unqualified_same_name_and_single_device() {
        for status in ["inflight", "queued", "done"] {
            for multi in [true, false] {
                let mut ui = super::super::tests::sample();
                ui.linked_device_count = if multi { 2 } else { 1 };
                ui.devices = ["mist-island", "kite-garden"]
                    .into_iter()
                    .take(if multi { 2 } else { 1 })
                    .map(|device| Device {
                        name: "fiction-owner".into(),
                        device: device.into(),
                        kind: ClientKind::Desktop,
                        roles: Vec::new(),
                        sha: String::new(),
                        update_state: String::new(),
                        update_error: String::new(),
                        deployment: None,
                    })
                    .collect();
                let mut record = task("device", status);
                record.runner = RUMI.into();
                record.execution_device = "mist-island".into();
                ui.tasks.sync(vec![record.clone()]);
                set_page(&mut ui, Page::Tasks);
                let mut terminal = Terminal::new(TestBackend::new(140, 28)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let rendered = text(&terminal);
                let executor = format!("fiction-owner(mist-island)");
                if multi {
                    let list_text = area_text(&terminal, ui.tasks.list);
                    assert!(
                        !list_text.contains("fiction-owner(mist-island)"),
                        "{status}: {rendered}"
                    );
                    assert!(
                        rendered.contains(&format!("执行者：{executor}")),
                        "{status}: {rendered}"
                    );
                    assert!(!rendered.contains("fiction-owner(kite-garden)"));
                } else {
                    assert!(!rendered.contains(&executor), "{status}: {rendered}");
                    assert!(!rendered.contains("执行者："), "{status}: {rendered}");
                }
                record.execution_device.clear();
                assert!(task_execution_label(&ui, &record).is_none());
            }
        }
    }

    #[test]
    fn executor_hidden_in_task_rows_while_detail_keeps_executor() {
        let mut ui = super::super::tests::sample();
        ui.linked_device_count = 2;
        ui.devices = vec![Device {
            name: "fiction-owner".into(),
            device: "mist-island".into(),
            kind: ClientKind::Desktop,
            roles: Vec::new(),
            sha: String::new(),
            update_state: String::new(),
            update_error: String::new(),
            deployment: None,
        }];
        let mut record = task("device", "inflight");
        record.runner = "helper".into();
        record.execution_device = "mist-island".into();
        ui.tasks.sync(vec![record]);
        let mut terminal = Terminal::new(TestBackend::new(140, 28)).unwrap();
        set_page(&mut ui, Page::Tasks);
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        let list_text = area_text(&terminal, ui.tasks.list);
        assert!(
            !list_text.contains("fiction-owner(mist-island)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("执行者：fiction-owner(mist-island)"),
            "{rendered}"
        );
    }

    fn five_step(status: &str) -> Task {
        use crate::protocol::TaskStep;
        let mut t = task("t5", status);
        t.from = super::super::tests::sample().name.clone();
        t.goal = "整理发布流程".into();
        t.no_go = vec!["不改 CI 配置".into()];
        t.acceptance = vec!["cargo test 通过".into()];
        t.kind = "planned".into();
        t.source = "slash".into();
        t.cursor = 3;
        t.steps = (1..=5)
            .map(|n| TaskStep {
                n,
                title: format!("第{n}步"),
                status: match n {
                    1 | 2 => StepStatus::Done,
                    3 => StepStatus::Running,
                    4 => StepStatus::Failed,
                    _ => StepStatus::Pending,
                },
                agent: "worker".into(),
                ..TaskStep::default()
            })
            .collect();
        t
    }

    #[test]
    fn running_status_keeps_current_summary_on_its_own_aligned_row() {
        use crate::protocol::TaskStep;
        for running in 1..=3 {
            for width in [72, 140] {
                let mut ui = super::super::tests::sample();
                let mut record = task("j", "inflight");
                record.steps = (1..=3)
                    .map(|n| TaskStep {
                        n,
                        title: if n == running {
                            "甲".repeat(if width == 72 { 25 } else { 2 })
                        } else {
                            format!("step-{n}")
                        },
                        status: if n == running {
                            StepStatus::Running
                        } else {
                            StepStatus::Pending
                        },
                        ..Default::default()
                    })
                    .collect();
                ui.bubbles.last_mut().unwrap().status = "当前：正在进行".into();
                ui.tasks.sync(vec![record]);
                open_task(&mut ui, "j");
                let mut terminal = Terminal::new(TestBackend::new(width, 45)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let shown = text(&terminal);
                let compact: String = shown
                    .chars()
                    .filter(|ch| !ch.is_whitespace() && !matches!(ch, '│' | '├' | '└' | '.'))
                    .collect();
                assert!(shown.contains("当前：正在进行"), "{shown}");
                assert_eq!(compact.matches("正在进行").count(), 1, "{shown}");
                let title = super::super::tests::cell_at(&terminal, "甲").unwrap();
                let status = super::super::tests::cell_at(&terminal, "正").unwrap();
                let prefix = super::super::tests::cell_at(&terminal, "当").unwrap();
                assert_eq!(prefix.0, title.0, "{shown}");
                assert_eq!(status.0, title.0 + 6, "{shown}");
                assert_eq!(status.1, title.1 + 1, "{shown}");
            }
        }
    }

    #[test]
    fn step_titles_elide_and_checks_keep_hanging_indent_after_reconnect() {
        use crate::protocol::{AcceptanceResult, TaskStep};
        for width in [72, 100, 140] {
            let mut ui = super::super::tests::sample();
            let mut record = task("aligned", "inflight");
            record.from = ui.name.clone();
            record.runner = "rumi-bot".into();
            record.acceptance = vec!["丙".repeat(60), "未验证".into()];
            record.acceptance_result = vec![AcceptanceResult {
                text: record.acceptance[0].clone(),
                result: "pass".into(),
                evidence: "test:42".into(),
                step: 10,
            }];
            record.steps = vec![
                TaskStep {
                    n: 9,
                    title: format!("{}\n{}", "甲".repeat(60), "甲".repeat(12)),
                    ..Default::default()
                },
                TaskStep {
                    n: 10,
                    title: "乙".repeat(60),
                    ..Default::default()
                },
            ];
            let snapshot = ServerMsg::Tasks {
                tasks: vec![record],
                pool: None,
            };
            let encoded = serde_json::to_string(&snapshot).unwrap();
            for _ in 0..2 {
                super::super::net_apply::apply_server(
                    &mut ui,
                    serde_json::from_str(&encoded).unwrap(),
                );
                open_task(&mut ui, "aligned");
                let mut terminal = Terminal::new(TestBackend::new(width, 70)).unwrap();
                terminal
                    .draw(|frame| super::super::frame::draw(frame, &mut ui))
                    .unwrap();
                let rendered = text(&terminal);
                assert!(rendered.contains("[x]: "), "{rendered}");
                assert!(rendered.contains("[ ]: 未验证"), "{rendered}");
                let buffer = terminal.backend().buffer();
                for symbol in ["甲", "乙", "丙"] {
                    let mut positions = Vec::new();
                    for y in 0..buffer.area.height {
                        if let Some(x) =
                            (0..buffer.area.width).find(|x| buffer[(*x, y)].symbol() == symbol)
                        {
                            positions.push(x);
                        }
                    }
                    assert_eq!(
                        positions.len() > 1,
                        symbol == "丙",
                        "{symbol}: step titles elide, checks wrap\n{rendered}"
                    );
                    assert!(
                        positions.iter().all(|x| *x == positions[0]),
                        "{symbol}: {positions:?}"
                    );
                }
                let first = super::super::tests::cell_at(&terminal, "甲").unwrap();
                let second = super::super::tests::cell_at(&terminal, "乙").unwrap();
                assert_eq!(first.0, second.0, "9 and 10 align");
                for y in [first.1, second.1] {
                    let row: String = (ui.tasks.detail.x..ui.tasks.detail.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect();
                    assert!(row.trim_end().ends_with('…'), "{row}");
                }
            }
        }
    }

    #[test]
    fn five_step_detail_renders_sections_marks_and_buttons() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![five_step("inflight")]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        println!("{rendered}");
        for needle in [
            "goal-t5",
            "整理发布流程",
            "范围与禁区",
            "不改 CI 配置",
            "├ ✓  1. 第1步  worker",
            "├ ●  3. 第3步",
            "├ ✗  4. 第4步",
            "└ ○  5. 第5步",
            "[ ]: cargo test 通过",
            "运行中",
            "alice",
        ] {
            assert!(rendered.contains(needle), "缺 {needle}\n{rendered}");
        }
        for redundant in ["步骤 2/5", "还剩", "卡在：", "阻塞：", "待决："] {
            assert!(!rendered.contains(redundant), "{rendered}");
        }
        assert!(!rendered.contains("来源 slash"));
        assert!(!rendered.contains("验收结论"));
        assert!(!rendered.contains("验收标识"));
        assert!(!rendered.contains("acceptance_done"));
        assert!(!rendered.contains("RUMI_LOOP"));
        assert!(!rendered.contains("闭环继续"));
        assert!(!rendered.contains("[继续 ␣]"));
        assert!(!rendered.contains("[终止"));
        assert!(!rendered.contains("qq"));
        // 步骤行配色：✓ dim，● 当前进行中用主题色，○ mist，✗ err。
        let buf = terminal.backend().buffer().clone();
        let fg_of = |needle: &str| {
            for y in 0..buf.area.height {
                let row: String = (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect();
                if row.contains(needle) {
                    let x = (0..buf.area.width)
                        .find(|x| {
                            buf[(*x, y)].symbol() == needle.chars().next().unwrap().to_string()
                        })
                        .unwrap();
                    return buf[(x, y)].fg;
                }
            }
            panic!("找不到 {needle}");
        };
        assert_eq!(fg_of("✓  1."), ui.palette.dim);
        assert_eq!(fg_of("○  5."), ui.palette.mist);
        assert_eq!(fg_of("✗  4."), ui.palette.err);
        assert_eq!(fg_of("●  3."), ui.palette.accent);
    }

    #[test]
    fn running_progress_line_uses_accent_and_step_line_stays_default() {
        let mut ui = super::super::tests::sample();
        let mut record = five_step("inflight");
        if let Some(step) = record.steps.iter_mut().find(|step| step.n == 3) {
            step.status = StepStatus::Running;
            step.summary = "child-progress-line".into();
        }
        ui.tasks.sync(vec![record]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let buf = terminal.backend().buffer().clone();
        let fg_of = |needle: &str| {
            for y in 0..buf.area.height {
                let row: String = (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect();
                if row.contains(needle) {
                    let x = (0..buf.area.width)
                        .find(|x| {
                            buf[(*x, y)].symbol() == needle.chars().next().unwrap().to_string()
                        })
                        .unwrap();
                    return buf[(x, y)].fg;
                }
            }
            panic!("找不到 {needle}");
        };
        assert_eq!(fg_of("child-progress-line"), ui.palette.accent);
        assert_eq!(fg_of("●  3."), ratatui::style::Color::Reset);
    }

    #[test]
    fn simple_task_has_goal_and_acceptance_and_mandatory_plan_step() {
        let mut ui = super::super::tests::sample();
        let mut t = task("s1", "paused");
        t.from = ui.name.clone();
        t.goal = "简单目标".into();
        t.acceptance = vec!["页面能打开".into()];
        ui.tasks.sync(vec![t]);
        set_page(&mut ui, Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(
            rendered.contains("简单目标") && rendered.contains("[ ]: 页面能打开"),
            "{rendered}"
        );
        assert!(!rendered.contains("步骤 1/4"), "{rendered}");
        assert!(
            !rendered.contains("确认目标、范围、禁区与验收口径"),
            "{rendered}"
        );
        assert!(!rendered.contains("验收结论"), "{rendered}");
        assert!(!rendered.contains("验收标识"), "{rendered}");
        assert!(!rendered.contains("未设"), "{rendered}");
        assert!(!rendered.contains("范围与禁区"), "{rendered}");
        assert!(rendered.contains("␣ 继续"), "{rendered}");
        assert!(!rendered.contains("[终止"));
        assert!(rendered.contains("暂停"), "{rendered}");
    }

    #[test]
    fn waiting_task_stays_in_running_group_and_keeps_pause_control() {
        let mut ui = super::super::tests::sample();
        ui.tasks.sync(vec![
            task("done", "done"),
            task("failed", "failed"),
            task("waiting", "waiting"),
        ]);
        let order: Vec<_> = ui
            .tasks
            .records
            .iter()
            .map(|task| task.id.as_str())
            .collect();
        assert_eq!(order, ["waiting", "done", "failed"]);
        let records = ui.tasks.records.iter().collect::<Vec<_>>();
        assert_eq!(
            ui.tasks.list_rows(&records),
            [
                ListRow::Header("运行中"),
                ListRow::Task(0),
                ListRow::Blank,
                ListRow::Header("已结束"),
                ListRow::Task(1),
                ListRow::Task(2),
            ]
        );
        set_page(&mut ui, Page::Tasks);
        ui.tasks.selected = Some("waiting".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        assert!(rendered.contains("␣ 暂停"), "{rendered}");
        assert_eq!(ui.tasks.records[0].status, "waiting");
        for status in ["done", "accepted", "failed", "error"] {
            assert_eq!(super::super::task_view::group(status), 3);
            assert!(super::super::task_view::toggle_action(status).is_err());
        }
    }

    #[test]
    fn list_groups_in_order_with_dim_headers_and_ended_has_no_actions() {
        let mut ui = super::super::tests::sample();
        let mut done = task("d", "accepted");
        done.from = ui.name.clone();
        ui.tasks.sync(vec![
            done,
            task("q", "queued"),
            task("p", "paused"),
            task("r", "inflight"),
            task("b", "blocked"),
        ]);
        let order: Vec<_> = ui.tasks.records.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(order, ["b", "r", "q", "p", "d"]);
        set_page(&mut ui, Page::Tasks);
        ui.tasks.selected = Some("d".into());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let rendered = text(&terminal);
        let pos = |n: &str| {
            rendered
                .find(n)
                .unwrap_or_else(|| panic!("{n}\n{rendered}"))
        };
        assert!(
            pos("待决") < pos("运行中")
                && pos("运行中") < pos("待开始")
                && pos("待开始") < pos("已结束")
        );
        assert!(!rendered.contains("[重启"), "{rendered}");
        assert!(!rendered.contains("[终止"), "{rendered}");
        let (rows, at) = super::super::task_view::list_rows(&[
            "blocked", "inflight", "queued", "paused", "accepted",
        ]);
        assert_eq!(at, [1, 4, 7, 8, 11]);
        assert_eq!(rows[2], super::super::task_view::ListRow::Blank);
    }
}

#[cfg(test)]
mod boundary_tests {
    use crate::client::tui::tests::*;
    use crate::client::tui::*;
    use crate::protocol::{Scope, Task};
    use ratatui::backend::TestBackend;

    #[test]
    fn task_plan_stays_in_working_area_and_summaries_stay_separate() {
        let mut ui = sample();
        let asker = ui.name.clone();
        let runner = ui.bubbles[1].from.clone();
        ui.bubbles.clear();
        let update = |id: &str, phase, text: &str| ServerMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: asker.clone(),
            runner: runner.clone(),
            to: None,
            phase,
            text: text.into(),
            ts: 1_700_000_000_000,
        };
        apply_server(&mut ui, update("first", Phase::Thinking, "准备处理"));
        apply_server(
            &mut ui,
            update(
                "first",
                Phase::Note,
                "当前：监听请求\n接下来：核对 templates\n接下来：复验列表",
            ),
        );
        apply_server(
            &mut ui,
            update("first", Phase::Thinking, "检索 · templates"),
        );
        running_pool(&mut ui);
        let mut term = Terminal::new(TestBackend::new(72, 20)).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("检索 2 个关键词"), "{text}");
        assert!(!text.contains("当前："), "{text}");
        assert!(!text.contains("复验列表"), "{text}");
        let progress = text
            .lines()
            .find(|line| line.contains("检索 2 个关键词"))
            .unwrap();
        assert!(progress.contains(&runner), "{text}");
        assert!(progress.contains("●/○"), "{text}");
        assert_static_transcript(&ui);
        assert!(!text.contains("接下来："), "{text}");
        assert_eq!(ui.bubbles.len(), 1);
        assert!(ui.bubbles[0].text.is_empty());
        assert!(ui.reply_marks.is_empty(), "过程不能引用成会话");
        apply_server(&mut ui, update("first", Phase::Done, "第一份总结"));
        apply_server(&mut ui, update("first", Phase::Note, "过期进度"));
        assert_eq!(ui.bubbles[0].text, "第一份总结");
        assert!(ui.bubbles[0].status.is_empty());
        apply_server(&mut ui, update("second", Phase::Done, "第二份总结"));
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert_eq!(
            text.matches(&format!("{runner} · copilot")).count(),
            2,
            "{text}"
        );
        assert!(!text.contains("接下来："), "{text}");
        assert!(!text.contains("收到："), "{text}");
        assert_eq!(ui.reply_marks.len(), 2, "每个任务总结单独引用");
    }

    #[test]
    fn task_tabs_keyboard_preserves_draft_chat_scroll_and_running_work() {
        let mut ui = sample();
        let template = ui.bubbles[0].clone();
        for i in 0..50 {
            let mut bubble = template.clone();
            bubble.text = format!("history-{i}");
            ui.bubbles.push(bubble);
        }
        ui.input = "draft".into();
        ui.cursor = 5;
        ui.follow = false;
        ui.scroll = 12;
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let scroll = ui.scroll;
        let bubbles = ui.bubbles.len();
        let (cancel, cancelled) = watch::channel(false);
        let mut active = Some(Inflight {
            cancel,
            job: job("running"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let (tx, mut rx) = mpsc::channel(2);
        room_key(
            &mut ui,
            tab(),
            &mut Vec::new(),
            &mut None,
            Some(&tx),
            &mut active,
        );
        assert!(ui.tasks.page == tasks::Page::Tasks);
        assert_eq!(ui.input, "draft");
        assert_eq!(ui.cursor, 5);
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("history-"));
        assert_eq!(ui.scroll, scroll);
        assert!(ui.ask_marks.is_empty() && ui.reply_marks.is_empty() && ui.name_marks.is_empty());
        press(
            &mut ui,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        assert_eq!(ui.scroll, scroll);
        press(&mut ui, complete());
        assert_eq!(ui.input, "draft");
        assert!(ui.tasks.page == tasks::Page::Tasks);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.tasks.page == tasks::Page::Current);
        assert!(frame_text(&terminal).contains("history-"));
        assert_eq!(ui.scroll, scroll);
        assert_eq!(ui.input, "draft");
        assert!(!ui.follow);
        assert_eq!(ui.bubbles.len(), bubbles);
        assert!(active.is_some() && !*cancelled.borrow());
        assert!(rx.try_recv().is_err());
        ui.input = "/up".into();
        ui.cursor = 3;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/update");
        ui.input = "@b".into();
        ui.cursor = 2;
        press(&mut ui, KeyEvent::new(KeyCode::Null, KeyModifiers::CONTROL));
        assert_eq!(ui.input, "@bob ");
    }

    #[test]
    fn tasks_page_does_not_edit_paste_or_submit_hidden_draft() {
        let mut ui = sample();
        ui.input = "/clear".into();
        ui.cursor = 3;
        tasks::set_page(&mut ui, tasks::Page::Tasks);
        let (tx, mut rx) = mpsc::channel(2);
        let mut history = InputHist {
            items: vec!["old draft".into()],
            pos: Some(0),
            ..Default::default()
        };
        for event in [
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            Event::Key(enter()),
            Event::Key(complete()),
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Event::Paste("hidden paste".into()),
        ] {
            assert!(!handle_key(
                &mut ui,
                event,
                &mut history,
                Some(&tx),
                &mut None
            ));
        }
        apply_paste(&mut ui, Ok(clipboard::Content::Text("clipboard".into())));
        apply_paste(&mut ui, Ok(clipboard::Content::Image(image())));
        assert_eq!(ui.input, "/clear");
        assert_eq!(ui.cursor, 3);
        assert!(ui.images.is_empty());
        assert_eq!(history.items, ["old draft"]);
        assert_eq!(history.pos, Some(0));
        assert!(rx.try_recv().is_err());
        ui.input = "/cl".into();
        press(&mut ui, tab());
        assert!(ui.tasks.page == tasks::Page::Cron);
        press(&mut ui, tab());
        assert!(ui.tasks.page == tasks::Page::Current);
        assert_eq!(ui.input, "/cl");
        press(&mut ui, tab());
        assert_eq!(ui.input, "/clear");
    }

    #[test]
    fn tasks_detail_exposes_selectable_lines_for_current_style_copy() {
        let mut ui = sample();
        let mut record = Task {
            id: "copy-target".into(),
            job_id: "copy-target".into(),
            jobs: Vec::new(),
            scope: Scope::Room,
            peer: None,
            from: "alice".into(),
            runner: "worker".into(),
            execution_device: String::new(),
            context_bytes: None,
            title: "goal-copy-target".into(),
            status: "inflight".into(),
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
            iteration: None,
        };
        record.goal = "goal-copy-target\n任务详情可复制".into();
        record.acceptance = vec!["能复制详情文本".into()];
        ui.tasks.sync(vec![record]);
        tasks::set_page(&mut ui, tasks::Page::Tasks);
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        assert!(ui.transcript_size.0 > 0);
        assert!(ui.transcript_size.1 > 0);
        assert!(!ui.selectable_lines.is_empty());
        let joined = ui.selectable_lines.join("\n");
        assert_eq!(ui.selectable_lines[0], "goal-copy-target · inflight");
        assert!(joined.contains("goal-copy-target"), "{joined}");
        assert!(joined.contains("Todos 0/1"), "{joined}");
    }
}
#[test]
fn manual_continue_tui_command_preserves_input_and_task_id() {
    let message = task_command("continue fictional-card --text fictional multi word input")
        .unwrap()
        .unwrap();
    assert!(
        matches!(message, ClientMsg::TaskEvent { job_id, action, result, .. }
            if job_id == "fictional-card" && action == crate::task_cli::CONTINUE_ACTION
            && result == "fictional multi word input")
    );
}
