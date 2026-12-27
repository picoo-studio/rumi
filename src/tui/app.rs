//! UI state, transcript render cache, keyboard handling, and slash commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use rig_agent::agent::Agent;
use rig_core::message::{CallId, Message};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::theme::Palette;

use super::agent::{AgentMsg, spawn_turn};
use super::clipboard;
use super::detail::{self, PanelState, Target};
use super::history;
use super::platform::hhmmss_now;

#[derive(Clone, Debug)]
pub(super) enum Entry {
    User {
        text: String,
        ts: String,
    },
    Assistant {
        text: String,
        ts: String,
    },
    Tool {
        call_id: Option<CallId>,
        name: String,
        hint: String,
        done: bool,
        is_err: bool,
    },
    System(String),
    Error(String),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BadgeKind {
    Tasks,
    Notes,
}

#[derive(Clone, Debug)]
pub(super) struct StatusHit {
    pub(super) x: u16,
    pub(super) y: u16,
    pub(super) w: u16,
    pub(super) kind: BadgeKind,
}

/// Caches rendered lines for immutable history entries keyed by wrap width.
#[derive(Default)]
pub(super) struct TranscriptCache {
    width: usize,
    entries: Vec<Option<Vec<Line<'static>>>>,
}

impl TranscriptCache {
    pub(super) fn prepare(&mut self, width: usize) {
        if self.width != width {
            self.width = width;
            self.entries.clear();
        }
    }

    pub(super) fn get(&self, idx: usize) -> Option<&[Line<'static>]> {
        self.entries.get(idx).and_then(|slot| slot.as_deref())
    }

    pub(super) fn set(&mut self, idx: usize, lines: Vec<Line<'static>>) {
        if self.entries.len() <= idx {
            self.entries.resize(idx + 1, None);
        }
        self.entries[idx] = Some(lines);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

pub(super) struct UiState {
    pub(super) palette: Palette,
    pub(super) model_name: String,
    pub(super) cwd: PathBuf,
    pub(super) entries: Vec<Entry>,
    pub(super) streaming: String,
    pub(super) active_tool: Option<String>,
    pub(super) history: Vec<Message>,
    pub(super) input: String,
    pub(super) cursor: usize,
    pub(super) pending_images: Vec<(String, PathBuf)>, // (placeholder tag, png path)
    pub(super) input_hist: Vec<String>,
    pub(super) hist_idx: Option<usize>,
    pub(super) scroll_from_bottom: usize,
    pub(super) running: bool,
    pub(super) active_task: Option<JoinHandle<()>>,
    pub(super) panel: PanelState,
    pub(super) status_hits: Vec<StatusHit>,
    pub(super) toast: Option<(String, Instant)>,
    cached_counts: Option<((usize, usize, usize), Instant)>,
    pub(super) transcript_cache: TranscriptCache,
    pub(super) want_update: bool,
    pub(super) update_running: bool,
    pub(super) should_quit: bool,
}

impl UiState {
    pub(super) fn new(palette: Palette, model_name: String, cwd: PathBuf) -> Self {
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
            transcript_cache: TranscriptCache::default(),
            want_update: false,
            update_running: false,
            should_quit: false,
        }
    }

    pub(super) fn footer_counts(&mut self) -> (usize, usize, usize) {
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

    pub(super) fn note_named(&self, name: &str) -> Option<String> {
        detail::find_note(&self.cwd, name)
            .and_then(|p| p.file_stem().and_then(|s| s.to_str()).map(str::to_string))
    }

    pub(super) fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    pub(super) fn active_toast(&mut self) -> Option<&str> {
        if let Some((_, until)) = &self.toast {
            if Instant::now() >= *until {
                self.toast = None;
                return None;
            }
        }
        self.toast.as_ref().map(|(s, _)| s.as_str())
    }

    pub(super) fn load_history(&mut self) {
        let loaded = history::load(&self.cwd);
        self.entries = loaded.entries;
        self.history = loaded.messages;
        self.input_hist = loaded.input_hist;
        self.transcript_cache.clear();
    }

    pub(super) fn save_history(&mut self) {
        if let Err(err) = history::save(&self.cwd, &self.entries, &self.history, &self.input_hist) {
            self.set_toast(err);
        }
    }

    pub(super) fn cancel_active(&mut self) {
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
            self.save_history();
        }
    }

    pub(super) fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.hist_idx = None;
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.input.drain(idx..self.cursor);
            self.cursor = idx;
        }
    }

    pub(super) fn delete_char(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub(super) fn move_left(&mut self) {
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    pub(super) fn move_right(&mut self) {
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub(super) fn take_input(&mut self) -> String {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        self.hist_idx = None;
        let trimmed = text.trim().to_string();
        if !trimmed.is_empty() && self.input_hist.last() != Some(&trimmed) {
            self.input_hist.push(trimmed.clone());
        }
        trimmed
    }

    pub(super) fn hist_prev(&mut self) {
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

    pub(super) fn hist_next(&mut self) {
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

pub(super) fn handle_key(
    key: KeyEvent,
    ui: &mut UiState,
    agent: &Agent,
    tx: &mpsc::UnboundedSender<AgentMsg>,
) {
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

pub(super) fn insert_text(ui: &mut UiState, text: &str) {
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        ui.insert_char(ch);
    }
}

pub(super) fn paste_from_clipboard(ui: &mut UiState) {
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
            ui.transcript_cache.clear();
            ui.streaming.clear();
            ui.history.clear();
            ui.scroll_from_bottom = 0;
            history::clear(&ui.cwd);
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
