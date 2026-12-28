//! UI state, transcript render cache, keyboard handling, and slash commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use rig_agent::agent::Agent;
use rig_core::message::{CallId, Message};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::theme::Palette;

use super::agent::{AgentMsg, spawn_turn};
use super::clipboard;
use super::detail::{self, PanelState, Target};
use super::history;
use super::platform::hhmmss_now;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
    User { text: String, ts: String },
    Assistant { text: String, ts: String },
    Tool { #[serde(skip)] call_id: Option<CallId>, name: String, hint: String, done: bool, is_err: bool },
    System { text: String },
    Error { text: String },
}

#[derive(Clone, Copy, Debug)]
pub(super) enum BadgeKind { Tasks, Notes }

#[derive(Clone, Debug)]
pub(super) struct StatusHit { pub(super) x: u16, pub(super) y: u16, pub(super) w: u16, pub(super) kind: BadgeKind }

#[derive(Default)]
pub(super) struct TranscriptCache {
    width: usize,
    entries: Vec<Option<Vec<Line<'static>>>>,
    pub(super) stream_prefix_len: usize,
    pub(super) stream_prefix_lines: Vec<Line<'static>>,
}

impl TranscriptCache {
    pub(super) fn prepare(&mut self, width: usize) {
        if self.width != width { self.width = width; self.clear(); }
    }
    pub(super) fn get(&self, idx: usize) -> Option<&[Line<'static>]> { self.entries.get(idx).and_then(|slot| slot.as_deref()) }
    pub(super) fn set(&mut self, idx: usize, lines: Vec<Line<'static>>) {
        if self.entries.len() <= idx { self.entries.resize(idx + 1, None); }
        self.entries[idx] = Some(lines);
    }
    pub(super) fn clear_stream(&mut self) { self.stream_prefix_len = 0; self.stream_prefix_lines.clear(); }
    pub(super) fn clear(&mut self) { self.entries.clear(); self.clear_stream(); }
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
    pub(super) pending_images: Vec<(String, PathBuf)>,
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
            palette, model_name, cwd, entries: Vec::new(), streaming: String::new(),
            active_tool: None, history: Vec::new(), input: String::new(), cursor: 0,
            pending_images: Vec::new(), input_hist: Vec::new(), hist_idx: None,
            scroll_from_bottom: 0, running: false, active_task: None,
            panel: PanelState::default(), status_hits: Vec::new(), toast: None,
            cached_counts: None, transcript_cache: TranscriptCache::default(),
            want_update: false, update_running: false, should_quit: false,
        }
    }

    pub(super) fn footer_counts(&mut self) -> (usize, usize, usize) {
        if let Some((counts, fetched_at)) = self.cached_counts {
            if fetched_at.elapsed() < Duration::from_secs(2) { return counts; }
        }
        let (decision, active) = detail::task_counts(&self.cwd);
        let counts = (decision, active, detail::list_notes(&self.cwd).len());
        self.cached_counts = Some((counts, Instant::now()));
        counts
    }

    pub(super) fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    pub(super) fn active_toast(&mut self) -> Option<&str> {
        if self.toast.as_ref().is_some_and(|(_, until)| Instant::now() >= *until) {
            self.toast = None;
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

    pub(super) fn flush_streaming(&mut self) {
        if !self.streaming.trim().is_empty() {
            let text = std::mem::take(&mut self.streaming);
            self.entries.push(Entry::Assistant { text, ts: hhmmss_now() });
        } else {
            self.streaming.clear();
        }
    }

    pub(super) fn cancel_active(&mut self) {
        if let Some(handle) = self.active_task.take() { handle.abort(); }
        if !self.running { return; }
        self.running = false;
        self.active_tool = None;
        for entry in &mut self.entries {
            if let Entry::Tool { done, is_err, .. } = entry {
                if !*done { *done = true; *is_err = true; }
            }
        }
        self.flush_streaming();
        self.entries.push(Entry::System { text: "已停止本轮".to_string() });
        self.save_history();
    }

    pub(super) fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.hist_idx = None;
    }

    pub(super) fn backspace(&mut self) {
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.input.drain(idx..self.cursor);
            self.cursor = idx;
        }
    }

    pub(super) fn delete_char(&mut self) {
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub(super) fn move_left(&mut self) {
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() { self.cursor = idx; }
    }

    pub(super) fn move_right(&mut self) {
        if let Some((_, ch)) = self.input[self.cursor..].char_indices().next() { self.cursor += ch.len_utf8(); }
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
        if self.input_hist.is_empty() { return; }
        let next = self.hist_idx.map_or(self.input_hist.len() - 1, |i| i.saturating_sub(1));
        self.hist_idx = Some(next);
        self.input = self.input_hist[next].clone();
        self.cursor = self.input.len();
    }

    pub(super) fn hist_next(&mut self) {
        match self.hist_idx {
            Some(i) if i + 1 < self.input_hist.len() => {
                self.hist_idx = Some(i + 1);
                self.input = self.input_hist[i + 1].clone();
                self.cursor = self.input.len();
            }
            Some(_) => { self.hist_idx = None; self.input.clear(); self.cursor = 0; }
            None => {}
        }
    }
}

pub(super) fn handle_key(key: KeyEvent, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ui.panel.is_open() && ui.input.is_empty() {
        match key.code {
            KeyCode::Esc => { ui.panel.close(); return; }
            KeyCode::Left if matches!(ui.panel.target, Target::Note(_)) => { ui.panel.switch(Target::Notes); return; }
            KeyCode::Up if matches!(ui.panel.target, Target::Notes) => {
                ui.panel.selected = ui.panel.selected.saturating_sub(1); return;
            }
            KeyCode::Down if matches!(ui.panel.target, Target::Notes) => {
                let n = detail::list_notes(&ui.cwd).len();
                if n > 0 { ui.panel.selected = (ui.panel.selected + 1).min(n - 1); }
                return;
            }
            KeyCode::Enter if matches!(ui.panel.target, Target::Notes) => {
                if let Some(path) = detail::list_notes(&ui.cwd).get(ui.panel.selected).cloned() { ui.panel.switch(Target::Note(path)); }
                return;
            }
            KeyCode::PageUp => { ui.panel.scroll = ui.panel.scroll.saturating_sub(10); return; }
            KeyCode::PageDown => { ui.panel.scroll = ui.panel.scroll.saturating_add(10); return; }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('c') if ctrl => { if ui.running { ui.cancel_active(); } else { ui.should_quit = true; } }
        KeyCode::Char('d') if ctrl && ui.input.is_empty() && !ui.running => ui.should_quit = true,
        KeyCode::Esc => { if ui.panel.is_open() { ui.panel.close(); } else if ui.running { ui.cancel_active(); } }
        KeyCode::PageUp => ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(10),
        KeyCode::PageDown => ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(10),
        KeyCode::Enter if shift || alt => ui.insert_char('\n'),
        KeyCode::Char('j') if ctrl => ui.insert_char('\n'),
        KeyCode::Char('v') if ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER) => paste_from_clipboard(ui),
        KeyCode::Enter => {
            if ui.running { return; }
            let text = ui.take_input();
            if text.is_empty() || handle_command(&text, ui) { return; }
            spawn_turn(text, ui, agent, tx);
        }
        KeyCode::Backspace => ui.backspace(),
        KeyCode::Delete => ui.delete_char(),
        KeyCode::Left => ui.move_left(),
        KeyCode::Right => ui.move_right(),
        KeyCode::Home => ui.cursor = 0,
        KeyCode::End => ui.cursor = ui.input.len(),
        KeyCode::Up if !ui.input.contains('\n') => ui.hist_prev(),
        KeyCode::Down if !ui.input.contains('\n') => ui.hist_next(),
        KeyCode::Char(c) if !ctrl && !alt => ui.insert_char(c),
        _ => {}
    }
}

pub(super) fn insert_text(ui: &mut UiState, text: &str) {
    for ch in text.chars().filter(|&c| c != '\r') { ui.insert_char(ch); }
}

pub(super) fn paste_from_clipboard(ui: &mut UiState) {
    let data_dir = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rumi")).unwrap_or_else(|| ui.cwd.clone());
    match clipboard::read() {
        Ok(clipboard::Content::Text(text)) => insert_text(ui, &text),
        Ok(clipboard::Content::Png(png)) => match clipboard::save(&clipboard::dir(&data_dir), &png) {
            Ok(path) => {
                let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("clipboard.png").to_string();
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
        "/exit" | "/quit" | "exit" | "quit" => ui.should_quit = true,
        "/clear" => {
            ui.entries.clear(); ui.transcript_cache.clear(); ui.streaming.clear();
            ui.history.clear(); ui.scroll_from_bottom = 0; history::clear(&ui.cwd);
            ui.set_toast("已清空对话");
        }
        "/tasks" | "/t" => ui.panel.open(Target::Tasks),
        "/notes" | "/n" | "/note" => {
            if arg.is_empty() { ui.panel.open(Target::Notes); }
            else if let Some(path) = detail::find_note(&ui.cwd, arg) { ui.panel.switch(Target::Note(path)); }
            else { ui.set_toast(format!("未找到笔记：{arg}")); }
        }
        "/find" | "/f" => match ui.panel.find_next(arg) {
            Some(line) => ui.set_toast(format!("跳至第 {line} 行")),
            None if !ui.panel.is_open() => ui.set_toast("先打开面板再搜索"),
            None => ui.set_toast(format!("未找到：{arg}")),
        },
        "/update" => ui.want_update = true,
        "/help" | "/?" => ui.entries.push(Entry::System {
            text: "/tasks 任务 · /notes 笔记 · /note <名> 打开 · /find <词> 面板搜索 · /update 更新 · /clear 清空 · /exit 退出".into(),
        }),
        _ if cmd.starts_with('/') => ui.set_toast(format!("未知命令：{cmd}（输入 /help 查看）")),
        _ => return false,
    }
    true
}
