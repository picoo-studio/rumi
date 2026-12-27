//! rumi-styled TUI wired directly to `rig` + `rig-tools`.

mod clipboard;
mod detail;
mod detail_doc;
mod links;
mod markdown;
mod md_text;
mod paint;

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};
use rig_agent::agent::{Agent, MultiTurnStreamItem};
use rig_core::message::{
    DocumentSourceKind, Image, ImageMediaType, Message, Text, ToolCall, ToolResult, UserContent,
};
use rig_core::streaming::{Item, StreamEvent};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;
use detail::{PanelState, Target};
use markdown::wrap_lines;
use paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const WHEEL_STEP: usize = 3;
const INPUT_MAX_ROWS: usize = 6;
const FRAME_MIN: Duration = Duration::from_millis(16);

pub(super) const RUMI: &str = "rumi";

pub(super) fn is_rumi(name: &str) -> bool {
    name.eq_ignore_ascii_case(RUMI)
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

pub(super) fn lead_boundary(text: &str, at: usize) -> bool {
    at == 0 || !name_cont(text[..at].chars().next_back().unwrap_or(' '))
}

pub(super) fn trail_boundary(text: &str, end: usize) -> bool {
    end >= text.len() || !name_cont(text[end..].chars().next().unwrap_or(' '))
}

pub(super) fn token_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().unwrap_or(' ').is_whitespace()
}

#[derive(Clone, Debug)]
enum Entry {
    User {
        text: String,
        ts: String,
    },
    Assistant {
        text: String,
        ts: String,
    },
    Tool {
        name: String,
        hint: String,
        done: bool,
        is_err: bool,
    },
    System(String),
    Error(String),
}

enum AgentMsg {
    TextDelta(String),
    ToolStart(ToolCall),
    ToolDone(ToolResult),
    Retried,
    Finished {
        output: String,
        messages: Vec<Message>,
    },
    Failed(String),
    UpdateDone(Result<String, String>),
}

#[derive(Clone, Copy, Debug)]
enum BadgeKind {
    Tasks,
    Notes,
}

#[derive(Clone, Debug)]
struct StatusHit {
    x: u16,
    y: u16,
    w: u16,
    kind: BadgeKind,
}

struct UiState {
    palette: Palette,
    model_name: String,
    cwd: PathBuf,
    entries: Vec<Entry>,
    streaming: String,
    active_tool: Option<String>,
    history: Vec<Message>,
    input: String,
    cursor: usize,
    pending_images: Vec<(String, PathBuf)>, // (placeholder tag, png path)
    input_hist: Vec<String>,
    hist_idx: Option<usize>,
    scroll_from_bottom: usize,
    running: bool,
    active_task: Option<JoinHandle<()>>,
    panel: PanelState,
    status_hits: Vec<StatusHit>,
    toast: Option<(String, Instant)>,
    cached_counts: Option<((usize, usize, usize), Instant)>,
    want_update: bool,
    update_running: bool,
    should_quit: bool,
}

impl UiState {
    fn new(palette: Palette, model_name: String, cwd: PathBuf) -> Self {
        Self {
            palette,
            model_name,
            cwd,
            entries: Vec::new(),
            streaming: String::new(),
            active_tool: None,
            history: Vec::new(),
            input: String::new(),
            cursor: 0,
            pending_images: Vec::new(),
            input_hist: Vec::new(),
            hist_idx: None,
            scroll_from_bottom: 0,
            running: false,
            active_task: None,
            panel: PanelState::default(),
            status_hits: Vec::new(),
            toast: None,
            cached_counts: None,
            want_update: false,
            update_running: false,
            should_quit: false,
        }
    }

    fn footer_counts(&mut self) -> (usize, usize, usize) {
        const TTL: Duration = Duration::from_secs(2);
        if let Some((counts, fetched_at)) = self.cached_counts {
            if fetched_at.elapsed() < TTL {
                return counts;
            }
        }
        let (decision, active) = detail::task_counts(&self.cwd);
        let notes = detail::list_notes(&self.cwd).len();
        let counts = (decision, active, notes);
        self.cached_counts = Some((counts, Instant::now()));
        counts
    }

    fn note_named(&self, name: &str) -> Option<String> {
        detail::find_note(&self.cwd, name)
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(str::to_string))
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn active_toast(&mut self) -> Option<&str> {
        if let Some((_, until)) = &self.toast {
            if Instant::now() >= *until {
                self.toast = None;
                return None;
            }
        }
        self.toast.as_ref().map(|(s, _)| s.as_str())
    }

    fn cancel_active(&mut self) {
        if let Some(handle) = self.active_task.take() {
            handle.abort();
        }
        if self.running {
            self.running = false;
            self.active_tool = None;
            for entry in &mut self.entries {
                if let Entry::Tool { done, is_err, .. } = entry {
                    if !*done {
                        *done = true;
                        *is_err = true;
                    }
                }
            }
            if !self.streaming.trim().is_empty() {
                let partial = std::mem::take(&mut self.streaming);
                self.entries.push(Entry::Assistant {
                    text: partial,
                    ts: hhmmss_now(),
                });
            } else {
                self.streaming.clear();
            }
            self.entries.push(Entry::System("已停止本轮".to_string()));
        }
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.hist_idx = None;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.input.drain(idx..self.cursor);
            self.cursor = idx;
        }
    }

    fn delete_char(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    fn move_left(&mut self) {
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    fn move_right(&mut self) {
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn take_input(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.hist_idx = None;
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() && self.input_hist.last() != Some(&trimmed) {
            self.input_hist.push(trimmed.clone());
        }
        trimmed
    }

    fn hist_prev(&mut self) {
        if self.input_hist.is_empty() {
            return;
        }
        let next = match self.hist_idx {
            None => self.input_hist.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(next);
        self.input = self.input_hist[next].clone();
        self.cursor = self.input.len();
    }

    fn hist_next(&mut self) {
        match self.hist_idx {
            None => {}
            Some(i) if i + 1 < self.input_hist.len() => {
                self.hist_idx = Some(i + 1);
                self.input = self.input_hist[i + 1].clone();
                self.cursor = self.input.len();
            }
            Some(_) => {
                self.hist_idx = None;
                self.input.clear();
                self.cursor = 0;
            }
        }
    }
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
    }
}

pub async fn run(agent: Agent, model_name: String, cwd: PathBuf) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let _guard = TermGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let palette = crate::theme::load();
    let mut ui = UiState::new(palette, model_name, cwd);
    let mut events = EventStream::new();
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentMsg>();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut paste_poll = tokio::time::interval(Duration::from_millis(40));
    let mut cmd_v_was_down = false;
    let mut last_draw = Instant::now() - FRAME_MIN;
    let mut dirty = true;

    loop {
        if dirty && last_draw.elapsed() >= FRAME_MIN {
            terminal.draw(|frame| draw(frame, &mut ui))?;
            last_draw = Instant::now();
            dirty = false;
        }
        let flush_deadline = dirty.then(|| last_draw + FRAME_MIN);

        tokio::select! {
            maybe_ev = events.next() => {
                let Some(Ok(ev)) = maybe_ev else {
                    break;
                };
                match ev {
                    Event::Key(key) => {
                        handle_key(key, &mut ui, &agent, &tx);
                        if ui.want_update {
                            ui.want_update = false;
                            if ui.update_running {
                                ui.set_toast("更新仍在执行");
                            } else {
                                ui.update_running = true;
                                ui.set_toast("在编译");
                                let tx = tx.clone();
                                let cwd = ui.cwd.clone();
                                tokio::spawn(async move {
                                    let result = tokio::task::spawn_blocking(move || {
                                        crate::update::run_at(
                                            &cwd,
                                            crate::update::UpdateOptions { progress: false },
                                        )
                                    })
                                    .await
                                    .map_err(|e| format!("更新任务失败：{e}"))
                                    .and_then(|res| res);
                                    let _ = tx.send(AgentMsg::UpdateDone(result));
                                });
                            }
                        }
                        dirty = true;
                    }
                    Event::Mouse(mouse) => match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            if ui.panel.is_open() {
                                ui.panel.scroll = ui.panel.scroll.saturating_sub(WHEEL_STEP);
                            } else {
                                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(WHEEL_STEP);
                            }
                            dirty = true;
                        }
                        MouseEventKind::ScrollDown => {
                            if ui.panel.is_open() {
                                ui.panel.scroll = ui.panel.scroll.saturating_add(WHEEL_STEP);
                            } else {
                                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(WHEEL_STEP);
                            }
                            dirty = true;
                        }
                        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                            if let Some(hit) = ui.status_hits.iter().find(|h| {
                                mouse.row == h.y && mouse.column >= h.x && mouse.column < h.x + h.w
                            }) {
                                match hit.kind {
                                    BadgeKind::Tasks => ui.panel.open(Target::Tasks),
                                    BadgeKind::Notes => ui.panel.open(Target::Notes),
                                }
                                dirty = true;
                            }
                        }
                        _ => {}
                    },
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        if text.is_empty() {
                            paste_from_clipboard(&mut ui);
                        } else {
                            insert_text(&mut ui, &text);
                        }
                        dirty = true;
                    }
                    _ => {}
                }
            }
            maybe_msg = rx.recv() => {
                if let Some(msg) = maybe_msg {
                    apply_agent_msg(msg, &mut ui);
                    dirty = true;
                }
            }
            _ = async {
                if let Some(at) = flush_deadline {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if flush_deadline.is_some() => {
                // Deferred redraw so rapid keystrokes never drop the last character.
            }
            _ = tick.tick(), if ui.toast.is_some() => {
                // Drives toast expiry without flickering the active turn.
                dirty = true;
            }
            _ = paste_poll.tick(), if cfg!(target_os = "macos") && std::env::var_os("SSH_CONNECTION").is_none() => {
                let down = macos_cmd_down() && macos_v_key_down();
                if down && !cmd_v_was_down && !clipboard::has_text() {
                    paste_from_clipboard(&mut ui);
                    dirty = true;
                }
                cmd_v_was_down = down;
            }
        }

        if ui.should_quit {
            ui.cancel_active();
            break;
        }
    }

    Ok(())
}

fn handle_key(key: KeyEvent, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Panel navigation when input is empty
    if ui.panel.is_open() && ui.input.is_empty() {
        match key.code {
            KeyCode::Esc => {
                ui.panel.close();
                return;
            }
            KeyCode::Left => {
                if matches!(ui.panel.target, Target::Note(_)) {
                    ui.panel.target = Target::Notes;
                    ui.panel.scroll = 0;
                    return;
                }
            }
            KeyCode::Up if matches!(ui.panel.target, Target::Notes) => {
                ui.panel.selected = ui.panel.selected.saturating_sub(1);
                return;
            }
            KeyCode::Down if matches!(ui.panel.target, Target::Notes) => {
                let n = detail::list_notes(&ui.cwd).len();
                if n > 0 {
                    ui.panel.selected = (ui.panel.selected + 1).min(n - 1);
                }
                return;
            }
            KeyCode::Enter if matches!(ui.panel.target, Target::Notes) => {
                let notes = detail::list_notes(&ui.cwd);
                if let Some(path) = notes.get(ui.panel.selected).cloned() {
                    ui.panel.target = Target::Note(path);
                    ui.panel.scroll = 0;
                }
                return;
            }
            KeyCode::PageUp => {
                ui.panel.scroll = ui.panel.scroll.saturating_sub(10);
                return;
            }
            KeyCode::PageDown => {
                ui.panel.scroll = ui.panel.scroll.saturating_add(10);
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('c') if ctrl => {
            if ui.running {
                ui.cancel_active();
            } else {
                ui.should_quit = true;
            }
        }
        KeyCode::Char('d') if ctrl && ui.input.is_empty() && !ui.running => {
            ui.should_quit = true;
        }
        KeyCode::Esc => {
            if ui.panel.is_open() {
                ui.panel.close();
            } else if ui.running {
                ui.cancel_active();
            }
        }
        KeyCode::PageUp => {
            ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(10);
        }
        KeyCode::PageDown => {
            ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(10);
        }
        KeyCode::Enter if shift || alt => {
            ui.insert_char('\n');
        }
        KeyCode::Char('j') if ctrl => {
            ui.insert_char('\n');
        }
        KeyCode::Char('v') if ctrl || alt => {
            paste_from_clipboard(ui);
        }
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::SUPER) => {
            paste_from_clipboard(ui);
        }
        KeyCode::Enter => {
            if ui.running {
                return;
            }
            let text = ui.take_input();
            if text.is_empty() {
                return;
            }
            if handle_command(&text, ui) {
                return;
            }
            spawn_turn(text, ui, agent, tx);
        }
        KeyCode::Backspace => ui.backspace(),
        KeyCode::Delete => ui.delete_char(),
        KeyCode::Left => ui.move_left(),
        KeyCode::Right => ui.move_right(),
        KeyCode::Home => ui.cursor = 0,
        KeyCode::End => ui.cursor = ui.input.len(),
        KeyCode::Up => {
            if !ui.input.contains('\n') {
                ui.hist_prev();
            }
        }
        KeyCode::Down => {
            if !ui.input.contains('\n') {
                ui.hist_next();
            }
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            ui.insert_char(c);
        }
        _ => {}
    }
}

fn insert_text(ui: &mut UiState, text: &str) {
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        ui.insert_char(ch);
    }
}

fn paste_from_clipboard(ui: &mut UiState) {
    let data_dir = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".rumi"))
        .unwrap_or_else(|| ui.cwd.clone());
    let clip_dir = clipboard::dir(&data_dir);
    match clipboard::read() {
        Ok(clipboard::Content::Text(text)) => insert_text(ui, &text),
        Ok(clipboard::Content::Png(png)) => match clipboard::save(&clip_dir, &png) {
            Ok(path) => {
                let fname = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("clipboard.png")
                    .to_string();
                let tag = format!("[图片 {fname}]");
                insert_text(ui, &format!("{tag} "));
                ui.pending_images.push((tag, path));
                ui.set_toast(format!("已粘贴图片：{fname}"));
            }
            Err(err) => ui.set_toast(err),
        },
        Err(err) => ui.set_toast(err),
    }
}

fn macos_cmd_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        let flags = unsafe { CGEventSourceFlagsState(0) | CGEventSourceFlagsState(1) };
        return flags & (1 << 20) != 0;
    }
    #[allow(unreachable_code)]
    false
}

fn macos_v_key_down() -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventSourceKeyState(state: i32, key: u16) -> u8;
        }
        return unsafe { CGEventSourceKeyState(0, 9) != 0 || CGEventSourceKeyState(1, 9) != 0 };
    }
    #[allow(unreachable_code)]
    false
}

fn handle_command(text: &str, ui: &mut UiState) -> bool {
    let mut parts = text.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    match cmd {
        "/exit" | "/quit" | "exit" | "quit" => {
            ui.should_quit = true;
            true
        }
        "/clear" => {
            ui.entries.clear();
            ui.streaming.clear();
            ui.history.clear();
            ui.scroll_from_bottom = 0;
            ui.set_toast("已清空对话");
            true
        }
        "/tasks" | "/t" => {
            ui.panel.open(Target::Tasks);
            true
        }
        "/notes" | "/n" => {
            if arg.is_empty() {
                ui.panel.open(Target::Notes);
            } else if let Some(path) = detail::find_note(&ui.cwd, arg) {
                ui.panel.target = Target::Note(path);
                ui.panel.scroll = 0;
            } else {
                ui.set_toast(format!("未找到笔记：{arg}"));
            }
            true
        }
        "/note" => {
            if let Some(path) = detail::find_note(&ui.cwd, arg) {
                ui.panel.target = Target::Note(path);
                ui.panel.scroll = 0;
            } else if arg.is_empty() {
                ui.panel.open(Target::Notes);
            } else {
                ui.set_toast(format!("未找到笔记：{arg}"));
            }
            true
        }
        "/update" => {
            ui.want_update = true;
            true
        }
        "/help" | "/?" => {
            ui.entries.push(Entry::System(
                "/tasks 任务面板 · /notes 笔记面板 · /note <名> 打开笔记 · /update 更新并编译 · /clear 清空 · /exit 退出"
                    .to_string(),
            ));
            true
        }
        _ if cmd.starts_with('/') => {
            ui.set_toast(format!("未知命令：{cmd}（输入 /help 查看）"));
            true
        }
        _ => false,
    }
}

fn spawn_turn(
    prompt: String,
    ui: &mut UiState,
    agent: &Agent,
    tx: &mpsc::UnboundedSender<AgentMsg>,
) {
    let attached: Vec<PathBuf> = std::mem::take(&mut ui.pending_images)
        .into_iter()
        .filter(|(tag, _)| prompt.contains(tag.as_str()))
        .map(|(_, path)| path)
        .collect();
    ui.entries.push(Entry::User {
        text: prompt.clone(),
        ts: hhmmss_now(),
    });
    ui.streaming.clear();
    ui.active_tool = None;
    ui.scroll_from_bottom = 0;
    ui.running = true;

    let agent = agent.clone();
    let history = ui.history.clone();
    let tx = tx.clone();

    let handle = tokio::spawn(async move {
        let user_msg: Message = if attached.is_empty() {
            prompt.into()
        } else {
            let mut parts: Vec<UserContent> = vec![UserContent::Text(Text::new(prompt))];
            for path in attached {
                if let Ok(bytes) = std::fs::read(&path) {
                    parts.push(UserContent::Image(Image {
                        data: DocumentSourceKind::Raw(bytes),
                        media_type: Some(ImageMediaType::PNG),
                        ..Default::default()
                    }));
                }
            }
            Message::User { content: parts }
        };
        let mut stream = agent.prompt(user_msg).history(history).stream();
        let mut final_seen = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(Item::Event(StreamEvent::Text {
                    text,
                    ..
                }))) => {
                    let _ = tx.send(AgentMsg::TextDelta(text));
                }
                Ok(MultiTurnStreamItem::ToolExecutionStarted { tool_call }) => {
                    let _ = tx.send(AgentMsg::ToolStart(tool_call));
                }
                Ok(MultiTurnStreamItem::ToolResult { tool_result }) => {
                    let _ = tx.send(AgentMsg::ToolDone(tool_result));
                }
                Ok(MultiTurnStreamItem::ModelTurnRetried { .. }) => {
                    let _ = tx.send(AgentMsg::Retried);
                }
                Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                    final_seen = true;
                    let output = resp.output();
                    let _ = tx.send(AgentMsg::Finished {
                        output,
                        messages: resp.messages,
                    });
                }
                Ok(_) => {}
                Err(err) => {
                    let _ = tx.send(AgentMsg::Failed(err.to_string()));
                    return;
                }
            }
        }
        if !final_seen {
            let _ = tx.send(AgentMsg::Failed("stream ended without final response".to_string()));
        }
    });

    ui.active_task = Some(handle);
}

fn apply_agent_msg(msg: AgentMsg, ui: &mut UiState) {
    match msg {
        AgentMsg::TextDelta(delta) => {
            ui.streaming.push_str(&delta);
        }
        AgentMsg::ToolStart(call) => {
            if !ui.streaming.trim().is_empty() {
                let text = std::mem::take(&mut ui.streaming);
                ui.entries.push(Entry::Assistant {
                    text,
                    ts: hhmmss_now(),
                });
            } else {
                ui.streaming.clear();
            }
            let name = call.function.name.to_string();
            let hint = tool_arg_hint(&name, &call.function.arguments);
            ui.active_tool = Some(name.clone());
            ui.entries.push(Entry::Tool {
                name,
                hint,
                done: false,
                is_err: false,
            });
        }
        AgentMsg::ToolDone(result) => {
            let name = result.name.to_string();
            if ui.active_tool.as_deref() == Some(name.as_str()) {
                ui.active_tool = None;
            }
            if let Some(Entry::Tool { done, is_err, .. }) = ui.entries.iter_mut().rev().find(|e| {
                matches!(e, Entry::Tool { name: n, done: d, .. } if n == &name && !*d)
            }) {
                *done = true;
                *is_err = result.is_error;
            } else {
                ui.entries.push(Entry::Tool {
                    name,
                    hint: String::new(),
                    done: true,
                    is_err: result.is_error,
                });
            }
        }
        AgentMsg::Retried => {
            ui.streaming.clear();
            ui.active_tool = None;
        }
        AgentMsg::Finished {
            output,
            messages,
        } => {
            ui.running = false;
            ui.active_task = None;
            ui.active_tool = None;
            ui.streaming.clear();
            if !output.is_empty() {
                ui.entries.push(Entry::Assistant {
                    text: output,
                    ts: hhmmss_now(),
                });
            }
            ui.history.extend(messages);
        }
        AgentMsg::Failed(err) => {
            ui.running = false;
            ui.active_task = None;
            ui.active_tool = None;
            if !ui.streaming.trim().is_empty() {
                let partial = std::mem::take(&mut ui.streaming);
                ui.entries.push(Entry::Assistant {
                    text: partial,
                    ts: hhmmss_now(),
                });
            } else {
                ui.streaming.clear();
            }
            ui.entries.push(Entry::Error(err));
        }
        AgentMsg::UpdateDone(result) => {
            ui.update_running = false;
            match result {
                Ok(msg) => {
                    ui.set_toast(msg.clone());
                    ui.entries.push(Entry::System(msg));
                }
                Err(err) => {
                    ui.set_toast(err.clone());
                    ui.entries.push(Entry::Error(err));
                }
            }
        }
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        truncate_chars(path, 32)
    } else {
        truncate_chars(&format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]), 32)
    }
}

fn tool_arg_hint(
    name: &str,
    value: &rig_core::serde_json::Map<String, rig_core::serde_json::Value>,
) -> String {
    let get_str = |k: &str| value.get(k).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty());
    match name {
        "read" | "write" | "edit" | "delete" | "list" => {
            get_str("path").map(short_path).unwrap_or_default()
        }
        "search" => get_str("pattern")
            .map(|p| truncate_chars(p, 24))
            .unwrap_or_default(),
        "shell" => get_str("command")
            .map(|c| truncate_chars(c, 32))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn format_tool_group(
    group: &[(&str, &str, bool, bool)],
    palette: &Palette,
    inline_active: bool,
    trailing_status: Option<&str>,
) -> Line<'static> {
    let mut done_counts: Vec<(&str, usize, usize)> = Vec::new();
    let mut last_done_hint = "";
    let mut active_last: Option<(&str, &str)> = None;
    let mut active_count = 0usize;

    for &(name, hint, done, is_err) in group {
        if done {
            last_done_hint = hint;
            if let Some(slot) = done_counts.iter_mut().find(|(n, _, _)| *n == name) {
                slot.1 += 1;
                if is_err {
                    slot.2 += 1;
                }
            } else {
                done_counts.push((name, 1, usize::from(is_err)));
            }
        } else {
            active_count += 1;
            active_last = Some((name, hint));
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let total_done: usize = done_counts.iter().map(|(_, c, _)| *c).sum();

    if total_done > 0 {
        let any_err = done_counts.iter().any(|(_, _, e)| *e > 0);
        let glyph = if any_err { "✗ " } else { "· " };
        let color = if any_err { palette.err } else { palette.dim };
        spans.push(Span::styled(glyph, Style::default().fg(color)));

        if total_done == 1 && !inline_active && trailing_status.is_none() {
            let (name, _, errs) = done_counts[0];
            spans.push(Span::styled(
                name.to_string(),
                Style::default().fg(if errs > 0 { palette.err } else { palette.gold }),
            ));
            if !last_done_hint.is_empty() {
                spans.push(Span::styled(
                    format!(" {last_done_hint}"),
                    Style::default().fg(palette.dim),
                ));
            }
        } else {
            for (idx, (name, count, errs)) in done_counts.iter().enumerate() {
                if idx > 0 {
                    spans.push(Span::styled(" · ", Style::default().fg(palette.dim)));
                }
                let name_color = if *errs > 0 { palette.err } else { palette.dim };
                spans.push(Span::styled(
                    (*name).to_string(),
                    Style::default().fg(name_color),
                ));
                if *count > 1 {
                    spans.push(Span::styled(
                        format!("×{count}"),
                        Style::default().fg(palette.dim),
                    ));
                }
                if *errs > 0 {
                    spans.push(Span::styled(
                        format!("({errs}✗)"),
                        Style::default().fg(palette.err),
                    ));
                }
            }
        }
    }

    let status_label = if inline_active {
        active_last.map(|(name, hint)| {
            let label = if hint.is_empty() {
                format!("正在 {name}")
            } else {
                format!("正在 {name} {hint}")
            };
            if active_count > 1 {
                format!("{label} 等 {active_count} 项")
            } else {
                label
            }
        })
    } else {
        trailing_status.map(str::to_string)
    };

    if let Some(label) = status_label {
        if spans.is_empty() {
            spans.push(Span::styled("· ", Style::default().fg(palette.dim)));
        } else {
            spans.push(Span::styled(" · ", Style::default().fg(palette.dim)));
        }
        spans.push(Span::styled(label, Style::default().fg(palette.mist)));
    }

    Line::from(spans)
}

fn hhmmss_now() -> String {
    // Local clock formatting via libc localtime_r for crisp HH:MM:SS without extra crates.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let rem = secs.rem_euclid(86_400);
    // Use UTC+8 only when TZ unset? Better: call localtime_r safely on unix.
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
        }
        #[repr(C)]
        struct Tm {
            tm_sec: i32,
            tm_min: i32,
            tm_hour: i32,
            tm_mday: i32,
            tm_mon: i32,
            tm_year: i32,
            tm_wday: i32,
            tm_yday: i32,
            tm_isdst: i32,
            tm_gmtoff: i64,
            tm_zone: *const i8,
        }
        let mut tm = std::mem::zeroed::<Tm>();
        if !localtime_r(&secs, &mut tm).is_null() {
            return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
        }
    }
    format!(
        "{:02}:{:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn draw(frame: &mut Frame, ui: &mut UiState) {
    let area = frame.area();
    let composer = composer_lines(ui, area.width.saturating_sub(2) as usize);
    let input_h = composer.len().clamp(1, INPUT_MAX_ROWS) as u16;

    let chunks = Layout::vertical([
        Constraint::Min(3),        // chat + optional right detail panel
        Constraint::Length(1),     // top rule
        Constraint::Length(input_h), // composer
        Constraint::Length(1),     // bottom rule
        Constraint::Length(1),     // concise hint bar
    ])
    .split(area);

    let (left_w, detail_area) = if ui.panel.is_open() && chunks[0].width >= detail::MIN_TOTAL_WIDTH {
        let pw = detail::panel_width(chunks[0].width);
        let lw = chunks[0].width.saturating_sub(pw);
        (
            lw,
            Some(Rect {
                x: chunks[0].x.saturating_add(lw),
                y: chunks[0].y,
                width: pw,
                height: chunks[0].height,
            }),
        )
    } else {
        (chunks[0].width, None)
    };

    let chat_area = Rect {
        width: left_w,
        ..chunks[0]
    };
    draw_transcript(frame, chat_area, ui, detail_area.is_some());
    if let Some(da) = detail_area {
        detail::draw(frame, da, ui);
    }

    draw_rule(frame, chunks[1], ui.palette);
    draw_composer(frame, chunks[2], &composer);
    draw_rule(frame, chunks[3], ui.palette);
    draw_footer_hint(frame, chunks[4], ui);
}

fn draw_rule(frame: &mut Frame, area: Rect, palette: Palette) {
    let line = Line::styled(
        "─".repeat(area.width as usize),
        Style::default().fg(palette.rule),
    );
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, ui: &UiState, backdrop: bool) {
    if area.is_empty() {
        return;
    }
    let content_w = area.width.saturating_sub(SCROLLBAR_RESERVE) as usize;
    let mut lines = build_transcript_lines(ui, content_w.max(12));
    if backdrop {
        lines = lines
            .into_iter()
            .map(|line| {
                Line::from(
                    line.spans
                        .into_iter()
                        .map(|s| Span::styled(s.content, Style::default().fg(ui.palette.dim)))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
    }
    let total = lines.len();
    let view_h = area.height as usize;
    let max_scroll = total.saturating_sub(view_h);
    let from_bottom = ui.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(from_bottom);
    let visible: Vec<Line<'static>> = lines.into_iter().skip(top).take(view_h).collect();

    let text_area = Rect {
        width: area.width.saturating_sub(SCROLLBAR_RESERVE),
        ..area
    };
    frame.render_widget(Paragraph::new(visible), text_area);
    scrollbar_always(frame, area, total, top, &ui.palette);
}

fn build_transcript_lines(ui: &UiState, width: usize) -> Vec<Line<'static>> {
    let p = &ui.palette;
    let mut out: Vec<Line<'static>> = Vec::new();
    let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));

    if ui.entries.is_empty() && !ui.running {
        out.push(Line::default());
        out.push(Line::styled(
            format!("  rumi · {}", ui.model_name),
            Style::default().fg(p.dim),
        ));
        return out;
    }

    let mut inline_active_shown = false;
    let mut i = 0;
    while i < ui.entries.len() {
        match &ui.entries[i] {
            Entry::User { text, ts } => {
                // Right-aligned user message, matching rumi's chat bubble convention.
                out.push(
                    Line::from(Span::styled(ts.clone(), Style::default().fg(p.dim))).right_aligned(),
                );
                let wrapped = wrap_lines(
                    vec![Span::styled(text.clone(), Style::default().fg(p.self_corner))],
                    bubble_cap,
                    0,
                );
                for line in wrapped {
                    out.push(line.right_aligned());
                }
                out.push(Line::default());
                i += 1;
            }
            Entry::Assistant { text, ts } => {
                // Left-aligned `rumi  HH:MM:SS` header + indented Markdown body.
                out.push(Line::from(vec![
                    Span::styled(
                        "rumi".to_string(),
                        Style::default().fg(p.peer).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {ts}"), Style::default().fg(p.dim)),
                ]));
                out.extend(render_assistant_body(ui, text, width));
                out.push(Line::default());
                i += 1;
            }
            Entry::Tool { .. } => {
                let mut end = i;
                let mut group: Vec<(&str, &str, bool, bool)> = Vec::new();
                let mut has_active = false;
                while end < ui.entries.len() {
                    if let Entry::Tool {
                        name,
                        hint,
                        done,
                        is_err,
                    } = &ui.entries[end]
                    {
                        if !*done {
                            has_active = true;
                        }
                        group.push((name.as_str(), hint.as_str(), *done, *is_err));
                        end += 1;
                    } else {
                        break;
                    }
                }
                let is_tail = end == ui.entries.len();
                let show_tail_status = ui.running && is_tail && ui.streaming.is_empty();
                let inline_active = show_tail_status && has_active;
                let trailing_status = if show_tail_status && !has_active {
                    Some(match &ui.active_tool {
                        Some(tool) => format!("正在 {tool}"),
                        None => "正在思考中".to_string(),
                    })
                } else {
                    None
                };
                if show_tail_status {
                    inline_active_shown = true;
                }
                out.push(format_tool_group(
                    &group,
                    p,
                    inline_active,
                    trailing_status.as_deref(),
                ));
                i = end;
            }
            Entry::System(text) => {
                let spans = vec![Span::styled(text.clone(), Style::default().fg(p.dim))];
                out.extend(wrap_lines(spans, width, 2));
                out.push(Line::default());
                i += 1;
            }
            Entry::Error(text) => {
                let spans = vec![
                    Span::styled("✗ ".to_string(), Style::default().fg(p.err)),
                    Span::styled(text.clone(), Style::default().fg(p.err)),
                ];
                out.extend(wrap_lines(spans, width, 2));
                out.push(Line::default());
                i += 1;
            }
        }
    }

    if !ui.streaming.is_empty() {
        out.push(Line::from(Span::styled(
            "rumi".to_string(),
            Style::default().fg(p.peer).add_modifier(Modifier::BOLD),
        )));
        out.extend(render_assistant_body(ui, &ui.streaming, width));
    }

    // Static left-aligned status line following the chat conversation.
    if ui.running && !inline_active_shown {
        let label = match &ui.active_tool {
            Some(tool) => format!("正在 {tool}"),
            None => "正在思考中".to_string(),
        };
        out.push(Line::from(vec![
            Span::styled("· ", Style::default().fg(p.dim)),
            Span::styled(label, Style::default().fg(p.mist)),
        ]));
    }

    out
}

const BODY_INDENT: &str = "  ";
const BODY_INDENT_W: usize = 2;

fn render_assistant_body(ui: &UiState, text: &str, width: usize) -> Vec<Line<'static>> {
    let body_w = width.min(96).saturating_sub(BODY_INDENT_W).max(12);
    markdown::render(ui, text, body_w)
        .into_iter()
        .map(|line| {
            if line.spans.is_empty() {
                line
            } else {
                let mut spans = Vec::with_capacity(line.spans.len() + 1);
                spans.push(Span::raw(BODY_INDENT));
                spans.extend(line.spans);
                Line::from(spans)
            }
        })
        .collect()
}

fn composer_lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    // Matches `main:src/client/tui/composer.rs` block cursor, placeholder, and wrapping.
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        let hold = if ui.running { "生成中" } else { "说点什么" };
        return vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(hold.to_string(), Style::default().fg(ui.palette.dim)),
        ])];
    }

    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    let mut cursor_row = 0usize;
    let push_break = |rows: &mut Vec<Vec<Span<'static>>>, used: &mut usize| {
        if !rows.last().is_some_and(|r| r.is_empty()) {
            rows.push(Vec::new());
        }
        *used = 0;
    };

    for (idx, ch) in ui.input.char_indices() {
        if ch == '\n' {
            if idx == ui.cursor {
                cursor_row = rows.len() - 1;
                rows.last_mut()
                    .unwrap()
                    .push(Span::styled(" ", cursor_style));
            }
            rows.push(Vec::new());
            used = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        if idx == ui.cursor {
            cursor_row = rows.len() - 1;
        }
        let style = if idx == ui.cursor {
            cursor_style
        } else {
            Style::default()
        };
        rows.last_mut()
            .unwrap()
            .push(Span::styled(ch.to_string(), style));
        used += w;
    }
    if ui.cursor == ui.input.len() {
        if used + 1 > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        cursor_row = rows.len() - 1;
        rows.last_mut()
            .unwrap()
            .push(Span::styled(" ", cursor_style));
    }

    let total = rows.len();
    let show = INPUT_MAX_ROWS.max(1).min(total);
    let start = if total <= show {
        0
    } else {
        cursor_row
            .saturating_sub(show - 1)
            .min(total.saturating_sub(show))
    };
    rows
        .into_iter()
        .enumerate()
        .skip(start)
        .take(show)
        .map(|(i, row)| {
            let mut spans = Vec::new();
            if i == 0 {
                spans.push(Span::styled(PROMPT, Style::default().fg(ui.palette.accent)));
            } else if i == start && start > 0 {
                let mark = "↑";
                let gap = prompt_w.saturating_sub(UnicodeWidthStr::width(mark));
                spans.push(Span::styled(
                    format!("{mark}{}", " ".repeat(gap)),
                    Style::default().fg(ui.palette.dim),
                ));
            } else {
                spans.push(Span::raw(" ".repeat(prompt_w)));
            }
            spans.extend(row);
            Line::from(spans)
        })
        .collect()
}

fn draw_composer(frame: &mut Frame, area: Rect, rows: &[Line<'static>]) {
    let view_h = area.height as usize;
    let skip = rows.len().saturating_sub(view_h);
    let visible: Vec<Line<'static>> = rows.iter().skip(skip).cloned().collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn draw_footer_hint(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    ui.status_hits.clear();
    let p = ui.palette;
    let cols = area.width as usize;
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;
    let mut need_dot = false;

    let mut push_pair = |key: &str, desc: &str| {
        let w = UnicodeWidthStr::width(key) + 1 + UnicodeWidthStr::width(desc);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            return;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(p.dim)));
        }
        spans.push(Span::styled(key.to_string(), Style::default().fg(p.accent)));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(desc.to_string(), Style::default().fg(p.dim)));
        used += dot + w;
        need_dot = true;
    };

    if let Some(toast) = ui.active_toast() {
        spans.push(Span::styled(toast.to_string(), Style::default().fg(p.dim)));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    push_pair("/", "命令");

    let (decision, active, notes_count) = ui.footer_counts();

    let mut push_badge = |text: String, style: Style, kind: BadgeKind| {
        let w = UnicodeWidthStr::width(text.as_str());
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            return;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(p.dim)));
        }
        let col = (used + dot) as u16;
        spans.push(Span::styled(text, style));
        ui.status_hits.push(StatusHit {
            x: area.x.saturating_add(col),
            y: area.y,
            w: w as u16,
            kind,
        });
        used += dot + w;
        need_dot = true;
    };

    if decision > 0 {
        push_badge(
            format!("等你决定 {decision}"),
            Style::default().fg(p.gold).add_modifier(Modifier::BOLD),
            BadgeKind::Tasks,
        );
    }
    if active > 0 {
        push_badge(
            format!("在办 {active}"),
            Style::default().fg(p.summary),
            BadgeKind::Tasks,
        );
    }
    if notes_count > 0 {
        push_badge(
            format!("笔记 {notes_count}"),
            Style::default().fg(p.dim),
            BadgeKind::Notes,
        );
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
