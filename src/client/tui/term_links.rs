//! 终端词条第一阶段：聊天正文里的选项/说明/异常链接、回复绑定、说明抽屉。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::protocol::{ClientMsg, TaskExplanation, TaskExplanationKind, TaskQuestion};
#[cfg(test)]
use crate::protocol::{Task, TaskAnswer, TaskOption};

use super::paint::{fit, span_width};
use super::UiState;

const FULLWIDTH_OPEN: char = '（';
const FULLWIDTH_CLOSE: char = '）';
const OPTION_SEP: &str = "　";
const DRAWER_DEPTH: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TermKind {
    Option,
    Explain,
    Exception,
    Stale,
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
    #[allow(dead_code)]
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
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct DrawerPage {
    task_id: String,
    question_id: String,
    version: String,
    explanation: TaskExplanation,
}

#[derive(Default)]
pub(super) struct State {
    cards: Vec<TermCard>,
    /// 本帧可点词条（transcript 坐标，draw 时换成屏幕坐标）。
    marks: Vec<TermMark>,
    pub(super) hits: Vec<TermHit>,
    /// 当前待决可点词条的焦点下标（相对 focusable()）。
    focus: Option<usize>,
    drawer: Vec<DrawerPage>,
}

impl State {
    pub(super) fn pending_count(&self) -> usize {
        self.cards.iter().filter(|c| !c.stale).count()
    }

    pub(super) fn focus_label(&self) -> Option<String> {
        let idx = self.focus?;
        let target = self.focusable().get(idx)?.clone();
        Some(format!(
            "回复对象：{}·{}",
            target.task_title, target.question_title
        ))
    }

    fn focusable(&self) -> Vec<TermTarget> {
        self.marks
            .iter()
            .filter(|m| m.target.kind != TermKind::Stale)
            .map(|m| m.target.clone())
            .collect()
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
        TermKind::Stale => "stale",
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

pub(super) fn osc8_wrap(uri: &str, text: &str) -> String {
    format!("\u{1b}]8;;{uri}\u{1b}\\{text}\u{1b}]8;;\u{1b}\\")
}

/// 从任务快照同步词条卡片：新问题入列，已答/换版旧卡置灰。
pub(super) fn sync(ui: &mut UiState) {
    let live: Vec<(String, String, String, String, TaskQuestion, bool)> = ui
        .tasks
        .records()
        .iter()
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
            ))
        })
        .collect();

    for card in &mut ui.term_links.cards {
        let still = live.iter().find(|(task_id, question_id, version, ..)| {
            task_id == &card.task_id && question_id == &card.question_id && version == &card.version
        });
        match still {
            Some((_, _, _, _, question, answered)) => {
                card.question = question.clone();
                if *answered {
                    card.stale = true;
                }
            }
            None => card.stale = true,
        }
    }

    for (task_id, question_id, version, task_title, question, answered) in live {
        let exists = ui.term_links.cards.iter().any(|card| {
            card.task_id == task_id && card.question_id == question_id && card.version == version
        });
        if !exists {
            ui.term_links.cards.push(TermCard {
                task_id,
                question_id,
                version,
                task_title,
                question,
                stale: answered,
            });
        }
    }

    if ui.term_links.pending_count() == 0 {
        ui.term_links.focus = None;
    }
}

pub(super) fn banner_line(ui: &UiState, cols: usize) -> Option<Line<'static>> {
    let n = ui.term_links.pending_count();
    if n == 0 && ui.term_links.focus_label().is_none() {
        return None;
    }
    let mut text = format!("当前待决：{n} 个");
    if let Some(focus) = ui.term_links.focus_label() {
        text.push_str(" · ");
        text.push_str(&focus);
    }
    Some(Line::from(Span::styled(
        fit(&text, cols),
        Style::default().fg(ui.palette.gold),
    )))
}

pub(super) fn append_cards(ui: &mut UiState, lines: &mut Vec<Line<'static>>, width: usize) {
    ui.term_links.clear_frame_marks();
    let cards = ui.term_links.cards.clone();
    for card in &cards {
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
}

fn paint_card(ui: &mut UiState, lines: &mut Vec<Line<'static>>, width: usize, card: &TermCard) {
    let stale = card.stale;
    let head = format!("【{}·{}】要你选：", card.task_title, card.question.title);
    lines.push(Line::from(Span::styled(
        fit(&head, width),
        if stale {
            Style::default().fg(ui.palette.dim)
        } else {
            Style::default().fg(ui.palette.mist)
        },
    )));

    let mut option_spans = Vec::new();
    for (i, option) in card.question.options.iter().enumerate() {
        if i > 0 {
            option_spans.push(Span::raw(OPTION_SEP.to_string()));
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
            kind: if stale {
                TermKind::Stale
            } else {
                TermKind::Option
            },
            option_id: Some(option.id.clone()),
            explanation_id: None,
            task_title: card.task_title.clone(),
            question_title: card.question.title.clone(),
        };
        let uri = osc8_uri(&target);
        let style = option_style(ui, stale, is_default);
        let col = span_width(&option_spans) as u16;
        option_spans.push(Span::styled(label.clone(), style));
        remember(
            ui,
            lines.len(),
            col,
            UnicodeWidthStr::width(label.as_str()) as u16,
            target,
            uri,
        );

        let cost = format!("{FULLWIDTH_OPEN}{}{FULLWIDTH_CLOSE}", option.cost);
        option_spans.push(Span::styled(cost, Style::default().fg(ui.palette.dim)));
    }
    lines.push(clip_line(option_spans, width));

    let mut meta_spans = Vec::new();
    let mut first = true;
    for explanation in &card.question.explanations {
        if !first {
            meta_spans.push(Span::raw(OPTION_SEP.to_string()));
        }
        first = false;
        let prefix = match explanation.kind {
            TaskExplanationKind::Explanation => "依据：",
            TaskExplanationKind::Exception => "风险：",
        };
        meta_spans.push(Span::styled(
            prefix.to_string(),
            Style::default().fg(ui.palette.dim),
        ));
        let kind = if stale {
            TermKind::Stale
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
        let uri = osc8_uri(&target);
        let col = span_width(&meta_spans) as u16;
        meta_spans.push(Span::styled(
            explanation.label.clone(),
            explain_style(ui, kind),
        ));
        remember(
            ui,
            lines.len(),
            col,
            UnicodeWidthStr::width(explanation.label.as_str()) as u16,
            target,
            uri,
        );
    }
    if !meta_spans.is_empty() {
        lines.push(clip_line(meta_spans, width));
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
        TermKind::Stale => Style::default().fg(ui.palette.dim),
        TermKind::Option => Style::default(),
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

fn clip_line(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut used = 0usize;
    let mut out = Vec::new();
    for span in spans {
        let w = UnicodeWidthStr::width(span.content.as_ref());
        if used >= width {
            break;
        }
        if used + w <= width {
            used += w;
            out.push(span);
            continue;
        }
        let remain = width.saturating_sub(used);
        let clipped = fit(span.content.as_ref(), remain);
        out.push(Span::styled(clipped, span.style));
        break;
    }
    Line::from(out)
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

pub(super) fn click(
    ui: &mut UiState,
    net: Option<&mpsc::Sender<ClientMsg>>,
    x: u16,
    y: u16,
) -> bool {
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
    match target.kind {
        TermKind::Stale => {
            ui.toast = "该问题已处理".into();
            true
        }
        TermKind::Explain | TermKind::Exception => {
            open_drawer(ui, &target);
            true
        }
        TermKind::Option => {
            let Some(option_id) = target.option_id.clone() else {
                return false;
            };
            // 焦点落到该词条，回显对象。
            if let Some(idx) = ui.term_links.focusable().iter().position(|t| t == &target) {
                ui.term_links.focus = Some(idx);
            }
            ui.toast = format!(
                "回复对象：{}·{} · 选项 {}",
                target.task_title, target.question_title, option_id
            );
            match submit_option(ui, net, &target, &option_id) {
                Ok(()) => true,
                Err(message) => {
                    ui.toast = message;
                    true
                }
            }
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
        return Err("任务不处于等待确认状态".into());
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
    match net {
        Some(net) if net.try_send(ClientMsg::TaskAnswer { answer }).is_ok() => {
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
    if ui.term_links.drawer.len() >= DRAWER_DEPTH {
        ui.term_links.drawer.pop();
    }
    // 同层替换：若栈顶同 id 则刷新，否则压入。
    if ui
        .term_links
        .drawer
        .last()
        .is_some_and(|page| page.explanation.id == explanation.id)
    {
        ui.term_links.drawer.pop();
    }
    ui.term_links.drawer.push(DrawerPage {
        task_id: target.task_id.clone(),
        question_id: target.question_id.clone(),
        version: target.version.clone(),
        explanation,
    });
}

pub(super) fn close_drawer_layer(ui: &mut UiState) -> bool {
    if ui.term_links.drawer.is_empty() {
        return false;
    }
    ui.term_links.drawer.pop();
    true
}

pub(super) fn drawer_open(ui: &UiState) -> bool {
    !ui.term_links.drawer.is_empty()
}

pub(super) fn draw_drawer(frame: &mut Frame, ui: &UiState) {
    let Some(page) = ui.term_links.drawer.last() else {
        return;
    };
    let area = frame.area();
    let height = (area.height / 3).max(6).min(area.height);
    let drawer = ratatui::layout::Rect {
        x: area.x,
        y: area.y.saturating_add(area.height.saturating_sub(height)),
        width: area.width,
        height,
    };
    let cols = drawer.width as usize;
    let mut rows = vec![
        Line::from(Span::styled(
            fit(&format!("说明 · {}", page.explanation.label), cols),
            Style::default()
                .fg(ui.palette.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            fit(&format!("是什么：{}", page.explanation.what), cols),
            Style::default().fg(ui.palette.mist),
        )),
        Line::from(Span::styled(
            fit(&format!("为什么出现在这里：{}", page.explanation.why), cols),
            Style::default().fg(ui.palette.mist),
        )),
        Line::from(Span::styled(
            fit(
                &format!("选了会怎样、不选会怎样：{}", page.explanation.impact),
                cols,
            ),
            Style::default().fg(ui.palette.mist),
        )),
        Line::from(Span::styled(
            fit("相关位置：", cols),
            Style::default().fg(ui.palette.dim),
        )),
    ];
    for related in &page.explanation.related {
        let detail = match &related.target {
            crate::protocol::TaskReferenceTarget::Explanation { id } => format!("说明:{id}"),
            crate::protocol::TaskReferenceTarget::File { path } => path.clone(),
            crate::protocol::TaskReferenceTarget::Command { command } => command.clone(),
            crate::protocol::TaskReferenceTarget::Message { job_id } => format!("消息:{job_id}"),
        };
        rows.push(Line::from(Span::styled(
            fit(&format!("· {}（{detail}）", related.label), cols),
            Style::default()
                .fg(ui.palette.mention)
                .add_modifier(Modifier::UNDERLINED),
        )));
    }
    rows.push(Line::from(Span::styled(
        fit("Esc 返回", cols),
        Style::default().fg(ui.palette.dim),
    )));
    frame.render_widget(
        Paragraph::new(rows).style(Style::default().bg(Color::Reset)),
        drawer,
    );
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
    if drawer_open(ui) {
        return match key.code {
            KeyCode::Esc => close_drawer_layer(ui),
            // 抽屉打开时吞掉 Enter/→，避免误触发发送。
            KeyCode::Enter | KeyCode::Right => true,
            _ => false,
        };
    }
    if ui.term_links.pending_count() == 0 {
        return false;
    }
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let term_nav = ui.term_links.focus.is_some() || ui.input.is_empty();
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
        KeyCode::Enter if ui.term_links.focus.is_some() => {
            let idx = ui.term_links.focus.unwrap();
            let Some(target) = ui.term_links.focusable().get(idx).cloned() else {
                return false;
            };
            activate(ui, net, target)
        }
        KeyCode::Right if ui.term_links.focus.is_some() => {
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
            open_drawer(ui, &explain);
            true
        }
        KeyCode::Esc if ui.term_links.focus.is_some() => {
            ui.term_links.focus = None;
            true
        }
        _ => false,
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
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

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
        let ClientMsg::TaskAnswer { answer } = rx.try_recv().unwrap() else {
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
        // 这里模拟旧卡残留 + 新问题。
        ui.tasks.sync(vec![updated]);
        // 手工保留旧版卡。
        ui.term_links.cards.insert(
            0,
            TermCard {
                task_id: "t-alpha".into(),
                question_id: "q-sample".into(),
                version: "v1".into(),
                task_title: "调度改造".into(),
                question: sample_question(),
                stale: true,
            },
        );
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
            draw_drawer(f, &ui);
        })
        .unwrap();
        let text = crate::client::tui::tests::frame_text(&term);
        assert!(text.contains("是什么："), "{text}");
        assert!(text.contains("为什么出现在这里："), "{text}");
        assert!(text.contains("选了会怎样、不选会怎样："), "{text}");
        assert!(text.contains("相关位置："), "{text}");
    }
}
