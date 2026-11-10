//! 终端词条第一阶段：聊天正文里的选项/说明/异常链接、回复绑定、说明抽屉。

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::client::term_uri::{LinkKind, TermUri};
use crate::protocol::{
    ClientMsg, TaskExplanation, TaskExplanationKind, TaskQuestion, TaskReferenceTarget,
};
#[cfg(test)]
use crate::protocol::{Task, TaskAnswer, TaskOption};

use super::paint::fit;
use super::UiState;

const FULLWIDTH_OPEN: char = '（';
const FULLWIDTH_CLOSE: char = '）';
const OPTION_SEP: &str = "　";
const DRAWER_DEPTH: usize = 2;
const ACTIVE_QUESTIONS: usize = 2;
const CONFIRM_WAIT: Duration = Duration::from_secs(5);

struct Confirmation {
    target: TermTarget,
    label: String,
    cost: String,
    deadline: Instant,
    detail_text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TermKind {
    Option,
    Explain,
    Exception,
    Queued,
    Stale,
    Locate,
    Defer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TermTarget {
    pub task_id: String,
    pub question_id: String,
    pub version: String,
    pub kind: TermKind,
    pub option_id: Option<String>,
    pub explanation_id: Option<String>,
    pub task_title: String,
    pub question_title: String,
}

#[derive(Debug, Clone)]
pub(super) struct TermMark {
    pub line: usize,
    pub col: u16,
    pub w: u16,
    pub target: TermTarget,
    pub osc8: String,
}

#[derive(Debug, Clone)]
pub(super) struct TermHit {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub target: TermTarget,
    pub osc8: String,
}

#[derive(Debug, Clone)]
struct TermCard {
    task_id: String,
    question_id: String,
    version: String,
    task_title: String,
    question: TaskQuestion,
    stale: bool,
    visible: bool,
    waiting_since_ms: u64,
}

#[derive(Debug, Clone)]
struct DrawerPage {
    task_id: String,
    question_id: String,
    version: String,
    explanation: TaskExplanation,
    focus: Option<usize>,
    scroll: usize,
    reveal_focus: bool,
}

#[derive(Default)]
struct PendingList {
    focus: Option<TermTarget>,
    scroll: usize,
    horizontal: usize,
    reveal_focus: bool,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) source: Option<String>,
    cards: Vec<TermCard>,
    queue: Vec<usize>,
    /// 本帧可点词条（transcript 坐标，draw 时换成屏幕坐标）。
    marks: Vec<TermMark>,
    pub(super) hits: Vec<TermHit>,
    /// 当前待决可点词条的焦点下标（相对 focusable()）。
    focus: Option<usize>,
    reveal_focus: bool,
    drawer: Vec<DrawerPage>,
    drawer_hits: Vec<(Rect, usize)>,
    drawer_max: usize,
    list: Option<PendingList>,
    list_hits: Vec<TermHit>,
    locate: Option<TermTarget>,
    card_scroll: usize,
    card_max: usize,
    confirmation: Option<Confirmation>,
}

impl State {
    pub(super) fn pending_count(&self) -> usize {
        self.pending_cards().count()
    }

    pub(super) fn focus_label(&self) -> Option<String> {
        let target = self
            .list
            .as_ref()
            .and_then(|list| list.focus.clone())
            .or_else(|| {
                self.focus
                    .and_then(|idx| self.focusable().get(idx).cloned())
            })?;
        Some(format!(
            "回复对象：{}·{}",
            target.task_title, target.question_title
        ))
    }

    fn focusable(&self) -> Vec<TermTarget> {
        let mut targets = Vec::new();
        for mark in &self.marks {
            if !matches!(mark.target.kind, TermKind::Stale | TermKind::Queued)
                && self
                    .pending_position(
                        &mark.target.task_id,
                        &mark.target.question_id,
                        &mark.target.version,
                    )
                    .is_some_and(|position| position < ACTIVE_QUESTIONS)
                && !targets.contains(&mark.target)
            {
                targets.push(mark.target.clone());
            }
        }
        targets
    }

    fn pending_position(&self, task_id: &str, question_id: &str, version: &str) -> Option<usize> {
        self.pending_cards().position(|card| {
            card.task_id == task_id && card.question_id == question_id && card.version == version
        })
    }

    fn pending_cards(&self) -> impl Iterator<Item = &TermCard> {
        self.queue
            .iter()
            .map(|&index| &self.cards[index])
            .filter(|card| !card.stale && card.visible)
    }

    pub(super) fn clear_frame_marks(&mut self) {
        self.marks.clear();
        self.hits.clear();
    }
}

pub(super) fn is_term_question(question: &TaskQuestion) -> bool {
    !question.title.is_empty()
        || question.default_option.is_some()
        || !question.explanations.is_empty()
        || question
            .options
            .iter()
            .any(|o| !o.cost.is_empty() || o.explanation.is_some())
}

pub(super) fn osc8_uri(target: &TermTarget) -> String {
    let kind = match target.kind {
        TermKind::Option => "option",
        TermKind::Explain => "explain",
        TermKind::Exception => "exception",
        TermKind::Stale | TermKind::Queued => "stale",
        TermKind::Locate => "locate",
        TermKind::Defer => "defer",
    };
    let mut uri = format!(
        "rumi://term/v1/{kind}?task={}&question={}&version={}",
        enc(&target.task_id),
        enc(&target.question_id),
        enc(&target.version)
    );
    if let Some(id) = &target.option_id {
        uri.push_str(&format!("&option={}", enc(id)));
    }
    if let Some(id) = &target.explanation_id {
        uri.push_str(&format!("&explanation={}", enc(id)));
    }
    uri
}

fn enc(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
pub(super) fn osc8_wrap(uri: &str, text: &str) -> String {
    format!("\u{1b}]8;;{uri}\u{1b}\\{text}\u{1b}]8;;\u{1b}\\")
}

/// 从任务快照同步词条卡片：新问题入列，已答/换版旧卡置灰。
pub(super) fn sync(ui: &mut UiState) {
    let live: Vec<_> = ui
        .tasks
        .records()
        .iter()
        .filter(|task| task.from == ui.name)
        .filter_map(|task| {
            let confirmation = task.confirmation.as_ref()?;
            if !is_term_question(&confirmation.question) {
                return None;
            }
            Some((
                task.id.clone(),
                confirmation.question.id.clone(),
                confirmation.question.version.clone(),
                task.title.clone(),
                confirmation.question.clone(),
                confirmation.answer.is_some() || task.status != "blocked",
                task.updated_ms,
                super::status::visible_in_view(ui, task.scope, task.peer.as_deref()),
            ))
        })
        .collect();

    for card in &mut ui.term_links.cards {
        let still = live.iter().find(|(task_id, question_id, version, ..)| {
            task_id == &card.task_id && question_id == &card.question_id && version == &card.version
        });
        match still {
            Some((_, _, _, _, question, answered, _, visible)) => {
                card.question = question.clone();
                card.visible = *visible;
                if *answered {
                    card.stale = true;
                }
            }
            None => card.stale = true,
        }
    }

    for (
        task_id,
        question_id,
        version,
        task_title,
        question,
        answered,
        waiting_since_ms,
        visible,
    ) in live
    {
        let exists = ui.term_links.cards.iter().any(|card| {
            card.task_id == task_id && card.question_id == question_id && card.version == version
        });
        if !exists {
            ui.term_links.queue.push(ui.term_links.cards.len());
            ui.term_links.cards.push(TermCard {
                task_id,
                question_id,
                version,
                task_title,
                question,
                stale: answered,
                visible,
                waiting_since_ms,
            });
        }
    }

    if ui.term_links.pending_count() == 0 {
        ui.term_links.focus = None;
    }
}

pub(super) fn banner_line(ui: &UiState, cols: usize) -> Option<Line<'static>> {
    if let Some(confirmation) = &ui.term_links.confirmation {
        return Some(Line::from(Span::styled(
            fit(&confirmation_label(confirmation), cols),
            Style::default().fg(ui.palette.err),
        )));
    }
    None
}

fn confirmation_label(confirmation: &Confirmation) -> String {
    format!(
        "将执行：{}（{}） · 回复对象：{}·{} · Enter 确认 / Esc 取消",
        confirmation.label,
        confirmation.cost,
        confirmation.target.task_title,
        confirmation.target.question_title
    )
}

pub(super) fn confirmation_wait(ui: &UiState) -> Option<Duration> {
    ui.term_links.confirmation.as_ref().map(|confirmation| {
        confirmation
            .deadline
            .saturating_duration_since(Instant::now())
    })
}

pub(super) fn confirmation_pending(ui: &UiState) -> bool {
    ui.term_links.confirmation.is_some()
}

pub(super) fn expire_confirmation(ui: &mut UiState) -> bool {
    let Some(confirmation) = &ui.term_links.confirmation else {
        return false;
    };
    let error = if Instant::now() >= confirmation.deadline {
        Some("确认已超时，未执行".to_string())
    } else {
        validate_target(ui, &confirmation.target).err()
    };
    if let Some(error) = error {
        ui.term_links.confirmation = None;
        ui.toast = error;
        return true;
    }
    false
}

pub(super) fn confirm_option(
    ui: &mut UiState,
    task_id: &str,
    option_id: &str,
    detail_text: Option<String>,
) -> bool {
    if confirmation_pending(ui) {
        return true;
    }
    let Some(task) = ui.tasks.records().iter().find(|task| task.id == task_id) else {
        return false;
    };
    let Some(confirmation) = &task.confirmation else {
        return false;
    };
    let Some(option) = confirmation
        .question
        .options
        .iter()
        .find(|option| option.id == option_id)
    else {
        return false;
    };
    let cost = option.cost.to_ascii_lowercase();
    if !["不可恢复", "会覆盖", "会 push", "会删除"]
        .iter()
        .any(|keyword| cost.contains(keyword))
    {
        return false;
    }
    let pending = Confirmation {
        target: TermTarget {
            task_id: task.id.clone(),
            question_id: confirmation.question.id.clone(),
            version: confirmation.question.version.clone(),
            kind: TermKind::Option,
            option_id: Some(option.id.clone()),
            explanation_id: None,
            task_title: task.title.clone(),
            question_title: confirmation.question.title.clone(),
        },
        label: option.label.clone(),
        cost: option.cost.clone(),
        deadline: Instant::now() + CONFIRM_WAIT,
        detail_text,
    };
    ui.toast = confirmation_label(&pending);
    ui.term_links.confirmation = Some(pending);
    true
}

pub(super) fn confirmation_key(
    ui: &mut UiState,
    key: crossterm::event::KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind};
    if !confirmation_pending(ui) {
        return false;
    }
    if expire_confirmation(ui) {
        return true;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    if key.code == KeyCode::Esc {
        ui.term_links.confirmation = None;
        ui.toast = "已取消，未执行".into();
    } else if key.code == KeyCode::Enter && key.modifiers.is_empty() {
        let confirmation = ui.term_links.confirmation.take().unwrap();
        let target = &confirmation.target;
        let result = validate_target(ui, target).and_then(|()| {
            if let Some(text) = confirmation.detail_text {
                super::tasks::submit_confirmed_answer(ui, net, target, &text)
            } else {
                submit_option(ui, net, target, target.option_id.as_deref().unwrap())
            }
        });
        match result {
            Ok(()) => {
                ui.toast = format!(
                    "回复对象：{}·{} · 选项 {}",
                    target.task_title,
                    target.question_title,
                    target.option_id.as_deref().unwrap()
                );
                ui.term_links.list = None;
                ui.term_links.list_hits.clear();
            }
            Err(error) => ui.toast = error,
        }
    }
    true
}

pub(super) fn append_cards(ui: &mut UiState, lines: &mut Vec<Line<'static>>, width: usize) {
    ui.term_links.clear_frame_marks();
    let cards = ui.term_links.cards.clone();
    for card in cards.iter().filter(|card| card.visible) {
        if ui.term_links.locate.as_ref().is_some_and(|target| {
            target.task_id != card.task_id
                || target.question_id != card.question_id
                || target.version != card.version
        }) {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        paint_card(ui, lines, width, card);
    }
    // 焦点越界时收回。
    let n = ui.term_links.focusable().len();
    if ui.term_links.focus.is_some_and(|i| i >= n) {
        ui.term_links.focus = n.checked_sub(1);
    }
    if let Some(target) = ui
        .term_links
        .focus
        .and_then(|i| ui.term_links.focusable().get(i).cloned())
    {
        for mark in &ui.term_links.marks {
            if mark.target != target {
                continue;
            }
            let mut col = 0;
            for span in &mut lines[mark.line].spans {
                if col == mark.col as usize {
                    span.style = span
                        .style
                        .fg(ui.palette.ink)
                        .bg(ui.palette.gold)
                        .add_modifier(Modifier::BOLD);
                    break;
                }
                col += UnicodeWidthStr::width(span.content.as_ref());
            }
        }
    }
}

fn paint_card(ui: &mut UiState, lines: &mut Vec<Line<'static>>, width: usize, card: &TermCard) {
    let queued = ui
        .term_links
        .pending_position(&card.task_id, &card.question_id, &card.version)
        .filter(|position| *position >= ACTIVE_QUESTIONS);
    let disabled = card.stale || queued.is_some();
    let action = queued.map_or_else(
        || "要你选：".to_string(),
        |position| format!("排队中，前面还有 {position} 个"),
    );
    let head = format!("【{}·{}】{action}", card.task_title, card.question.title);
    lines.push(Line::from(Span::styled(
        fit(&head, width),
        if disabled {
            Style::default().fg(ui.palette.dim)
        } else {
            Style::default().fg(ui.palette.mist)
        },
    )));

    let mut option_spans = Vec::new();
    for (i, option) in card.question.options.iter().enumerate() {
        if i > 0 {
            option_spans.push((Span::raw(OPTION_SEP.to_string()), None));
        }
        let is_default = card
            .question
            .default_option
            .as_ref()
            .is_some_and(|id| id == &option.id);
        let label = if is_default {
            format!("▸{}", option.label)
        } else {
            option.label.clone()
        };
        let target = TermTarget {
            task_id: card.task_id.clone(),
            question_id: card.question_id.clone(),
            version: card.version.clone(),
            kind: if card.stale {
                TermKind::Stale
            } else if queued.is_some() {
                TermKind::Queued
            } else {
                TermKind::Option
            },
            option_id: Some(option.id.clone()),
            explanation_id: None,
            task_title: card.task_title.clone(),
            question_title: card.question.title.clone(),
        };
        let style = option_style(ui, disabled, is_default);
        option_spans.push((Span::styled(label, style), Some(target)));

        let cost = format!("{FULLWIDTH_OPEN}{}{FULLWIDTH_CLOSE}", option.cost);
        option_spans.push((
            Span::styled(cost, Style::default().fg(ui.palette.dim)),
            None,
        ));
    }
    wrap_terms(ui, lines, option_spans, width);

    let mut meta_spans = Vec::new();
    let mut first = true;
    for explanation in &card.question.explanations {
        if !first {
            meta_spans.push((Span::raw(OPTION_SEP.to_string()), None));
        }
        first = false;
        let prefix = match explanation.kind {
            TaskExplanationKind::Explanation => "依据：",
            TaskExplanationKind::Exception => "风险：",
        };
        meta_spans.push((
            Span::styled(prefix.to_string(), Style::default().fg(ui.palette.dim)),
            None,
        ));
        let kind = if card.stale {
            TermKind::Stale
        } else if queued.is_some() {
            TermKind::Queued
        } else {
            match explanation.kind {
                TaskExplanationKind::Explanation => TermKind::Explain,
                TaskExplanationKind::Exception => TermKind::Exception,
            }
        };
        let target = TermTarget {
            task_id: card.task_id.clone(),
            question_id: card.question_id.clone(),
            version: card.version.clone(),
            kind,
            option_id: None,
            explanation_id: Some(explanation.id.clone()),
            task_title: card.task_title.clone(),
            question_title: card.question.title.clone(),
        };
        meta_spans.push((
            Span::styled(explanation.label.clone(), explain_style(ui, kind)),
            Some(target),
        ));
    }
    if !meta_spans.is_empty() {
        wrap_terms(ui, lines, meta_spans, width);
    }
}

fn option_style(ui: &UiState, stale: bool, is_default: bool) -> Style {
    if stale {
        return Style::default().fg(ui.palette.dim);
    }
    let mut style = Style::default()
        .fg(ui.palette.ink)
        .bg(ui.palette.accent)
        .add_modifier(Modifier::UNDERLINED | Modifier::REVERSED);
    if is_default {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

fn explain_style(ui: &UiState, kind: TermKind) -> Style {
    match kind {
        TermKind::Explain => Style::default()
            .fg(ui.palette.mist)
            .add_modifier(Modifier::UNDERLINED),
        TermKind::Exception => Style::default()
            .fg(ui.palette.err)
            .add_modifier(Modifier::UNDERLINED),
        TermKind::Stale | TermKind::Queued => Style::default().fg(ui.palette.dim),
        TermKind::Option | TermKind::Locate | TermKind::Defer => Style::default(),
    }
}

fn remember(ui: &mut UiState, line: usize, col: u16, w: u16, target: TermTarget, osc8: String) {
    if w == 0 {
        return;
    }
    ui.term_links.marks.push(TermMark {
        line,
        col,
        w,
        target,
        osc8,
    });
}

fn wrap_terms(
    ui: &mut UiState,
    lines: &mut Vec<Line<'static>>,
    spans: Vec<(Span<'static>, Option<TermTarget>)>,
    width: usize,
) {
    if width == 0 {
        return;
    }
    let mut used = 0usize;
    let mut row = Line::default();
    for (span, target) in spans {
        let mut part = String::new();
        let mut start = used;
        for ch in span.content.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + w > width {
                push_part(
                    ui,
                    &mut row,
                    lines.len(),
                    start,
                    &mut part,
                    span.style,
                    target.as_ref(),
                );
                lines.push(row);
                row = Line::default();
                used = 0;
                start = 0;
            }
            // A two-cell glyph cannot be represented in a one-cell viewport.
            if w > width {
                continue;
            }
            part.push(ch);
            used += w;
        }
        push_part(
            ui,
            &mut row,
            lines.len(),
            start,
            &mut part,
            span.style,
            target.as_ref(),
        );
    }
    if !row.spans.is_empty() {
        lines.push(row);
    }
}

fn push_part(
    ui: &mut UiState,
    row: &mut Line<'static>,
    line: usize,
    col: usize,
    text: &mut String,
    style: Style,
    target: Option<&TermTarget>,
) {
    if text.is_empty() {
        return;
    }
    if let Some(target) = target {
        remember(
            ui,
            line,
            col as u16,
            UnicodeWidthStr::width(text.as_str()) as u16,
            target.clone(),
            osc8_uri(target),
        );
    }
    row.spans.push(Span::styled(std::mem::take(text), style));
}

pub(super) fn reveal_focus(ui: &mut UiState, content_len: usize, height: usize) {
    ui.term_links.card_max = content_len.saturating_sub(height);
    ui.term_links.card_scroll = ui.term_links.card_scroll.min(ui.term_links.card_max);
    if !std::mem::take(&mut ui.term_links.reveal_focus) || height == 0 {
        return;
    }
    let Some(target) = ui
        .term_links
        .focus
        .and_then(|i| ui.term_links.focusable().get(i).cloned())
    else {
        return;
    };
    let Some(mark) = ui
        .term_links
        .marks
        .iter()
        .find(|mark| mark.target == target)
    else {
        return;
    };
    let start = ui.term_links.card_scroll;
    if mark.line < start || mark.line >= start + height {
        ui.term_links.card_scroll = mark
            .line
            .saturating_sub(height / 2)
            .min(ui.term_links.card_max);
    }
}

pub(super) fn publish_hits(ui: &mut UiState, start: usize, height: usize, origin: (u16, u16)) {
    ui.term_links.hits = ui
        .term_links
        .marks
        .iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(TermHit {
                x: origin.0.saturating_add(m.col),
                y: origin.1.saturating_add((m.line - start) as u16),
                w: m.w,
                target: m.target.clone(),
                osc8: m.osc8.clone(),
            })
        })
        .collect();
}

pub(super) fn hit_at(ui: &UiState, x: u16, y: u16) -> Option<usize> {
    ui.term_links
        .hits
        .iter()
        .position(|hit| y == hit.y && x >= hit.x && x < hit.x.saturating_add(hit.w))
}

pub(super) fn screen_links(ui: &UiState, area: Rect) -> Vec<(Rect, String)> {
    let Some(source) = &ui.term_links.source else {
        return Vec::new();
    };
    let drawer_y = drawer_open(ui).then(|| {
        area.bottom()
            .saturating_sub((area.height / 3).max(6).min(area.height))
    });
    let mut links: Vec<_> = ui
        .term_links
        .hits
        .iter()
        .map(|hit| (hit, false))
        .chain(ui.term_links.list_hits.iter().map(|hit| (hit, true)))
        .filter(|(hit, in_list)| {
            !matches!(hit.target.kind, TermKind::Stale | TermKind::Queued)
                && ui
                    .term_links
                    .pending_position(
                        &hit.target.task_id,
                        &hit.target.question_id,
                        &hit.target.version,
                    )
                    .is_some_and(|position| position < ACTIVE_QUESTIONS)
                && (*in_list || drawer_y.is_none_or(|y| hit.y < y))
        })
        .map(|(hit, _)| (Rect::new(hit.x, hit.y, hit.w, 1), hit.osc8.clone()))
        .collect();
    if let Some(page) = ui.term_links.drawer.last() {
        for (rect, index) in &ui.term_links.drawer_hits {
            links.push((
                *rect,
                format!(
                    "rumi://term/v1/reference?task={}&question={}&version={}&explanation={}&reference={}",
                    enc(&page.task_id),
                    enc(&page.question_id),
                    enc(&page.version),
                    enc(&page.explanation.id),
                    index,
                ),
            ));
        }
    }
    for (_, uri) in &mut links {
        uri.push_str("&source=");
        uri.push_str(source);
    }
    links
}

pub(super) fn open_uri(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &TermUri,
) -> Result<(), String> {
    let result = open_uri_checked(ui, net, link);
    if let Err(message) = &result {
        ui.toast = message.clone();
    }
    result
}

pub(super) fn handle_external_request(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    request: crate::client::term_uri::Request,
) {
    if !request.reply.is_closed() {
        let result = open_uri(ui, net, &request.link);
        let _ = request.reply.send(result);
    }
}

fn open_uri_checked(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    link: &TermUri,
) -> Result<(), String> {
    if ui.term_links.source.as_deref() != Some(&link.source) {
        return Err("链接不属于此终端".into());
    }
    sync(ui);
    let task = ui
        .tasks
        .records()
        .iter()
        .find(|task| task.id == link.task)
        .ok_or_else(|| "该问题已处理".to_string())?;
    let confirmation = task
        .confirmation
        .as_ref()
        .ok_or_else(|| "该问题已处理".to_string())?;
    let target = TermTarget {
        task_id: link.task.clone(),
        question_id: link.question.clone(),
        version: link.version.clone(),
        kind: match link.kind {
            LinkKind::Option => TermKind::Option,
            LinkKind::Explain | LinkKind::Reference => TermKind::Explain,
            LinkKind::Exception => TermKind::Exception,
            LinkKind::Locate => TermKind::Locate,
            LinkKind::Defer => TermKind::Defer,
        },
        option_id: link.option.clone(),
        explanation_id: link.explanation.clone(),
        task_title: task.title.clone(),
        question_title: confirmation.question.title.clone(),
    };
    validate_target(ui, &target)?;
    if link.kind == LinkKind::Reference {
        let index = link.reference.ok_or_else(|| "说明引用不存在".to_string())?;
        let page = ui
            .term_links
            .drawer
            .last()
            .filter(|page| {
                page.task_id == link.task
                    && page.question_id == link.question
                    && page.version == link.version
                    && Some(&page.explanation.id) == link.explanation.as_ref()
            })
            .ok_or_else(|| "说明已关闭或已切换，请重新打开".to_string())?;
        if page.explanation.related.get(index).is_none() {
            return Err("说明引用不存在".into());
        }
        activate_reference(ui, index);
        ui.toast = format!(
            "回复对象：{}·{} · 查看相关位置，不发送回复",
            target.task_title, target.question_title
        );
        return Ok(());
    }
    activate_checked(ui, net, target)
}

pub(super) fn click(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
) -> bool {
    if ui.term_links.list.is_some() {
        if let Some(hit) = ui
            .term_links
            .list_hits
            .iter()
            .find(|hit| hit.y == y && x >= hit.x && x < hit.x.saturating_add(hit.w))
            .cloned()
        {
            activate(ui, net, hit.target);
        }
        return true;
    }
    if !ui.term_links.drawer.is_empty() {
        if let Some((_, index)) = ui
            .term_links
            .drawer_hits
            .iter()
            .find(|(rect, _)| rect.contains(ratatui::layout::Position::new(x, y)))
            .cloned()
        {
            activate_reference(ui, index);
        }
        return true;
    }
    let Some(index) = hit_at(ui, x, y) else {
        return false;
    };
    activate(ui, net, ui.term_links.hits[index].target.clone())
}

pub(super) fn activate(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    target: TermTarget,
) -> bool {
    if let Err(message) = activate_checked(ui, net, target) {
        ui.toast = message;
    }
    true
}

fn validate_target(ui: &UiState, target: &TermTarget) -> Result<(), String> {
    if target.kind == TermKind::Stale {
        return Err("该问题已处理".into());
    }
    let task = ui
        .tasks
        .records()
        .iter()
        .find(|task| task.id == target.task_id)
        .ok_or_else(|| "该问题已处理".to_string())?;
    if task.from != ui.name {
        return Err("只能由原任务提出人回答".into());
    }
    let confirmation = task
        .confirmation
        .as_ref()
        .ok_or_else(|| "该问题已处理".to_string())?;
    if confirmation.question.id != target.question_id
        || confirmation.question.version != target.version
    {
        return Err("问题已更新".into());
    }
    if confirmation.answer.is_some() || task.status != "blocked" {
        return Err("该问题已处理".into());
    }
    check_queue(ui, &target.task_id, &target.question_id, &target.version)?;
    Ok(())
}

pub(super) fn check_queue(
    ui: &UiState,
    task_id: &str,
    question_id: &str,
    version: &str,
) -> Result<(), String> {
    if let Some(position) = ui
        .term_links
        .pending_position(task_id, question_id, version)
    {
        if position >= ACTIVE_QUESTIONS {
            return Err(format!("排队中，前面还有 {position} 个"));
        }
    }
    Ok(())
}

fn activate_checked(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    target: TermTarget,
) -> Result<(), String> {
    sync(ui);
    validate_target(ui, &target)?;
    if confirmation_pending(ui) {
        return Err("请先按 Enter 确认或 Esc 取消".into());
    }
    if let Some(idx) = ui.term_links.focusable().iter().position(|t| t == &target) {
        ui.term_links.focus = Some(idx);
    }
    match target.kind {
        TermKind::Locate => {
            ui.term_links.list = None;
            ui.term_links.list_hits.clear();
            ui.term_links.locate = Some(target.clone());
            ui.term_links.card_scroll = 0;
            ui.term_links.focus = None;
            ui.term_links.reveal_focus = false;
            ui.toast = format!(
                "回复对象：{}·{} · 查看待决详情，不发送回复",
                target.task_title, target.question_title
            );
            Ok(())
        }
        TermKind::Defer => {
            let position = ui
                .term_links
                .queue
                .iter()
                .position(|&index| {
                    let card = &ui.term_links.cards[index];
                    card.task_id == target.task_id
                        && card.question_id == target.question_id
                        && card.version == target.version
                })
                .ok_or_else(|| "该问题已处理".to_string())?;
            let index = ui.term_links.queue.remove(position);
            ui.term_links.queue.push(index);
            ui.term_links.focus = None;
            ui.term_links.list_hits.clear();
            if let Some(list) = &mut ui.term_links.list {
                list.focus = None;
                list.reveal_focus = true;
            }
            ui.toast = format!(
                "回复对象：{}·{} · 已排到队尾",
                target.task_title, target.question_title
            );
            Ok(())
        }
        TermKind::Stale => Err("该问题已处理".into()),
        TermKind::Queued => Err("问题已就绪，请重新选择".into()),
        TermKind::Explain | TermKind::Exception => {
            let explanation =
                ui.term_links
                    .cards
                    .iter()
                    .find(|card| {
                        card.task_id == target.task_id
                            && card.question_id == target.question_id
                            && card.version == target.version
                    })
                    .and_then(|card| {
                        card.question.explanations.iter().find(|explanation| {
                            Some(&explanation.id) == target.explanation_id.as_ref()
                        })
                    })
                    .ok_or_else(|| "说明不存在".to_string())?;
            if (target.kind == TermKind::Exception)
                != (explanation.kind == TaskExplanationKind::Exception)
            {
                return Err("说明类型已更新".into());
            }
            ui.toast = format!(
                "回复对象：{}·{} · 查看说明，不发送回复",
                target.task_title, target.question_title,
            );
            open_drawer(ui, &target);
            Ok(())
        }
        TermKind::Option => {
            let option_id = target
                .option_id
                .clone()
                .ok_or_else(|| "选项不存在".to_string())?;
            if confirm_option(ui, &target.task_id, &option_id, None) {
                return Ok(());
            }
            submit_option(ui, net, &target, &option_id)?;
            ui.toast = format!(
                "回复对象：{}·{} · 选项 {}",
                target.task_title, target.question_title, option_id
            );
            ui.term_links.list = None;
            ui.term_links.list_hits.clear();
            Ok(())
        }
    }
}

fn submit_option(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    target: &TermTarget,
    option_id: &str,
) -> Result<(), String> {
    let task = ui
        .tasks
        .records()
        .iter()
        .find(|task| task.id == target.task_id)
        .cloned()
        .ok_or_else(|| "任务不存在".to_string())?;
    if task.from != ui.name {
        return Err("只能由原任务提出人回答".into());
    }
    let confirmation = task
        .confirmation
        .as_ref()
        .ok_or_else(|| "该问题已处理".to_string())?;
    if confirmation.question.id != target.question_id {
        return Err("该问题已处理".into());
    }
    if confirmation.question.version != target.version {
        return Err("问题已更新".into());
    }
    if confirmation.answer.is_some() {
        return Err("该问题已处理".into());
    }
    if task.status != "blocked" {
        return Err("任务不处于待决状态".into());
    }
    if !confirmation
        .question
        .options
        .iter()
        .any(|option| option.id == option_id)
    {
        return Err("选项不存在".into());
    }
    let answer = ui.tasks.begin_term_answer(
        &target.task_id,
        &target.question_id,
        &target.version,
        option_id,
    )?;
    if answer.version != target.version || answer.choice.as_deref() != Some(option_id) {
        return Err("回答结果未知，请稍后再试".into());
    }
    match net {
        Some(net)
            if net
                .try_send(ClientMsg::TaskAnswer { answer, from: None })
                .is_ok() =>
        {
            ui.tasks
                .mark_term_answer_sent(&target.task_id, &target.question_id);
            Ok(())
        }
        _ => {
            ui.tasks
                .clear_term_answer_submission(&target.task_id, &target.question_id);
            Err("回答没发出去，请重试".into())
        }
    }
}

fn open_drawer(ui: &mut UiState, target: &TermTarget) {
    let Some(explanation_id) = &target.explanation_id else {
        return;
    };
    let Some(card) = ui.term_links.cards.iter().find(|card| {
        card.task_id == target.task_id
            && card.question_id == target.question_id
            && card.version == target.version
    }) else {
        return;
    };
    let Some(explanation) = card
        .question
        .explanations
        .iter()
        .find(|item| &item.id == explanation_id)
        .cloned()
    else {
        return;
    };
    ui.term_links.list = None;
    ui.term_links.list_hits.clear();
    if ui
        .term_links
        .drawer
        .last()
        .is_some_and(|page| page.explanation.id == explanation.id)
    {
        return;
    }
    push_drawer(
        ui,
        DrawerPage {
            task_id: target.task_id.clone(),
            question_id: target.question_id.clone(),
            version: target.version.clone(),
            explanation,
            focus: None,
            scroll: 0,
            reveal_focus: false,
        },
    );
}

fn push_drawer(ui: &mut UiState, page: DrawerPage) {
    if ui.term_links.drawer.len() >= DRAWER_DEPTH {
        ui.toast = "说明最多展开2层，Esc 返回".into();
        return;
    }
    ui.term_links.drawer_hits.clear();
    ui.term_links.drawer.push(page);
}

fn activate_reference(ui: &mut UiState, index: usize) {
    let Some(page) = ui.term_links.drawer.last().cloned() else {
        return;
    };
    let Some(reference) = page.explanation.related.get(index) else {
        return;
    };
    if let TaskReferenceTarget::Explanation { id } = &reference.target {
        open_drawer(
            ui,
            &TermTarget {
                task_id: page.task_id,
                question_id: page.question_id,
                version: page.version,
                kind: TermKind::Explain,
                option_id: None,
                explanation_id: Some(id.clone()),
                task_title: String::new(),
                question_title: String::new(),
            },
        );
        return;
    }
    let (what, impact) = match &reference.target {
        TaskReferenceTarget::File { path } => (path.clone(), "仅查看路径，不读取或修改文件。"),
        TaskReferenceTarget::Command { command } => (command.clone(), "仅查看命令，不执行。"),
        TaskReferenceTarget::Message { job_id } => {
            let Some(bubble) = ui
                .bubbles
                .iter()
                .find(|bubble| bubble.job_id.as_ref() == Some(job_id))
            else {
                ui.toast = format!("相关消息不在本地历史中：{job_id}");
                return;
            };
            (
                format!("{}：{}", bubble.from, bubble.text),
                "仅查看相关消息，不发送回复。",
            )
        }
        TaskReferenceTarget::Explanation { .. } => unreachable!(),
    };
    push_drawer(
        ui,
        DrawerPage {
            task_id: page.task_id,
            question_id: page.question_id,
            version: page.version,
            explanation: TaskExplanation {
                id: format!("reference-{index}"),
                label: reference.label.clone(),
                kind: TaskExplanationKind::Explanation,
                what,
                why: format!("来自「{}」的相关位置。", page.explanation.label),
                impact: impact.into(),
                related: Vec::new(),
            },
            focus: None,
            scroll: 0,
            reveal_focus: false,
        },
    );
}

pub(super) fn close_drawer_layer(ui: &mut UiState) -> bool {
    if ui.term_links.list.take().is_some() {
        ui.term_links.list_hits.clear();
        return true;
    }
    if ui.term_links.drawer.is_empty() {
        let closed = ui.term_links.locate.take().is_some();
        if closed {
            ui.term_links.clear_frame_marks();
            ui.term_links.focus = None;
        }
        return closed;
    }
    ui.term_links.drawer.pop();
    ui.term_links.drawer_hits.clear();
    true
}

pub(super) fn drawer_open(ui: &UiState) -> bool {
    !ui.term_links.drawer.is_empty()
        || ui.term_links.list.is_some()
        || ui.term_links.locate.is_some()
}

pub(super) fn open_pending(ui: &mut UiState) -> bool {
    sync(ui);
    let fallback = super::status::pending_tasks(ui)
        .find(|task| {
            !ui.term_links
                .pending_cards()
                .any(|card| card.task_id == task.id)
        })
        .map(|task| task.id.clone());
    if let Some(id) = fallback {
        super::tasks::open_task(ui, &id);
        return true;
    }
    if ui.term_links.pending_count() == 0 {
        return false;
    }
    ui.term_links.list = Some(PendingList::default());
    ui.term_links.focus = None;
    true
}

fn list_target(card: &TermCard, kind: TermKind) -> TermTarget {
    TermTarget {
        task_id: card.task_id.clone(),
        question_id: card.question_id.clone(),
        version: card.version.clone(),
        kind,
        option_id: if kind == TermKind::Option {
            card.question.default_option.clone()
        } else {
            None
        },
        explanation_id: None,
        task_title: card.task_title.clone(),
        question_title: card.question.title.clone(),
    }
}

fn list_targets(ui: &UiState) -> Vec<TermTarget> {
    ui.term_links
        .pending_cards()
        .take(ACTIVE_QUESTIONS)
        .flat_map(|card| {
            let mut targets = vec![list_target(card, TermKind::Locate)];
            if card.question.default_option.is_some() {
                targets.push(list_target(card, TermKind::Option));
            }
            targets.push(list_target(card, TermKind::Defer));
            targets
        })
        .collect()
}

fn pending_list_key(
    ui: &mut UiState,
    key: crossterm::event::KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) {
    use crossterm::event::{KeyCode, KeyModifiers};
    sync(ui);
    match key.code {
        KeyCode::Esc => {
            close_drawer_layer(ui);
        }
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
            let targets = list_targets(ui);
            let list = ui.term_links.list.as_mut().unwrap();
            let n = targets.len();
            if n == 0 {
                list.focus = None;
                return;
            }
            let reverse = match key.code {
                KeyCode::BackTab | KeyCode::Left => true,
                KeyCode::Right => false,
                _ => key.modifiers.contains(KeyModifiers::SHIFT),
            };
            let current = list
                .focus
                .as_ref()
                .and_then(|focus| targets.iter().position(|t| t == focus));
            let index = match current {
                Some(i) if reverse => (i + n - 1) % n,
                Some(i) => (i + 1) % n,
                None if reverse => n - 1,
                None => 0,
            };
            list.focus = Some(targets[index].clone());
            list.reveal_focus = true;
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            if let Some(target) = ui
                .term_links
                .list
                .as_ref()
                .and_then(|list| list.focus.clone())
            {
                activate(ui, net, target);
            }
        }
        KeyCode::Up | KeyCode::PageUp | KeyCode::Down | KeyCode::PageDown => {
            let n = ui.term_links.pending_count();
            let list = ui.term_links.list.as_mut().unwrap();
            list.scroll = if matches!(key.code, KeyCode::Up | KeyCode::PageUp) {
                list.scroll.saturating_sub(1)
            } else {
                (list.scroll + 1).min(n.saturating_sub(1))
            };
        }
        _ => {}
    }
}

fn draw_pending_list(frame: &mut Frame, ui: &mut UiState) {
    sync(ui);
    let first = list_targets(ui).into_iter().next();
    let list = ui.term_links.list.as_mut().unwrap();
    if list.focus.is_none() {
        list.focus = first;
        list.reveal_focus = true;
    }
    let focus = list.focus.clone();
    let now = crate::protocol::now_ms();
    let mut rows = Vec::new();
    let mut marks = Vec::new();
    for (position, card) in ui.term_links.pending_cards().enumerate() {
        let queued = position >= ACTIVE_QUESTIONS;
        let target = list_target(card, TermKind::Locate);
        let mut parts = vec![
            (card.task_title.clone(), Some(target.clone())),
            (" · ".into(), None),
            (card.question.title.clone(), Some(target.clone())),
            (" · ".into(), None),
            (
                format!("等待 {}s", now.saturating_sub(card.waiting_since_ms) / 1000),
                Some(target),
            ),
            (" · ".into(), None),
        ];
        if let Some(option) = card
            .question
            .options
            .iter()
            .find(|option| Some(&option.id) == card.question.default_option.as_ref())
        {
            parts.push((
                format!("▸{}", option.label),
                Some(list_target(card, TermKind::Option)),
            ));
            parts.push((format!("（{}）", option.cost), None));
        } else {
            parts.push(("无默认选项".into(), None));
        }
        parts.push((" · ".into(), None));
        parts.push(("稍后".into(), Some(list_target(card, TermKind::Defer))));
        if queued {
            parts.push((format!(" · 排队中，前面还有 {position} 个"), None));
        }
        let mut spans = Vec::new();
        let mut col = 0;
        for (text, target) in parts {
            let w = UnicodeWidthStr::width(text.as_str());
            let mut style = if queued || target.is_none() {
                Style::default().fg(ui.palette.dim)
            } else if target == focus {
                Style::default()
                    .fg(ui.palette.ink)
                    .bg(ui.palette.gold)
                    .add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
            } else {
                Style::default()
                    .fg(ui.palette.mist)
                    .add_modifier(Modifier::UNDERLINED)
            };
            if !queued
                && target
                    .as_ref()
                    .is_some_and(|target| target.kind == TermKind::Option)
            {
                style = style.add_modifier(Modifier::BOLD);
            }
            if let Some(target) = target {
                marks.push(TermMark {
                    line: rows.len(),
                    col: col as u16,
                    w: w as u16,
                    osc8: osc8_uri(&target),
                    target,
                });
            }
            spans.push(Span::styled(text, style));
            col += w;
        }
        rows.push(Line::from(spans));
    }
    if rows.is_empty() {
        rows.push(Line::from("暂无待决问题"));
    }
    let area = frame.area();
    let height = (area.height / 3).max(6).min(area.height);
    let drawer = Rect::new(
        area.x,
        area.bottom().saturating_sub(height),
        area.width,
        height,
    );
    let body_height = height.saturating_sub(2) as usize;
    let cols = area.width as usize;
    let pending = ui.term_links.pending_count();
    let list = ui.term_links.list.as_mut().unwrap();
    if std::mem::take(&mut list.reveal_focus) {
        if let Some(mark) = marks
            .iter()
            .find(|mark| Some(&mark.target) == focus.as_ref())
        {
            if mark.line < list.scroll || mark.line >= list.scroll + body_height {
                list.scroll = mark.line;
            }
            let end = mark.col as usize + mark.w as usize;
            list.horizontal = if end > cols {
                end.saturating_sub(cols)
            } else {
                0
            };
        }
    }
    list.scroll = list.scroll.min(rows.len().saturating_sub(body_height));
    for mark in marks {
        let start = (mark.col as usize).saturating_sub(list.horizontal);
        let end = (mark.col as usize + mark.w as usize)
            .saturating_sub(list.horizontal)
            .min(cols);
        if mark.line >= list.scroll && mark.line < list.scroll + body_height && end > start {
            ui.term_links.list_hits.push(TermHit {
                x: area.x + start as u16,
                y: drawer.y + 1 + (mark.line - list.scroll) as u16,
                w: (end - start) as u16,
                target: mark.target,
                osc8: mark.osc8,
            });
        }
    }
    frame.render_widget(Clear, drawer);
    frame.render_widget(
        Paragraph::new(fit(
            &format!("待决清单 · {pending} 个 · {}", ui.toast),
            cols,
        )),
        Rect {
            height: height.min(1),
            ..drawer
        },
    );
    frame.render_widget(
        Paragraph::new(
            rows.into_iter()
                .skip(list.scroll)
                .take(body_height)
                .collect::<Vec<_>>(),
        )
        .scroll((0, list.horizontal.min(u16::MAX as usize) as u16)),
        Rect {
            y: drawer.y.saturating_add(1),
            height: body_height as u16,
            ..drawer
        },
    );
    if height >= 2 {
        frame.render_widget(
            Paragraph::new(super::status::shortcuts(
                ui,
                cols,
                &[],
                &[
                    ("←→", "词条"),
                    ("↑↓", "滚动"),
                    ("enter", "选择"),
                    ("esc", "关闭"),
                ],
            )),
            Rect {
                y: drawer.bottom() - 1,
                height: 1,
                ..drawer
            },
        );
    }
}

pub(super) fn draw_drawer(frame: &mut Frame, ui: &mut UiState) {
    ui.term_links.list_hits.clear();
    if ui.term_links.list.is_some() {
        draw_pending_list(frame, ui);
        return;
    }
    ui.term_links.drawer_hits.clear();
    if ui.term_links.drawer.is_empty() && ui.term_links.locate.is_some() {
        let area = frame.area();
        let height = (area.height / 3).max(6).min(area.height);
        let drawer = Rect::new(
            area.x,
            area.bottom().saturating_sub(height),
            area.width,
            height,
        );
        let mut rows = Vec::new();
        append_cards(ui, &mut rows, area.width as usize);
        let body_height = height.saturating_sub(1) as usize;
        reveal_focus(ui, rows.len(), body_height);
        let start = ui.term_links.card_scroll;
        publish_hits(ui, start, body_height, (drawer.x, drawer.y));
        frame.render_widget(Clear, drawer);
        frame.render_widget(
            Paragraph::new(
                rows.into_iter()
                    .skip(start)
                    .take(body_height)
                    .collect::<Vec<_>>(),
            ),
            Rect {
                height: body_height as u16,
                ..drawer
            },
        );
        if height > 0 {
            frame.render_widget(
                Paragraph::new(super::status::shortcuts(
                    ui,
                    area.width as usize,
                    &[],
                    &[
                        ("tab", "词条"),
                        ("↑↓", "滚动"),
                        ("enter", "选择"),
                        ("esc", "关闭"),
                    ],
                )),
                Rect::new(drawer.x, drawer.bottom() - 1, drawer.width, 1),
            );
        }
        return;
    }
    let Some(page) = ui.term_links.drawer.last_mut() else {
        return;
    };
    let area = frame.area();
    let height = (area.height / 3).max(6).min(area.height);
    let drawer = Rect {
        x: area.x,
        y: area.y.saturating_add(area.height.saturating_sub(height)),
        width: area.width,
        height,
    };
    let cols = drawer.width as usize;
    let mut rows = Vec::new();
    for text in [
        format!("是什么：{}", page.explanation.what),
        format!("为什么出现在这里：{}", page.explanation.why),
        format!("选了会怎样、不选会怎样：{}", page.explanation.impact),
        "相关位置：".into(),
    ] {
        rows.extend(
            super::paint::wrap_spans(
                vec![Span::styled(text, Style::default().fg(ui.palette.mist))],
                cols,
            )
            .into_iter()
            .map(Line::from),
        );
    }
    let mut links = Vec::new();
    for (index, related) in page.explanation.related.iter().enumerate() {
        let detail = match &related.target {
            crate::protocol::TaskReferenceTarget::Explanation { id } => format!("说明:{id}"),
            crate::protocol::TaskReferenceTarget::File { path } => path.clone(),
            crate::protocol::TaskReferenceTarget::Command { command } => command.clone(),
            crate::protocol::TaskReferenceTarget::Message { job_id } => format!("消息:{job_id}"),
        };
        let style = if page.focus == Some(index) {
            Style::default().fg(ui.palette.ink).bg(ui.palette.gold)
        } else {
            Style::default().fg(ui.palette.mention)
        }
        .add_modifier(Modifier::UNDERLINED);
        for row in super::paint::wrap_spans(
            vec![Span::styled(
                format!("· {}（{detail}）", related.label),
                style,
            )],
            cols,
        ) {
            links.push((rows.len(), super::paint::span_width(&row) as u16, index));
            rows.push(Line::from(row));
        }
    }
    let height = drawer.height.saturating_sub(2) as usize;
    ui.term_links.drawer_max = rows.len().saturating_sub(height);
    if std::mem::take(&mut page.reveal_focus) {
        if let Some((line, ..)) = links.iter().find(|(_, _, i)| Some(*i) == page.focus) {
            if *line < page.scroll || *line >= page.scroll + height {
                page.scroll = *line;
            }
        }
    }
    page.scroll = page.scroll.min(ui.term_links.drawer_max);
    for (line, width, index) in links {
        if line >= page.scroll && line < page.scroll + height {
            ui.term_links.drawer_hits.push((
                Rect::new(
                    drawer.x,
                    drawer.y + 1 + (line - page.scroll) as u16,
                    width,
                    1,
                ),
                index,
            ));
        }
    }
    frame.render_widget(Clear, drawer);
    frame.render_widget(
        Paragraph::new(Line::styled(
            fit(&format!("说明 · {}", page.explanation.label), cols),
            Style::default()
                .fg(ui.palette.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Rect {
            height: drawer.height.min(1),
            ..drawer
        },
    );
    frame.render_widget(
        Paragraph::new(
            rows.into_iter()
                .skip(page.scroll)
                .take(height)
                .collect::<Vec<_>>(),
        )
        .style(Style::default().bg(Color::Reset)),
        Rect {
            y: drawer.y + 1,
            height: height as u16,
            ..drawer
        },
    );
    if drawer.height >= 2 {
        frame.render_widget(
            Paragraph::new(super::status::shortcuts(
                ui,
                cols,
                &[],
                &[
                    ("tab", "词条"),
                    ("↑↓", "滚动"),
                    ("enter", "打开"),
                    ("esc", "返回"),
                ],
            )),
            Rect {
                y: drawer.y + drawer.height - 1,
                height: 1,
                ..drawer
            },
        );
    }
}

pub(super) fn key(
    ui: &mut UiState,
    key: crossterm::event::KeyEvent,
    net: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    if key.kind == KeyEventKind::Release {
        return false;
    }
    if confirmation_key(ui, key, net) {
        return true;
    }
    if ui.term_links.list.is_some() {
        pending_list_key(ui, key, net);
        return true;
    }
    if !ui.term_links.drawer.is_empty() {
        match key.code {
            KeyCode::Esc => {
                close_drawer_layer(ui);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let page = ui.term_links.drawer.last_mut().unwrap();
                let n = page.explanation.related.len();
                if n > 0 {
                    let reverse =
                        key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                    page.focus = Some(match page.focus {
                        Some(i) if reverse => (i + n - 1) % n,
                        Some(i) => (i + 1) % n,
                        None if reverse => n - 1,
                        None => 0,
                    });
                    page.reveal_focus = true;
                }
            }
            KeyCode::Enter | KeyCode::Right => {
                if let Some(index) = ui.term_links.drawer.last().and_then(|page| page.focus) {
                    activate_reference(ui, index);
                }
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let page = ui.term_links.drawer.last_mut().unwrap();
                page.scroll = if matches!(key.code, KeyCode::Up | KeyCode::PageUp) {
                    page.scroll.saturating_sub(1)
                } else {
                    (page.scroll + 1).min(ui.term_links.drawer_max)
                };
            }
            _ => {}
        }
        return true;
    }
    if ui.tasks.page != super::tasks::Page::Current {
        return false;
    }
    if key.code == KeyCode::Char('g')
        && key.modifiers.is_empty()
        && ui.input.is_empty()
        && ui.images.is_empty()
    {
        return open_pending(ui) || drawer_open(ui);
    }
    if ui.term_links.locate.is_some() {
        match key.code {
            KeyCode::Esc => {
                close_drawer_layer(ui);
                return true;
            }
            KeyCode::Up | KeyCode::PageUp => {
                ui.term_links.card_scroll = ui.term_links.card_scroll.saturating_sub(1);
                return true;
            }
            KeyCode::Down | KeyCode::PageDown => {
                ui.term_links.card_scroll =
                    (ui.term_links.card_scroll + 1).min(ui.term_links.card_max);
                return true;
            }
            _ => {}
        }
    }
    if ui.term_links.pending_count() == 0 || ui.term_links.marks.is_empty() {
        return ui.term_links.locate.is_some();
    }
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let term_nav =
        ui.term_links.focus.is_some() || ui.input.is_empty() || ui.term_links.locate.is_some();
    match key.code {
        KeyCode::BackTab if term_nav => {
            cycle_focus(ui, true);
            true
        }
        KeyCode::Tab if shift && term_nav => {
            cycle_focus(ui, true);
            true
        }
        KeyCode::Tab if !shift && term_nav && !key.modifiers.contains(KeyModifiers::CONTROL) => {
            cycle_focus(ui, false);
            true
        }
        KeyCode::Enter if ui.term_links.focus.is_some() && key.modifiers.is_empty() => {
            let idx = ui.term_links.focus.unwrap();
            let Some(target) = ui.term_links.focusable().get(idx).cloned() else {
                return false;
            };
            activate(ui, net, target)
        }
        KeyCode::Right if ui.term_links.focus.is_some() && key.modifiers.is_empty() => {
            let idx = ui.term_links.focus.unwrap();
            let Some(target) = ui.term_links.focusable().get(idx).cloned() else {
                return false;
            };
            if !matches!(target.kind, TermKind::Option) {
                return false;
            }
            let Some(option_id) = &target.option_id else {
                return false;
            };
            let explanation_id = ui
                .term_links
                .cards
                .iter()
                .find(|card| {
                    card.task_id == target.task_id
                        && card.question_id == target.question_id
                        && card.version == target.version
                })
                .and_then(|card| {
                    card.question
                        .options
                        .iter()
                        .find(|option| &option.id == option_id)
                        .and_then(|option| option.explanation.clone())
                });
            let Some(explanation_id) = explanation_id else {
                return false;
            };
            let mut explain = target.clone();
            explain.kind = TermKind::Explain;
            explain.option_id = None;
            explain.explanation_id = Some(explanation_id);
            activate(ui, net, explain);
            true
        }
        KeyCode::Esc if ui.term_links.focus.is_some() => {
            ui.term_links.focus = None;
            true
        }
        _ => ui.term_links.locate.is_some(),
    }
}

fn cycle_focus(ui: &mut UiState, reverse: bool) {
    let n = ui.term_links.focusable().len();
    if n == 0 {
        ui.term_links.focus = None;
        return;
    }
    ui.term_links.focus = Some(match ui.term_links.focus {
        Some(i) if reverse => (i + n - 1) % n,
        Some(i) => (i + 1) % n,
        None if reverse => n - 1,
        None => 0,
    });
    ui.term_links.reveal_focus = true;
    if let Some(label) = ui.term_links.focus_label() {
        ui.toast = label;
    }
}

/// 构造测试用词条问题（虚构名）。
#[cfg(test)]
pub(super) fn sample_question() -> TaskQuestion {
    TaskQuestion {
        id: "q-sample".into(),
        version: "v1".into(),
        title: "计划确认".into(),
        prompt: "选择改造范围".into(),
        default_option: Some("small".into()),
        allow_input: false,
        options: vec![
            TaskOption {
                id: "small".into(),
                label: "拆分模块".into(),
                cost: "多花约10分钟".into(),
                explanation: Some("coupling".into()),
            },
            TaskOption {
                id: "large".into(),
                label: "直接改入口".into(),
                cost: "会动到3个调用方".into(),
                explanation: None,
            },
        ],
        explanations: vec![
            TaskExplanation {
                id: "coupling".into(),
                label: "模块耦合度".into(),
                kind: TaskExplanationKind::Explanation,
                what: "三个入口共用调度器。".into(),
                why: "本次需要隔离修改范围。".into(),
                impact: "拆分可减小回归范围。".into(),
                related: vec![crate::protocol::TaskReference {
                    label: "调度入口".into(),
                    target: crate::protocol::TaskReferenceTarget::File {
                        path: "src/hub/scheduler.rs".into(),
                    },
                }],
            },
            TaskExplanation {
                id: "risk".into(),
                label: "上次回归失败".into(),
                kind: TaskExplanationKind::Exception,
                what: "之前的改造出现回归。".into(),
                why: "这次修改相同入口。".into(),
                impact: "先隔离模块可减少受影响范围。".into(),
                related: vec![crate::protocol::TaskReference {
                    label: "失败位置".into(),
                    target: crate::protocol::TaskReferenceTarget::File {
                        path: "src/hub/tests.rs".into(),
                    },
                }],
            },
        ],
    }
}

#[cfg(test)]
pub(super) fn sample_task(id: &str, from: &str, question: TaskQuestion) -> Task {
    let mut task: Task = serde_json::from_value(serde_json::json!({
        "id": id,
        "job_id": id,
        "scope": "room",
        "peer": null,
        "from": from,
        "runner": "worker",
        "title": "调度改造",
        "status": "blocked",
        "result": "",
        "updated_ms": 1
    }))
    .unwrap();
    task.confirmation = Some(crate::protocol::TaskConfirmation {
        withdrawn: false,
        step: 1,
        question,
        answer: None,
    });
    task
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::tests::sample;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    const SOURCE: &str = "0123456789abcdef0123456789abcdef";

    fn external_link(ui: &mut UiState, kind: &str, extra: &str) -> TermUri {
        ui.term_links.source = Some(SOURCE.into());
        TermUri::parse(&format!(
            "rumi://term/v1/{kind}?task=t-alpha&question=q-sample&version=v1&source={SOURCE}&{extra}"
        ).trim_end_matches('&')).unwrap()
    }

    fn dangerous_ui(cost: &str) -> UiState {
        let mut ui = sample();
        let mut question = sample_question();
        question.options[0].cost = cost.into();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", question)]);
        sync(&mut ui);
        ui
    }

    #[test]
    fn dangerous_option_only_enter_confirms_and_echoes_bound_recipient() {
        use crossterm::event::KeyEventKind;
        for cost in [
            "不可恢复",
            "会覆盖原配置",
            "会 push 到远端",
            "会 PUSH",
            "会删除文件",
        ] {
            let mut ui = dangerous_ui(cost);
            let link = external_link(&mut ui, "option", "option=small");
            let (tx, mut rx) = mpsc::channel(8);
            open_uri(&mut ui, Some(&tx), &link).unwrap();
            assert!(rx.try_recv().is_err());
            assert!(ui.toast.contains(&format!("将执行：拆分模块（{cost}）")));
            assert!(ui.toast.contains("回复对象：调度改造·计划确认"));
            let deadline = ui.term_links.confirmation.as_ref().unwrap().deadline;
            assert!(open_uri(&mut ui, Some(&tx), &link).is_err());
            assert_eq!(
                ui.term_links.confirmation.as_ref().unwrap().deadline,
                deadline
            );
            for key in [
                KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat),
                KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release),
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            ] {
                assert!(confirmation_key(&mut ui, key, Some(&tx)));
                assert!(rx.try_recv().is_err());
            }
            assert!(confirmation_key(
                &mut ui,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                Some(&tx),
            ));
            let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
                panic!("expected bound answer");
            };
            assert_eq!(answer.task_id, "t-alpha");
            assert_eq!(answer.question_id, "q-sample");
            assert_eq!(answer.version, "v1");
            assert_eq!(answer.choice.as_deref(), Some("small"));
            assert!(rx.try_recv().is_err());
            assert!(!confirmation_pending(&ui));
        }
    }

    #[test]
    fn dangerous_option_escape_and_exact_five_second_deadline_never_submit() {
        for timeout in [false, true] {
            let mut ui = dangerous_ui("会删除文件");
            let link = external_link(&mut ui, "option", "option=small");
            let (tx, mut rx) = mpsc::channel(8);
            let before = Instant::now();
            open_uri(&mut ui, Some(&tx), &link).unwrap();
            let confirmation = ui.term_links.confirmation.as_mut().unwrap();
            assert!(confirmation.deadline >= before + Duration::from_secs(5));
            assert!(confirmation.deadline <= Instant::now() + Duration::from_secs(5));
            if timeout {
                confirmation.deadline = Instant::now();
            }
            assert!(confirmation_key(
                &mut ui,
                KeyEvent::new(
                    if timeout {
                        KeyCode::Enter
                    } else {
                        KeyCode::Esc
                    },
                    KeyModifiers::NONE,
                ),
                Some(&tx),
            ));
            assert!(ui.toast.contains(if timeout { "超时" } else { "取消" }));
            assert!(!confirmation_pending(&ui));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn dangerous_option_expiry_refreshes_banner_without_user_input() {
        let mut ui = dangerous_ui("不可恢复");
        let link = external_link(&mut ui, "option", "option=small");
        open_uri(&mut ui, None, &link).unwrap();
        let screen = render(&mut ui, 160, 30);
        assert!(super::super::tests::frame_text(&screen).contains("将执行：拆分模块（不可恢复）"));
        ui.term_links.confirmation.as_mut().unwrap().deadline = Instant::now();
        assert_eq!(confirmation_wait(&ui), Some(Duration::ZERO));
        let screen = render(&mut ui, 160, 30);
        let text = super::super::tests::frame_text(&screen);
        assert!(!text.contains("将执行：拆分模块"));
        assert!(!confirmation_pending(&ui));
        assert!(ui.toast.contains("超时"));
    }

    #[test]
    fn dangerous_option_revalidates_version_processed_owner_and_queue_on_enter() {
        for change in ["version", "processed", "owner", "queue", "removed"] {
            let mut ui = dangerous_ui("会覆盖");
            let mut records = ui.tasks.records().to_vec();
            records.extend(["b", "c"].map(|id| sample_task(id, "alice", sample_question())));
            ui.tasks.sync(records.clone());
            let link = external_link(&mut ui, "option", "option=small");
            let (tx, mut rx) = mpsc::channel(8);
            open_uri(&mut ui, Some(&tx), &link).unwrap();
            match change {
                "version" => {
                    records[0].confirmation.as_mut().unwrap().question.version = "v2".into();
                }
                "processed" => records[0].status = "inflight".into(),
                "owner" => ui.name = "bob".into(),
                "queue" => ui.term_links.queue = vec![1, 2, 0],
                "removed" => {
                    records.remove(0);
                }
                _ => unreachable!(),
            }
            ui.tasks.sync(records);
            assert!(confirmation_key(
                &mut ui,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                Some(&tx),
            ));
            assert!(!confirmation_pending(&ui));
            assert!(rx.try_recv().is_err());
            assert!(!ui.toast.contains("选项 small"));
        }
    }

    #[test]
    fn dangerous_mouse_keyboard_and_pending_default_share_confirmation_gate() {
        for entry in ["mouse", "keyboard", "pending"] {
            let mut ui = dangerous_ui("会删除");
            let (tx, mut rx) = mpsc::channel(8);
            if entry != "pending" {
                press(&mut ui, KeyCode::Char('g'));
                render(&mut ui, 160, 30);
                press(&mut ui, KeyCode::Enter);
            }
            render(&mut ui, 160, 30);
            match entry {
                "mouse" => {
                    let hit = ui
                        .term_links
                        .hits
                        .iter()
                        .find(|hit| hit.target.option_id.as_deref() == Some("small"))
                        .unwrap()
                        .clone();
                    assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
                    assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
                }
                "keyboard" => {
                    press(&mut ui, KeyCode::Tab);
                    assert!(key(
                        &mut ui,
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        Some(&tx)
                    ));
                }
                "pending" => {
                    press(&mut ui, KeyCode::Char('g'));
                    press(&mut ui, KeyCode::Tab);
                    press(&mut ui, KeyCode::Tab);
                    assert!(key(
                        &mut ui,
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        Some(&tx)
                    ));
                }
                _ => unreachable!(),
            }
            assert!(confirmation_pending(&ui), "{entry}");
            assert!(rx.try_recv().is_err());
            assert!(key(
                &mut ui,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                Some(&tx)
            ));
            assert!(matches!(
                rx.try_recv().unwrap(),
                ClientMsg::TaskAnswer { .. }
            ));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn dangerous_confirmation_input_is_modal_and_preserves_chat_and_pasted_text() {
        use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
        let mut ui = dangerous_ui("不可恢复");
        ui.input = "保留草稿".into();
        let link = external_link(&mut ui, "option", "option=small");
        let (tx, mut rx) = mpsc::channel(8);
        open_uri(&mut ui, Some(&tx), &link).unwrap();
        let deadline = ui.term_links.confirmation.as_ref().unwrap().deadline;
        let mut hist = super::super::input::InputHist::default();
        let mut inflight = None;
        for event in [
            Event::Paste("粘贴不可提交\n".into()),
            Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        ] {
            super::super::input::handle_key(&mut ui, event, &mut hist, Some(&tx), &mut inflight);
            assert_eq!(ui.input, "保留草稿");
            assert_eq!(
                ui.term_links.confirmation.as_ref().unwrap().deadline,
                deadline
            );
            assert!(rx.try_recv().is_err());
        }
        super::super::input::handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut hist,
            Some(&tx),
            &mut inflight,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::TaskAnswer { .. }
        ));
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.input, "保留草稿");
    }

    #[test]
    fn safe_cost_does_not_confirm_based_on_label_or_explanation() {
        let mut ui = dangerous_ui("只检查，不修改文件");
        let mut records = ui.tasks.records().to_vec();
        let question = &mut records[0].confirmation.as_mut().unwrap().question;
        question.options[0].label = "检查会删除的文件".into();
        question.explanations[0].impact = "不可恢复".into();
        ui.tasks.sync(records);
        let link = external_link(&mut ui, "option", "option=small");
        let (tx, mut rx) = mpsc::channel(8);
        open_uri(&mut ui, Some(&tx), &link).unwrap();
        assert!(!confirmation_pending(&ui));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::TaskAnswer { .. }
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn external_options_use_the_same_binding_echo_and_reject_wrong_source_or_owner() {
        let mut ui = sample();
        ui.tasks.sync(vec![
            sample_task("t-alpha", "alice", sample_question()),
            sample_task("t-other", "bob", sample_question()),
        ]);
        let link = external_link(&mut ui, "option", "option=small");
        let (tx, mut rx) = mpsc::channel(8);
        let mut wrong = link.clone();
        wrong.source = "f".repeat(32);
        assert!(open_uri(&mut ui, Some(&tx), &wrong).is_err());
        wrong = link.clone();
        wrong.task = "t-other".into();
        assert!(open_uri(&mut ui, Some(&tx), &wrong).is_err());
        wrong = link.clone();
        wrong.option = Some("missing".into());
        assert!(open_uri(&mut ui, Some(&tx), &wrong).is_err());
        assert!(rx.try_recv().is_err());
        open_uri(&mut ui, Some(&tx), &link).unwrap();
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("expected bound answer");
        };
        assert_eq!(answer.task_id, "t-alpha");
        assert_eq!(answer.question_id, "q-sample");
        assert_eq!(answer.version, "v1");
        assert_eq!(answer.choice.as_deref(), Some("small"));
        assert!(ui.toast.contains("回复对象：调度改造·计划确认"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn external_expired_or_replaced_links_never_submit_or_open_drawers() {
        let mut ui = sample();
        let mut task = sample_task("t-alpha", "alice", sample_question());
        ui.tasks.sync(vec![task.clone()]);
        let option = external_link(&mut ui, "option", "option=small");
        let explanation = external_link(&mut ui, "explain", "explanation=coupling");
        let (tx, mut rx) = mpsc::channel(8);
        for change_question_id in [false, true] {
            let question = &mut task.confirmation.as_mut().unwrap().question;
            question.version = "v2".into();
            if change_question_id {
                question.id = "q-new".into();
            }
            ui.tasks.sync(vec![task.clone()]);
            for link in [&option, &explanation] {
                assert_eq!(open_uri(&mut ui, Some(&tx), link), Err("问题已更新".into()));
                assert_eq!(ui.toast, "问题已更新");
                assert!(!drawer_open(&ui));
                assert!(rx.try_recv().is_err());
            }
        }
        task.confirmation = None;
        task.status = "done".into();
        ui.tasks.sync(vec![task]);
        assert_eq!(
            open_uri(&mut ui, Some(&tx), &option),
            Err("该问题已处理".into())
        );
        assert_eq!(ui.toast, "该问题已处理");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn external_explanations_and_references_are_bound_to_the_actual_drawer_page() {
        let mut ui = sample();
        let bubbles_before = ui.bubbles.len();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        let link = external_link(&mut ui, "explain", "explanation=coupling");
        let reference = external_link(&mut ui, "reference", "explanation=coupling&reference=0");
        let (tx, mut rx) = mpsc::channel(8);
        assert!(open_uri(&mut ui, Some(&tx), &reference).is_err());
        open_uri(&mut ui, Some(&tx), &link).unwrap();
        assert!(drawer_open(&ui));
        let mut wrong = reference.clone();
        wrong.explanation = Some("risk".into());
        assert!(open_uri(&mut ui, Some(&tx), &wrong).is_err());
        wrong = reference.clone();
        wrong.reference = Some(99);
        assert!(open_uri(&mut ui, Some(&tx), &wrong).is_err());
        open_uri(&mut ui, Some(&tx), &reference).unwrap();
        assert_eq!(ui.term_links.drawer.len(), 2);
        assert!(ui
            .term_links
            .drawer
            .last()
            .unwrap()
            .explanation
            .what
            .contains("src/hub/scheduler.rs"));
        assert!(
            open_uri(&mut ui, Some(&tx), &reference).is_err(),
            "an old index must not activate a different page"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            ui.bubbles.len(),
            bubbles_before,
            "drawers do not publish chat"
        );
    }

    #[test]
    fn abandoned_external_request_does_not_execute_later() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        let link = external_link(&mut ui, "option", "option=small");
        let (reply, result) = tokio::sync::oneshot::channel();
        drop(result);
        let (tx, mut rx) = mpsc::channel(1);
        handle_external_request(
            &mut ui,
            Some(&tx),
            crate::client::term_uri::Request { link, reply },
        );
        assert!(rx.try_recv().is_err());
        assert!(!drawer_open(&ui));
    }

    #[test]
    fn every_emitted_external_uri_carries_source_and_reference_page_identity() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        sync(&mut ui);
        render(&mut ui, 80, 36);
        let area = Rect::new(0, 0, 80, 36);
        assert!(
            screen_links(&ui, area).is_empty(),
            "no working bridge means no dead OSC 8 links"
        );
        let link = external_link(&mut ui, "explain", "explanation=coupling");
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 80, 36);
        let links = screen_links(&ui, area);
        assert!(!links.is_empty());
        for (_, raw) in links {
            let parsed = TermUri::parse(&raw).unwrap();
            assert_eq!(parsed.source, SOURCE);
            assert_eq!(parsed.task, "t-alpha");
        }
        open_uri(&mut ui, None, &link).unwrap();
        render(&mut ui, 80, 36);
        let links = screen_links(&ui, area);
        let reference = links
            .into_iter()
            .map(|(_, raw)| TermUri::parse(&raw).unwrap())
            .find(|parsed| parsed.kind == LinkKind::Reference)
            .unwrap();
        assert_eq!(reference.explanation.as_deref(), Some("coupling"));
        assert_eq!(reference.reference, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_ipc_reaches_source_tui_and_emits_one_bound_answer() {
        use crate::client::term_uri::{forward, Bridge};
        let (requests, mut received) = mpsc::channel(1);
        let bridge = Bridge::start(requests).unwrap();
        let mut ui = sample();
        ui.term_links.source = Some(bridge.source().into());
        ui.tasks.sync(vec![
            sample_task("t-alpha", "alice", sample_question()),
            sample_task("t-beta", "alice", sample_question()),
        ]);
        sync(&mut ui);
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 80, 36);
        let (_, raw) = screen_links(&ui, Rect::new(0, 0, 80, 36))
            .into_iter()
            .find(|(_, raw)| raw.contains("task=t-beta") && raw.contains("option=small"))
            .unwrap();
        let opening = tokio::spawn(async move { forward(&raw).await });
        let request = tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
            .await
            .unwrap()
            .unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        handle_external_request(&mut ui, Some(&tx), request);
        opening.await.unwrap().unwrap();
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("expected bound answer");
        };
        assert_eq!(
            (
                answer.task_id.as_str(),
                answer.question_id.as_str(),
                answer.version.as_str()
            ),
            ("t-beta", "q-sample", "v1")
        );
        assert_eq!(answer.choice.as_deref(), Some("small"));
        assert!(ui.toast.contains("回复对象：调度改造·计划确认"));
        assert!(rx.try_recv().is_err());
        assert!(received.try_recv().is_err());
    }

    fn render(ui: &mut UiState, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|frame| super::super::frame::draw(frame, ui))
            .unwrap();
        term
    }

    fn press(ui: &mut UiState, code: KeyCode) {
        assert!(key(ui, KeyEvent::new(code, KeyModifiers::NONE), None));
    }

    #[test]
    fn pending_list_g_with_zero_pending_does_not_open_drawer() {
        let mut ui = sample();
        ui.input = "git".into();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            None
        ));
        ui.input.clear();
        assert!(!key(
            &mut ui,
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            None
        ));
        assert!(!drawer_open(&ui));
        let mut hist = super::super::input::InputHist::default();
        let mut inflight = None;
        super::super::input::handle_key(
            &mut ui,
            crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            &mut hist,
            None,
            &mut inflight,
        );
        assert_eq!(ui.input, "x");
        assert!(!drawer_open(&ui));
        assert!(ui.term_links.list_hits.is_empty());
    }

    #[test]
    fn pending_shortcut_keeps_removed_question_detail_read_only() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("pending", "alice", sample_question())]);
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 80, 24);
        press(&mut ui, KeyCode::Enter);
        ui.tasks.sync(Vec::new());
        super::super::input::handle_key(
            &mut ui,
            crossterm::event::Event::Key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE)),
            &mut super::super::input::InputHist::default(),
            None,
            &mut None,
        );
        assert!(drawer_open(&ui));
        assert!(ui.input.is_empty());
        press(&mut ui, KeyCode::Esc);
        assert!(!drawer_open(&ui));
    }

    #[test]
    fn pending_list_shows_wait_default_cost_queue_and_only_exports_active_links() {
        let mut ui = sample();
        let now = crate::protocol::now_ms();
        let mut records = ["a", "b", "c"].map(|id| sample_task(id, "alice", sample_question()));
        for task in &mut records {
            task.updated_ms = now - 7000;
        }
        ui.tasks.sync(records.to_vec());
        ui.term_links.source = Some(SOURCE.into());
        press(&mut ui, KeyCode::Char('g'));
        let term = render(&mut ui, 150, 30);
        let text = super::super::tests::frame_text(&term);
        assert!(text.contains("等待 7s"));
        assert!(text.contains("▸拆分模块（多花约10分钟）"));
        assert!(text.contains("排队中，前面还有 2 个"));
        let queued = ui
            .term_links
            .list_hits
            .iter()
            .find(|hit| hit.target.task_id == "c")
            .unwrap();
        let style = &term.backend().buffer()[(queued.x, queued.y)];
        assert_eq!(style.fg, ui.palette.dim);
        assert!(!style.modifier.contains(Modifier::UNDERLINED));
        let uris: Vec<_> = screen_links(&ui, Rect::new(0, 0, 150, 30))
            .into_iter()
            .map(|(_, raw)| TermUri::parse(&raw).unwrap())
            .collect();
        assert!(uris.iter().all(|link| link.task == "a" || link.task == "b"));
        assert!(uris.iter().any(|link| link.kind == LinkKind::Locate));
        assert!(uris.iter().any(|link| link.kind == LinkKind::Defer));
        assert!(uris.iter().any(|link| link.kind == LinkKind::Option));
        let option = ui
            .term_links
            .list_hits
            .iter()
            .find(|hit| hit.target.kind == TermKind::Option)
            .unwrap();
        assert_eq!(option.w as usize, UnicodeWidthStr::width("▸拆分模块"));
        assert!(!ui
            .term_links
            .list_hits
            .iter()
            .any(|hit| hit.y == option.y && hit.x == option.x + option.w));
    }

    #[test]
    fn pending_list_default_keyboard_and_mouse_send_exactly_one_bound_reply() {
        for mouse in [false, true] {
            let mut ui = sample();
            ui.tasks
                .sync(vec![sample_task("a", "alice", sample_question())]);
            press(&mut ui, KeyCode::Char('g'));
            render(&mut ui, 120, 24);
            let (tx, mut rx) = mpsc::channel(8);
            if mouse {
                let hit = ui
                    .term_links
                    .list_hits
                    .iter()
                    .find(|hit| hit.target.kind == TermKind::Option)
                    .unwrap()
                    .clone();
                let mut hist = super::super::input::InputHist::default();
                super::super::input::handle_key(
                    &mut ui,
                    crossterm::event::Event::Mouse(crossterm::event::MouseEvent {
                        kind: crossterm::event::MouseEventKind::Up(
                            crossterm::event::MouseButton::Left,
                        ),
                        column: hit.x,
                        row: hit.y,
                        modifiers: KeyModifiers::NONE,
                    }),
                    &mut hist,
                    Some(&tx),
                    &mut None,
                );
            } else {
                press(&mut ui, KeyCode::Tab);
                assert!(key(
                    &mut ui,
                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                    Some(&tx)
                ));
            }
            assert!(
                matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. }
                if answer.task_id == "a" && answer.question_id == "q-sample"
                && answer.version == "v1" && answer.choice.as_deref() == Some("small"))
            );
            assert!(rx.try_recv().is_err());
            assert!(ui.toast.contains("回复对象：调度改造·计划确认"));
            assert!(ui.term_links.list.is_none());
            assert!(ui.term_links.list_hits.is_empty());
        }
    }

    #[test]
    fn pending_list_defer_rotates_admission_without_moving_original_messages() {
        let mut ui = sample();
        let records = ["a", "b", "c"]
            .map(|id| sample_task(id, "alice", sample_question()))
            .to_vec();
        ui.tasks.sync(records.clone());
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 120, 24);
        let original: Vec<_> = ui
            .term_links
            .cards
            .iter()
            .map(|card| card.task_id.clone())
            .collect();
        press(&mut ui, KeyCode::Tab);
        press(&mut ui, KeyCode::Tab);
        press(&mut ui, KeyCode::Enter);
        assert_eq!(
            ui.term_links
                .pending_cards()
                .map(|card| card.task_id.as_str())
                .collect::<Vec<_>>(),
            ["b", "c", "a"]
        );
        assert_eq!(
            ui.term_links
                .cards
                .iter()
                .map(|card| card.task_id.clone())
                .collect::<Vec<_>>(),
            original
        );
        assert!(ui.toast.contains("已排到队尾"));
        assert!(check_queue(&ui, "c", "q-sample", "v1").is_ok());
        assert!(check_queue(&ui, "a", "q-sample", "v1").is_err());
        let mut reversed = records;
        reversed.reverse();
        ui.tasks.sync(reversed);
        sync(&mut ui);
        assert!(check_queue(&ui, "a", "q-sample", "v1").is_err());
        let (tx, mut rx) = mpsc::channel(8);
        let target = list_target(&ui.term_links.cards[0], TermKind::Option);
        activate(&mut ui, Some(&tx), target);
        assert_eq!(ui.toast, "排队中，前面还有 2 个");
        assert!(rx.try_recv().is_err());
        for _ in 0..18 {
            press(&mut ui, KeyCode::Tab);
            let target = ui.term_links.list.as_ref().unwrap().focus.as_ref().unwrap();
            assert!(target.task_id == "b" || target.task_id == "c");
        }
    }

    #[test]
    fn pending_list_opens_only_selected_detail_without_changing_chat_scroll_or_submitting() {
        let mut ui = sample();
        ui.tasks.sync(
            (0..12)
                .map(|i| sample_task(&format!("t-{i}"), "alice", sample_question()))
                .collect(),
        );
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 45, 18);
        ui.scroll = 0;
        ui.follow = true;
        let (tx, mut rx) = mpsc::channel(8);
        assert!(key(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx)
        ));
        assert!(drawer_open(&ui));
        render(&mut ui, 45, 18);
        assert!(ui.follow);
        assert_eq!(ui.scroll, 0);
        assert!(ui
            .term_links
            .hits
            .iter()
            .any(|hit| hit.target.task_id == "t-0"));
        assert!(ui
            .term_links
            .hits
            .iter()
            .all(|hit| hit.target.task_id == "t-0"));
        assert!(ui.toast.contains("查看待决详情"));
        assert!(rx.try_recv().is_err());
        ui.input = "保留草稿".into();
        let mut history = super::super::input::InputHist::default();
        super::super::input::handle_key(
            &mut ui,
            crossterm::event::Event::Paste("不要写入".into()),
            &mut history,
            Some(&tx),
            &mut None,
        );
        assert_eq!(ui.input, "保留草稿");
        press(&mut ui, KeyCode::Esc);
        let terminal = render(&mut ui, 45, 18);
        assert!(!drawer_open(&ui));
        assert!(ui.term_links.hits.is_empty());
        assert!(!super::super::tests::frame_text(&terminal).contains("要你选"));
    }

    #[test]
    fn pending_list_narrow_keyboard_reveals_default_and_defer_without_cost_hits() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("a", "alice", sample_question())]);
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 24, 16);
        press(&mut ui, KeyCode::Tab);
        let term = render(&mut ui, 24, 16);
        let hit = ui
            .term_links
            .list_hits
            .iter()
            .find(|hit| hit.target.kind == TermKind::Option)
            .unwrap();
        assert_eq!(term.backend().buffer()[(hit.x, hit.y)].bg, ui.palette.gold);
        press(&mut ui, KeyCode::Tab);
        render(&mut ui, 24, 16);
        assert!(ui
            .term_links
            .list_hits
            .iter()
            .any(|hit| hit.target.kind == TermKind::Defer));
        press(&mut ui, KeyCode::BackTab);
        assert_eq!(
            ui.term_links
                .list
                .as_ref()
                .unwrap()
                .focus
                .as_ref()
                .unwrap()
                .kind,
            TermKind::Option
        );
    }

    #[test]
    fn pending_list_stale_selection_and_queued_clicks_never_submit() {
        let mut ui = sample();
        let mut records = ["a", "b", "c"]
            .map(|id| sample_task(id, "alice", sample_question()))
            .to_vec();
        ui.tasks.sync(records.clone());
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 150, 30);
        let (tx, mut rx) = mpsc::channel(8);
        let hits: Vec<_> = ui
            .term_links
            .list_hits
            .iter()
            .filter(|hit| hit.target.task_id == "c")
            .cloned()
            .collect();
        for hit in hits {
            assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
            assert_eq!(ui.toast, "排队中，前面还有 2 个");
        }
        press(&mut ui, KeyCode::Tab);
        records[0].confirmation.as_mut().unwrap().question.version = "v2".into();
        ui.tasks.sync(records);
        assert!(key(
            &mut ui,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(&tx)
        ));
        assert_eq!(ui.toast, "问题已更新");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn external_list_actions_revalidate_versions_and_apply_shared_queue_order() {
        let mut ui = sample();
        let mut records = ["t-alpha", "b", "c"]
            .map(|id| sample_task(id, "alice", sample_question()))
            .to_vec();
        ui.tasks.sync(records.clone());
        let defer = external_link(&mut ui, "defer", "");
        let locate = external_link(&mut ui, "locate", "");
        let (tx, mut rx) = mpsc::channel(8);
        open_uri(&mut ui, Some(&tx), &defer).unwrap();
        assert!(check_queue(&ui, "c", "q-sample", "v1").is_ok());
        assert_eq!(
            open_uri(&mut ui, Some(&tx), &locate),
            Err("排队中，前面还有 2 个".into())
        );
        assert_eq!(
            open_uri(&mut ui, Some(&tx), &defer),
            Err("排队中，前面还有 2 个".into())
        );
        records[0].confirmation.as_mut().unwrap().question.version = "v2".into();
        ui.tasks.sync(records);
        assert_eq!(
            open_uri(&mut ui, Some(&tx), &defer),
            Err("问题已更新".into())
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn only_two_questions_are_focusable_and_queued_cards_have_no_external_links() {
        let mut ui = sample();
        ui.term_links.source = Some(SOURCE.into());
        ui.tasks.sync(
            ["a", "b", "c", "d"]
                .map(|id| sample_task(id, "alice", sample_question()))
                .to_vec(),
        );
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 120);
        publish_hits(&mut ui, 0, lines.len(), (0, 0));
        assert_eq!(ui.term_links.pending_count(), 4);
        assert_eq!(ui.term_links.focusable().len(), 8);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(text.contains("排队中，前面还有 2 个"));
        assert!(text.contains("排队中，前面还有 3 个"));
        for mark in ui
            .term_links
            .marks
            .iter()
            .filter(|mark| mark.target.task_id == "c")
        {
            assert_eq!(mark.target.kind, TermKind::Queued);
            let span = lines[mark.line]
                .spans
                .iter()
                .find(|span| span.content.contains("拆分模块") || span.content == "模块耦合度");
            if let Some(span) = span {
                assert_eq!(span.style.fg, Some(ui.palette.dim));
                assert!(!span.style.add_modifier.contains(Modifier::UNDERLINED));
            }
        }
        for _ in 0..24 {
            press(&mut ui, KeyCode::Tab);
            let target = &ui.term_links.focusable()[ui.term_links.focus.unwrap()];
            assert!(["a", "b"].contains(&target.task_id.as_str()));
        }
        for (_, uri) in screen_links(&ui, Rect::new(0, 0, 120, 80)) {
            assert!(["a", "b"].contains(&TermUri::parse(&uri).unwrap().task.as_str()));
        }
    }

    #[test]
    fn queued_mouse_and_forged_external_targets_never_submit_or_open_drawers() {
        let mut ui = sample();
        ui.tasks.sync(
            ["a", "b", "t-alpha"]
                .map(|id| sample_task(id, "alice", sample_question()))
                .to_vec(),
        );
        let option = external_link(&mut ui, "option", "option=small");
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 120);
        publish_hits(&mut ui, 0, lines.len(), (0, 0));
        let queued: Vec<_> = ui
            .term_links
            .hits
            .iter()
            .filter(|hit| hit.target.task_id == "t-alpha")
            .cloned()
            .collect();
        let (tx, mut rx) = mpsc::channel(16);
        for hit in queued {
            assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
            assert_eq!(ui.toast, "排队中，前面还有 2 个");
            let mut forged = hit.target;
            forged.kind = if forged.option_id.is_some() {
                TermKind::Option
            } else {
                TermKind::Explain
            };
            activate(&mut ui, Some(&tx), forged);
            assert_eq!(ui.toast, "排队中，前面还有 2 个");
        }
        for link in [
            option,
            external_link(&mut ui, "explain", "explanation=coupling"),
            external_link(&mut ui, "exception", "explanation=risk"),
            external_link(&mut ui, "reference", "explanation=coupling&reference=0"),
        ] {
            assert_eq!(
                open_uri(&mut ui, Some(&tx), &link),
                Err("排队中，前面还有 2 个".into())
            );
        }
        assert!(!drawer_open(&ui));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn queue_order_survives_snapshot_reordering_and_promotes_after_answer_or_removal() {
        for remove in [false, true] {
            let mut ui = sample();
            let mut records = ["a", "b", "t-alpha"]
                .map(|id| sample_task(id, "alice", sample_question()))
                .to_vec();
            ui.tasks.sync(records.clone());
            sync(&mut ui);
            records.reverse();
            ui.tasks.sync(records.clone());
            let link = external_link(&mut ui, "option", "option=small");
            let (tx, mut rx) = mpsc::channel(8);
            assert!(open_uri(&mut ui, Some(&tx), &link).is_err());
            assert!(rx.try_recv().is_err());
            if remove {
                records.retain(|task| task.id != "a");
            } else {
                records
                    .iter_mut()
                    .find(|task| task.id == "a")
                    .unwrap()
                    .status = "running".into();
            }
            ui.tasks.sync(records);
            // URI admission must refresh the queue even without a render.
            open_uri(&mut ui, Some(&tx), &link).unwrap();
            assert!(
                matches!(rx.try_recv().unwrap(), ClientMsg::TaskAnswer { answer, .. }
                if answer.task_id == "t-alpha" && answer.choice.as_deref() == Some("small"))
            );
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn replacement_question_joins_tail_without_reusing_old_active_slot() {
        let mut ui = sample();
        let mut records = ["a", "b", "c"]
            .map(|id| sample_task(id, "alice", sample_question()))
            .to_vec();
        ui.tasks.sync(records.clone());
        sync(&mut ui);
        records[0].confirmation.as_mut().unwrap().question.version = "v2".into();
        ui.tasks.sync(records);
        sync(&mut ui);
        assert!(check_queue(&ui, "c", "q-sample", "v1").is_ok());
        assert_eq!(
            check_queue(&ui, "a", "q-sample", "v2"),
            Err("排队中，前面还有 2 个".into())
        );
    }

    #[test]
    fn narrow_chinese_cards_wrap_costs_and_only_link_label_cells() {
        for width in [12, 19, 37, 80] {
            let mut ui = sample();
            ui.tasks
                .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
            sync(&mut ui);
            let mut lines = Vec::new();
            append_cards(&mut ui, &mut lines, width);
            publish_hits(&mut ui, 0, lines.len(), (0, 0));
            let text: String = lines
                .iter()
                .skip(1)
                .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
                .collect();
            assert!(text.contains("▸拆分模块（多花约10分钟）"));
            assert!(text.contains("直接改入口（会动到3个调用方）"));
            assert_eq!(
                ui.term_links.focusable().len(),
                4,
                "wrapped targets deduplicate"
            );
            let mut linked = String::new();
            for (y, line) in lines.iter().enumerate() {
                let mut x = 0;
                for span in &line.spans {
                    let span_width = UnicodeWidthStr::width(span.content.as_ref());
                    let hit = hit_at(&ui, x as u16, y as u16);
                    if let Some(hit) = hit {
                        assert_eq!(ui.term_links.hits[hit].w as usize, span_width);
                        linked.push_str(&span.content);
                    } else {
                        for col in x..x + span_width {
                            assert!(hit_at(&ui, col as u16, y as u16).is_none());
                        }
                    }
                    x += span_width;
                }
                assert!(x <= width, "{x} > {width}");
            }
            assert!(linked.contains("拆分模块"));
            assert!(!linked.contains('（'));
            assert!(!linked.contains("10分钟"));
            press(&mut ui, KeyCode::Tab);
            assert_eq!(ui.term_links.focus, Some(0));
            press(&mut ui, KeyCode::BackTab);
            assert_eq!(ui.term_links.focus, Some(3));
        }
    }

    #[test]
    fn keyboard_focus_is_highlighted_and_scrolled_into_view() {
        let mut ui = sample();
        ui.tasks.sync(
            (0..4)
                .map(|i| sample_task(&format!("t-{i}"), "alice", sample_question()))
                .collect(),
        );
        sync(&mut ui);
        press(&mut ui, KeyCode::Char('g'));
        render(&mut ui, 40, 16);
        press(&mut ui, KeyCode::Enter);
        render(&mut ui, 40, 16);
        press(&mut ui, KeyCode::Tab);
        let term = render(&mut ui, 40, 16);
        let focused = ui
            .term_links
            .hits
            .iter()
            .find(|hit| {
                hit.target.task_id == "t-0" && hit.target.option_id.as_deref() == Some("small")
            })
            .expect("focused offscreen option must be revealed");
        assert_eq!(
            term.backend().buffer()[(focused.x, focused.y)].bg,
            ui.palette.gold
        );
        assert!(ui
            .term_links
            .focus_label()
            .unwrap()
            .contains("回复对象：调度改造·计划确认"));
    }

    #[test]
    fn replaced_link_cannot_submit_or_open_an_explanation_even_before_redraw() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        let old = ui.term_links.focusable();
        let mut question = sample_question();
        question.version = "v2".into();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", question)]);
        let (tx, mut rx) = mpsc::channel(8);
        for target in old {
            assert!(activate(&mut ui, Some(&tx), target));
            assert_eq!(ui.toast, "问题已更新");
        }
        assert!(rx.try_recv().is_err());
        assert!(!drawer_open(&ui));
    }

    #[test]
    fn second_choice_does_not_resend_the_first_choice_with_a_wrong_echo() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        let targets = ui.term_links.focusable();
        let (tx, mut rx) = mpsc::channel(8);
        activate(&mut ui, Some(&tx), targets[0].clone());
        activate(&mut ui, Some(&tx), targets[1].clone());
        assert!(matches!(rx.try_recv(), Ok(ClientMsg::TaskAnswer { .. })));
        assert!(
            rx.try_recv().is_err(),
            "must not silently resend a different choice"
        );
        assert_eq!(ui.toast, "回答结果未知，请稍后再试");
    }

    #[test]
    fn drawer_links_support_keyboard_mouse_scroll_depth_and_modal_input() {
        let mut ui = sample();
        let mut question = sample_question();
        question.explanations[0].what = "很长的说明。".repeat(12);
        question.explanations[0]
            .related
            .push(crate::protocol::TaskReference {
                label: "风险详情".into(),
                target: TaskReferenceTarget::Explanation { id: "risk".into() },
            });
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", question)]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 40);
        let target = ui
            .term_links
            .focusable()
            .into_iter()
            .find(|target| target.kind == TermKind::Explain)
            .unwrap();
        activate(&mut ui, None, target);
        press(&mut ui, KeyCode::Char('x'));
        assert!(
            ui.input.is_empty(),
            "modal input must not edit the composer"
        );
        press(&mut ui, KeyCode::Tab);
        render(&mut ui, 40, 24);
        let (hit, _) = ui.term_links.drawer_hits[0];
        let (tx, mut rx) = mpsc::channel(8);
        assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
        assert_eq!(ui.term_links.drawer.len(), 2);
        assert_eq!(
            ui.term_links.drawer.last().unwrap().explanation.what,
            "src/hub/scheduler.rs"
        );
        assert!(
            rx.try_recv().is_err(),
            "reference preview must never submit a message"
        );
        press(&mut ui, KeyCode::Esc);
        press(&mut ui, KeyCode::Tab);
        render(&mut ui, 40, 24);
        press(&mut ui, KeyCode::Enter);
        assert_eq!(ui.term_links.drawer.len(), 2);
        assert_eq!(ui.term_links.drawer.last().unwrap().explanation.id, "risk");
        activate_reference(&mut ui, 0);
        assert_eq!(ui.term_links.drawer.len(), 2);
        assert!(ui.toast.contains("最多展开2层"));
        press(&mut ui, KeyCode::Esc);
        press(&mut ui, KeyCode::Esc);
        assert!(!drawer_open(&ui));
    }

    #[test]
    fn osc8_uri_carries_task_question_version_and_option() {
        let target = TermTarget {
            task_id: "t-1".into(),
            question_id: "q-1".into(),
            version: "v-9".into(),
            kind: TermKind::Option,
            option_id: Some("small".into()),
            explanation_id: None,
            task_title: "调度改造".into(),
            question_title: "计划确认".into(),
        };
        let uri = osc8_uri(&target);
        assert!(uri.contains("task=t-1"), "{uri}");
        assert!(uri.contains("question=q-1"), "{uri}");
        assert!(uri.contains("version=v-9"), "{uri}");
        assert!(uri.contains("option=small"), "{uri}");
        let wrapped = osc8_wrap(&uri, "拆分模块");
        assert!(wrapped.contains("拆分模块"));
        assert!(wrapped.contains("\u{1b}]8;;"));
    }

    #[test]
    fn pending_card_marks_options_not_costs_and_binds_reply() {
        let mut ui = sample();
        let question = sample_question();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", question)]);
        sync(&mut ui);
        assert_eq!(ui.term_links.pending_count(), 1);

        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("【调度改造·计划确认】要你选："), "{text}");
        assert!(text.contains("▸拆分模块"), "{text}");
        assert!(text.contains("（多花约10分钟）"), "{text}");
        assert!(text.contains("依据："), "{text}");
        assert!(text.contains("风险："), "{text}");

        let option_marks: Vec<_> = ui
            .term_links
            .marks
            .iter()
            .filter(|m| m.target.kind == TermKind::Option)
            .collect();
        assert_eq!(option_marks.len(), 2);
        for mark in &option_marks {
            assert_eq!(mark.target.task_id, "t-alpha");
            assert_eq!(mark.target.question_id, "q-sample");
            assert_eq!(mark.target.version, "v1");
            assert!(mark.osc8.contains("option="));
        }
        // 代价不是独立词条命中。
        assert!(ui
            .term_links
            .marks
            .iter()
            .all(|m| m.target.option_id.as_deref() != Some("多花约10分钟")));
    }

    #[test]
    fn clicking_option_sends_answer_with_binding_echo() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        publish_hits(&mut ui, 0, lines.len(), (0, 0));
        let hit = ui
            .term_links
            .hits
            .iter()
            .find(|h| h.target.option_id.as_deref() == Some("small"))
            .cloned()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(click(&mut ui, Some(&tx), hit.x, hit.y));
        let ClientMsg::TaskAnswer { answer, .. } = rx.try_recv().unwrap() else {
            panic!("expected TaskAnswer");
        };
        assert_eq!(answer.task_id, "t-alpha");
        assert_eq!(answer.question_id, "q-sample");
        assert_eq!(answer.version, "v1");
        assert_eq!(answer.choice.as_deref(), Some("small"));
        assert!(
            ui.toast.contains("回复对象：调度改造·计划确认"),
            "{}",
            ui.toast
        );
    }

    #[test]
    fn stale_link_only_toasts_and_opens_no_drawer() {
        let mut ui = sample();
        let mut question = sample_question();
        let mut task = sample_task("t-alpha", "alice", question.clone());
        task.confirmation.as_mut().unwrap().answer = Some(TaskAnswer {
            task_id: "t-alpha".into(),
            question_id: question.id.clone(),
            version: question.version.clone(),
            submission_id: "s1".into(),
            choice: Some("small".into()),
            text: String::new(),
        });
        // 先以未答同步一张活卡，再变成已答，旧卡应置灰。
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", question.clone())]);
        sync(&mut ui);
        question.version = "v2".into();
        let mut updated = sample_task("t-alpha", "alice", question);
        updated.confirmation.as_mut().unwrap().answer = None;
        // 换版本：旧 v1 置灰，新 v2 入列。
        ui.tasks.sync(vec![updated]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        publish_hits(&mut ui, 0, lines.len(), (0, 0));
        let stale = ui
            .term_links
            .hits
            .iter()
            .find(|h| h.target.version == "v1" && h.target.kind == TermKind::Stale)
            .cloned()
            .expect("stale hit");
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(click(&mut ui, Some(&tx), stale.x, stale.y));
        assert!(rx.try_recv().is_err(), "stale must not send");
        assert_eq!(ui.toast, "该问题已处理");
        assert!(!drawer_open(&ui));
    }

    #[test]
    fn explain_click_opens_drawer_without_sending() {
        let mut ui = sample();
        ui.tasks
            .sync(vec![sample_task("t-alpha", "alice", sample_question())]);
        sync(&mut ui);
        let mut lines = Vec::new();
        append_cards(&mut ui, &mut lines, 80);
        publish_hits(&mut ui, 0, lines.len(), (0, 0));
        let explain = ui
            .term_links
            .hits
            .iter()
            .find(|h| h.target.kind == TermKind::Explain)
            .cloned()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        assert!(click(&mut ui, Some(&tx), explain.x, explain.y));
        assert!(rx.try_recv().is_err());
        assert!(drawer_open(&ui));
        let backend = TestBackend::new(80, 24);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            super::super::frame::draw(f, &mut ui);
            draw_drawer(f, &mut ui);
        })
        .unwrap();
        let text = crate::client::tui::tests::frame_text(&term);
        assert!(text.contains("是什么："), "{text}");
        assert!(text.contains("为什么出现在这里："), "{text}");
        assert!(text.contains("选了会怎样、不选会怎样："), "{text}");
        assert!(text.contains("相关位置："), "{text}");
    }
}
