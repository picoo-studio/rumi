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
    external_links: Vec<(Rect, String)>,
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

fn external_link_style(palette: &crate::client::theme::Palette, base: Style) -> Style {
    base.fg(palette.mention).add_modifier(Modifier::UNDERLINED)
}

pub(super) fn screen_links(ui: &UiState, area: Rect) -> Vec<(Rect, String)> {
    if ui.tasks.page != Page::Tasks || ui.tasks.merge.is_some() {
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
    ExternalLink(String),
    ExternalLinkCopy(String),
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
                suffix.push(super::task_view::external_link_label(link));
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
            let style = row_style(&ui.palette, selected || marked, &task.status);
            if let Some(link) = task.external_links.first() {
                let label = super::task_view::external_link_label(link);
                let marker = format!(" · {label}");
                if let Some(prefix) = text.strip_suffix(marker.as_str()) {
                    let line = Line::from(vec![
                        Span::styled(prefix.to_string(), style),
                        Span::styled(" · ", style),
                        Span::styled(label, external_link_style(&ui.palette, style)),
                    ]);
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
            lines.push(Line::from(Span::styled(text, style)));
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
            if let Detail::ExternalLink { label, open } = line {
                let start = all_lines.len();
                let indent = 2.min(width.saturating_sub(1));
                for (row, spans) in paint::wrap_spans(
                    vec![Span::styled(
                        label.clone(),
                        external_link_style(&ui.palette, Style::default()),
                    )],
                    width.saturating_sub(indent).max(1),
                )
                .into_iter()
                .enumerate()
                {
                    let mut line = vec![Span::raw(paint::fit(
                        if row == 0 { "- " } else { "  " },
                        indent,
                    ))];
                    line.extend(spans);
                    all_lines.push(Line::from(line));
                }
                all_answer_hits.push((start, all_lines.len(), Action::ExternalLink(open.clone())));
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
                Detail::Addition { .. } | Detail::Evidence(_) | Detail::ExternalLink { .. } => {
                    unreachable!()
                }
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
    let command_link = task
        .external_links
        .iter()
        .find(|link| !super::term_links::is_external_url(&link.open))
        .map(|link| link.open.clone());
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
    if let Some(open) = command_link {
        controls.push((Action::ExternalLinkCopy(open), "复制命令"));
    }
    let mut spans = Vec::new();
    let mut x = 0u16;
    for (action, name) in controls {
        let label = format!("  [{name}]");
        let w = Line::raw(label.as_str()).width() as u16;
        spans.push(if matches!(action, Action::ExternalLinkCopy(_)) {
            Span::styled(label, Style::default().fg(ui.palette.dim))
        } else {
            Span::raw(label)
        });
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
            if let Action::ExternalLink(open) = &action {
                for row in start..end {
                    mark_external_spans(
                        &mut ui.tasks.external_links,
                        &mut ui.tasks.hits,
                        &lines[row],
                        Rect::new(
                            body_area.x,
                            body_area.y + (row - ui.tasks.detail_scroll) as u16,
                            body_area.width,
                            1,
                        ),
                        open,
                    );
                }
                continue;
            }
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
        Some(Action::ExternalLink(open)) => {
            if let Err(error) = super::term_links::open_task_external(ui, &open) {
                ui.toast = error;
            }
        }
        Some(Action::ExternalLinkCopy(open)) => {
            if let Err(error) = super::term_links::copy_task_external(ui, &open) {
                ui.toast = error;
            }
        }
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
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn external_command_label_click_opens_and_secondary_control_copies() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let command = "rumi jobs show fictional-job";
        for mode in [PaneMode::ListOnly, PaneMode::DetailOnly, PaneMode::Split] {
            let mut ui = super::super::tests::sample();
            let mut card = task("fictional-command", "done");
            card.external_links.push(crate::protocol::TaskExternalLink {
                kind: "copilot".into(),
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
            assert_eq!(labels.len(), if mode == PaneMode::Split { 2 } else { 1 });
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
            if mode != PaneMode::ListOnly {
                let rect = ui
                    .tasks
                    .hits
                    .iter()
                    .find_map(|(rect, action)| {
                        matches!(action, Action::ExternalLinkCopy(_)).then_some(*rect)
                    })
                    .unwrap();
                let events = super::super::term_links::tests::with_mock_external_ops(|| {
                    click_modified(&mut ui, None, rect.x, rect.y, KeyModifiers::NONE);
                });
                assert_eq!(events, vec![format!("copy:{command}")]);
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
        card.external_links.push(crate::protocol::TaskExternalLink {
            kind: "copilot".into(),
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
            let mut card = task("fictional-link", "done");
            card.title = "fictional".into();
            card.external_links.push(crate::protocol::TaskExternalLink {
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
            assert_eq!(links.len(), if mode == PaneMode::Split { 2 } else { 1 });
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
                if mode == PaneMode::DetailOnly {
                    assert_eq!(buffer[(rect.x - 2, rect.y)].symbol(), "-");
                    assert_eq!(buffer[(rect.x - 1, rect.y)].symbol(), " ");
                }
            }
            let output = super::super::terminal::test_link_output(buffer, &links);
            let osc8 = format!("\x1b]8;;{url}\x1b\\");
            assert!(output.contains(&osc8));
            assert!(output.contains("PR #12"));
            assert!(!output.replace(&osc8, "").contains(url));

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
    fn wrapped_external_links_keep_indentation_unstyled_and_commands_out_of_osc8() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut ui = super::super::tests::sample();
        let mut card = task("fictional-wrap", "done");
        let label = "虚构链接abcdefghijklmnopqrstuvwx";
        card.external_links = vec![
            crate::protocol::TaskExternalLink {
                kind: "pr".into(),
                label: label.into(),
                r#ref: "12".into(),
                open: "https://fictional.example/12".into(),
            },
            crate::protocol::TaskExternalLink {
                kind: "copilot".into(),
                label: "fictional command".into(),
                r#ref: "fictional-session".into(),
                open: "copilot --resume fictional-session".into(),
            },
        ];
        ui.tasks.records = vec![card];
        ui.tasks.page = Page::Tasks;
        ui.tasks.pane_mode = PaneMode::DetailOnly;
        let mut terminal = Terminal::new(TestBackend::new(24, 80)).unwrap();
        terminal
            .draw(|frame| {
                layout(frame, &mut ui, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let links = screen_links(&ui, buffer.area);
        assert!(links.len() > 1);
        let mut visible_label = String::new();
        for (index, (rect, uri)) in links.iter().enumerate() {
            assert_eq!(uri, "https://fictional.example/12");
            assert_eq!(
                buffer[(rect.x - 2, rect.y)].symbol(),
                if index == 0 { "-" } else { " " }
            );
            assert!(!buffer[(rect.x - 2, rect.y)]
                .modifier
                .contains(Modifier::UNDERLINED));
            assert!(!buffer[(rect.x - 1, rect.y)]
                .modifier
                .contains(Modifier::UNDERLINED));
            let mut x = rect.x;
            while x < rect.right() {
                let symbol = buffer[(x, rect.y)].symbol();
                visible_label.push_str(symbol);
                x += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
            }
        }
        assert_eq!(visible_label, label);
    }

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

    fn merge_press(ui: &mut UiState, key: KeyEvent, tx: Option<&mpsc::Sender<ClientMsg>>) {
        super::super::input::handle_key(
            ui,
            Event::Key(key),
            &mut super::super::input::InputHist::default(),
            tx,
            &mut None,
        );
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
