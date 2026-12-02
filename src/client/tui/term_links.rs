//! 终端词条第一阶段：聊天正文里的选项/说明/异常链接、回复绑定、说明抽屉。
//! 职责分段：链接解析/渲染、解释抽屉、外部打开与确认态。

use std::time::{Duration, Instant};
use std::{process::Command, process::Stdio};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::client::term_uri::{LinkKind, TermUri};
use rumi_core::protocol::{
    ClientMsg, TaskExplanation, TaskExplanationKind, TaskQuestion, TaskReferenceTarget,
};
#[cfg(test)]
use rumi_core::protocol::{Task, TaskOption};

use super::paint::fit;
use super::UiState;

const FULLWIDTH_OPEN: char = '（';
const FULLWIDTH_CLOSE: char = '）';
const OPTION_SEP: &str = "　";
const DRAWER_DEPTH: usize = 2;
const ACTIVE_QUESTIONS: usize = 2;
const CONFIRM_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
enum ExternalOpenMode {
    Default,
    Copy,
}

#[derive(Clone, Copy)]
struct ExternalLinkOps {
    copy_command: fn(&str) -> Result<(), String>,
    open_command_in_terminal: fn(&str) -> Result<(), String>,
}

const EXTERNAL_LINK_OPS: ExternalLinkOps = ExternalLinkOps {
    copy_command: copy_command_clipboard,
    open_command_in_terminal: open_command_new_terminal,
};

#[cfg(test)]
thread_local! {
    static TEST_EXTERNAL_LINK_OPS: std::cell::Cell<Option<ExternalLinkOps>> = const {
        std::cell::Cell::new(None)
    };
}

pub(super) fn is_external_url(open: &str) -> bool {
    let value = open.trim();
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with("ws://")
        || value.starts_with("wss://")
}

/// 笔记正文里的网址链接：交给系统默认浏览器打开，不拦在终端里。
pub(super) fn open_in_browser(url: &str) -> Result<(), String> {
    let value = url.trim();
    if value.is_empty() {
        return Err("链接为空".into());
    }
    if !is_external_url(value) {
        return Err(format!("不是可打开的地址：{value}"));
    }
    if value.chars().any(char::is_control) {
        return Err("链接含无效控制字符".into());
    }
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "cmd"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(program);
    if cfg!(target_os = "windows") {
        command.args(["/C", "start", ""]);
    }
    command
        .arg(value)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("打开浏览器失败：{error}"))
}

pub(super) fn open_task_external(ui: &mut UiState, open: &str) -> Result<(), String> {
    #[cfg(test)]
    if let Some(ops) = TEST_EXTERNAL_LINK_OPS.with(std::cell::Cell::get) {
        return open_task_external_with(ui, open, ExternalOpenMode::Default, &ops);
    }
    open_task_external_with(ui, open, ExternalOpenMode::Default, &EXTERNAL_LINK_OPS)
}

pub(super) fn copy_task_external(ui: &mut UiState, open: &str) -> Result<(), String> {
    #[cfg(test)]
    if let Some(ops) = TEST_EXTERNAL_LINK_OPS.with(std::cell::Cell::get) {
        return open_task_external_with(ui, open, ExternalOpenMode::Copy, &ops);
    }
    open_task_external_with(ui, open, ExternalOpenMode::Copy, &EXTERNAL_LINK_OPS)
}

fn open_task_external_with(
    ui: &mut UiState,
    open: &str,
    mode: ExternalOpenMode,
    ops: &ExternalLinkOps,
) -> Result<(), String> {
    let value = open.trim();
    if value.is_empty() {
        return Err("外部链接为空".into());
    }
    if is_external_url(value) {
        if value.chars().any(char::is_control) {
            return Err("外部链接含无效控制字符".into());
        }
        ui.toast = "由终端打开：Cmd/Ctrl+点击标签；捕获冲突可用 RUMI_NO_MOUSE=1 rumi".into();
        return Ok(());
    }
    match mode {
        ExternalOpenMode::Copy => {
            (ops.copy_command)(value)?;
            ui.toast = "已复制命令".into();
            Ok(())
        }
        ExternalOpenMode::Default => {
            (ops.open_command_in_terminal)(value)?;
            ui.toast = "已在新终端窗口打开".into();
            Ok(())
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn spawn_command(program: &str, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("启动 {program} 失败: {error}"))
}

fn copy_command_clipboard(command: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("无法打开剪贴板: {e}"))?;
    clipboard
        .set_text(command.to_string())
        .map_err(|e| format!("复制命令失败: {e}"))
}

#[cfg(target_os = "macos")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    let escaped = command.replace('\\', "\\\\").replace('\"', "\\\"");
    let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
    let args = [
        "-e",
        "tell application \"Terminal\" to activate",
        "-e",
        script.as_str(),
    ];
    // Wait for the Apple event result: spawning osascript alone hides permission failures.
    let output = Command::new("osascript")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("启动 osascript 失败: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "新终端打开失败: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    let candidates: &[(&str, &[&str])] = &[
        ("x-terminal-emulator", &["-e", "sh", "-lc", command]),
        ("gnome-terminal", &["--", "sh", "-lc", command]),
        ("konsole", &["-e", "sh", "-lc", command]),
        ("alacritty", &["-e", "sh", "-lc", command]),
    ];
    for (program, args) in candidates {
        if spawn_command(program, args).is_ok() {
            return Ok(());
        }
    }
    Err("未检测到可用终端".into())
}

#[cfg(target_os = "windows")]
fn open_command_new_terminal(command: &str) -> Result<(), String> {
    spawn_command("cmd", &["/C", "start", "cmd", "/K", command])
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn open_command_new_terminal(_: &str) -> Result<(), String> {
    Err("当前系统不支持新开终端".into())
}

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

pub(super) fn option_style(ui: &UiState, stale: bool, is_default: bool) -> Style {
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
    let external = super::tasks::screen_links(ui, area);
    let Some(source) = &ui.term_links.source else {
        return external;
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
    links.extend(external);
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
    let now = rumi_core::protocol::now_ms();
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
            rumi_core::protocol::TaskReferenceTarget::Explanation { id } => format!("说明:{id}"),
            rumi_core::protocol::TaskReferenceTarget::File { path } => path.clone(),
            rumi_core::protocol::TaskReferenceTarget::Command { command } => command.clone(),
            rumi_core::protocol::TaskReferenceTarget::Message { job_id } => {
                format!("消息:{job_id}")
            }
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
                related: vec![rumi_core::protocol::TaskReference {
                    label: "调度入口".into(),
                    target: rumi_core::protocol::TaskReferenceTarget::File {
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
                related: vec![rumi_core::protocol::TaskReference {
                    label: "失败位置".into(),
                    target: rumi_core::protocol::TaskReferenceTarget::File {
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
    task.confirmation = Some(rumi_core::protocol::TaskConfirmation {
        withdrawn: false,
        step: 1,
        question,
        answer: None,
    });
    task
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::client::tui::tests::sample;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::cell::RefCell;

    const SOURCE: &str = "0123456789abcdef0123456789abcdef";

    fn external_link(ui: &mut UiState, kind: &str, extra: &str) -> TermUri {
        ui.term_links.source = Some(SOURCE.into());
        TermUri::parse(&format!(
            "rumi://term/v1/{kind}?task=t-alpha&question=q-sample&version=v1&source={SOURCE}&{extra}"
        ).trim_end_matches('&')).unwrap()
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

    thread_local! {
        static EVENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn reset_events() {
        EVENTS.with_borrow_mut(Vec::clear);
    }

    fn take_events() -> Vec<String> {
        EVENTS.with_borrow_mut(std::mem::take)
    }

    fn mock_copy_command(command: &str) -> Result<(), String> {
        EVENTS.with_borrow_mut(|events| events.push(format!("copy:{command}")));
        Ok(())
    }

    fn mock_open_terminal(command: &str) -> Result<(), String> {
        EVENTS.with_borrow_mut(|events| events.push(format!("terminal:{command}")));
        Ok(())
    }

    fn mock_open_terminal_fail(command: &str) -> Result<(), String> {
        EVENTS.with_borrow_mut(|events| events.push(format!("terminal_fail:{command}")));
        Err("fictional terminal missing".into())
    }

    pub(in crate::client::tui) fn with_mock_external_ops(run: impl FnOnce()) -> Vec<String> {
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                TEST_EXTERNAL_LINK_OPS.with(|ops| ops.set(None));
            }
        }
        reset_events();
        TEST_EXTERNAL_LINK_OPS.with(|ops| {
            ops.set(Some(ExternalLinkOps {
                copy_command: mock_copy_command,
                open_command_in_terminal: mock_open_terminal,
            }));
        });
        let _restore = Restore;
        run();
        take_events()
    }

    #[test]
    fn external_url_never_spawns_or_copies() {
        let mut ui = sample();
        reset_events();
        let ops = ExternalLinkOps {
            copy_command: mock_copy_command,
            open_command_in_terminal: mock_open_terminal,
        };
        for mode in [ExternalOpenMode::Default, ExternalOpenMode::Copy] {
            open_task_external_with(&mut ui, "https://fictional.example/rumi/12", mode, &ops)
                .unwrap();
            assert!(take_events().is_empty());
            assert!(ui.toast.contains("由终端打开"));
            assert!(open_task_external_with(
                &mut ui,
                "https://fictional.example/\x1b]8;;",
                mode,
                &ops,
            )
            .is_err());
            assert!(take_events().is_empty());
        }
    }

    #[test]
    fn external_command_secondary_action_copies_command() {
        let mut ui = sample();
        reset_events();
        let ops = ExternalLinkOps {
            copy_command: mock_copy_command,
            open_command_in_terminal: mock_open_terminal,
        };
        open_task_external_with(
            &mut ui,
            "rumi aide show fictional-session --since 42",
            ExternalOpenMode::Copy,
            &ops,
        )
        .unwrap();
        assert_eq!(
            take_events(),
            vec!["copy:rumi aide show fictional-session --since 42".to_string()]
        );
        assert_eq!(ui.toast, "已复制命令");
    }

    #[test]
    fn external_command_open_failure_is_reported_without_copying() {
        let mut ui = sample();
        reset_events();
        let ops = ExternalLinkOps {
            copy_command: mock_copy_command,
            open_command_in_terminal: mock_open_terminal_fail,
        };
        let error = open_task_external_with(
            &mut ui,
            "llm --resume fictional-thread",
            ExternalOpenMode::Default,
            &ops,
        )
        .unwrap_err();
        assert_eq!(
            take_events(),
            vec!["terminal_fail:llm --resume fictional-thread".to_string()]
        );
        assert_eq!(error, "fictional terminal missing");
    }

    #[test]
    fn external_command_default_opens_new_terminal() {
        let mut ui = sample();
        reset_events();
        let ops = ExternalLinkOps {
            copy_command: mock_copy_command,
            open_command_in_terminal: mock_open_terminal,
        };
        open_task_external_with(
            &mut ui,
            "rumi task show fictional-job",
            ExternalOpenMode::Default,
            &ops,
        )
        .unwrap();
        assert_eq!(
            take_events(),
            vec!["terminal:rumi task show fictional-job".to_string()]
        );
        assert_eq!(ui.toast, "已在新终端窗口打开");
    }
}
