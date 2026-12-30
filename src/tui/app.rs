//! UI state, transcript render cache, keyboard handling, and slash commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rig_agent::agent::Agent;
use rig_core::message::{CallId, Message};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::theme::Palette;
use crate::turn::AgentMsg;

use super::agent::spawn_turn;
use super::clipboard;
use super::detail::PanelState;
use super::history;
use super::links::RenderLine;
use super::platform::hhmmss_now;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
    User { text: String, ts: String },
    Assistant { text: String, ts: String },
    Tool { #[serde(skip)] call_id: Option<CallId>, name: String, hint: String, done: bool, is_err: bool },
    System { text: String },
    /// 会话内的临时提示（原 toast）：进对话流、不落盘，重启即消失。
    Hint { text: String },
    Error { text: String },
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
/// 同一回合里 rumi 的多段回复（正文 → 工具调用 → 正文 …）合并成一组：
/// `grouped` 该段属于合并组（组内只有首段带 `rumi 时间`），`named` 该段保留 `rumi 时间` 标题。
pub(super) struct Group {
    pub(super) grouped: bool,
    pub(super) named: bool,
}

#[derive(Default)]
pub(super) struct TranscriptCache {
    width: usize,
    entries: Vec<Option<(Group, Vec<RenderLine>)>>,
    pub(super) stream_prefix_len: usize,
    pub(super) stream_prefix_grouped: bool,
    pub(super) stream_prefix_lines: Vec<RenderLine>,
}

impl TranscriptCache {
    pub(super) fn prepare(&mut self, width: usize) {
        if self.width != width { self.width = width; self.clear(); }
    }
    /// 分组标记变了（例：回合收尾后多出一段正文）就作废重算。
    pub(super) fn get(&self, idx: usize, group: Group) -> Option<&[RenderLine]> {
        let (cached, lines) = self.entries.get(idx)?.as_ref()?;
        (*cached == group).then_some(lines.as_slice())
    }
    pub(super) fn set(&mut self, idx: usize, group: Group, lines: Vec<RenderLine>) {
        if self.entries.len() <= idx { self.entries.resize(idx + 1, None); }
        self.entries[idx] = Some((group, lines));
    }
    pub(super) fn clear_stream(&mut self) { self.stream_prefix_len = 0; self.stream_prefix_grouped = false; self.stream_prefix_lines.clear(); }
    pub(super) fn clear(&mut self) { self.entries.clear(); self.clear_stream(); }
    /// 只作废某一条已渲染的行（条目内容原位改写时用，例：系统通知合并仅改 text 不改 Group）。
    pub(super) fn invalidate(&mut self, idx: usize) { if let Some(slot) = self.entries.get_mut(idx) { *slot = None; } }
}

/// 屏幕上可点击的链接；每次绘制按可见行重建。本地 .md 只对能解析到真实文件的目标记命中（死路径不可点）。
pub(super) struct LinkHit {
    pub(super) row: u16,
    pub(super) col: u16,
    pub(super) end: u16,
    pub(super) path: std::sync::Arc<str>,
    pub(super) base_dir: Option<PathBuf>,
}

pub(super) struct UiState {
    pub(super) palette: Palette,
    pub(super) model_name: String,
    pub(super) cwd: PathBuf,
    /// 底栏左侧要显示的目录：家目录前缀已经缩成 `~`（启动时算一次，不每帧拼）。
    pub(super) cwd_label: String,
    pub(super) entries: Vec<Entry>,
    pub(super) streaming: String,
    pub(super) active_tool: Option<String>,
    /// 当前正在跑的那个工具是什么时候开始的；仅用于在状态行上显示已跑秒数。
    pub(super) active_since: Option<Instant>,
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
    pub(super) select: super::select::State,
    pub(super) transcript_cache: TranscriptCache,
    pub(super) link_hits: Vec<LinkHit>,
    /// 回到最新按钮的命中区（row_lo, row_hi, col_lo, col_hi）；每帧重画时重建。
    pub(super) jump_hit: Option<(u16, u16, u16, u16)>,
    pub(super) screen_width: u16, pub(super) input_cursor: Option<(u16, u16)>,
    pub(super) steer: super::agent::SteerQueue, pub(super) last_ctrl_c: Option<Instant>,
    pub(super) want_update: bool, pub(super) update_running: bool, pub(super) want_restart: bool, pub(super) should_quit: bool, pub(super) want_compact: Option<String>, pub(super) compact_running: bool,
    /// 同来源系统通知的合并窗口：合并哪条 Entry、累计几条、上次时间（怕刷屏）。
    pub(super) notice_merge: Option<NoticeMerge>,
}

/// 同一 `from` 的系统通知在时间内就并成一条（原位改写那一行），不算新开一行。
pub(super) struct NoticeMerge { from: String, md: Option<String>, count: usize, idx: usize, at: Instant }

/// 合并窗口：同一来源 3 分钟内连续通知并成一条（dws 每 30s 一条时只原位刷这一行，不多出很多行）。
const NOTICE_MERGE_WINDOW: Duration = Duration::from_secs(180);

impl UiState {
    pub(super) fn new(palette: Palette, model_name: String, cwd: PathBuf) -> Self {
        Self {
            palette, model_name, cwd_label: crate::turn::redact_home(&cwd.to_string_lossy(), crate::turn::home_dir().as_deref()), cwd, entries: Vec::new(), streaming: String::new(),
            active_tool: None, active_since: None, history: Vec::new(), input: String::new(), cursor: 0,
            pending_images: Vec::new(), input_hist: Vec::new(), hist_idx: None,
            scroll_from_bottom: 0, running: false, active_task: None,
            panel: PanelState::default(), select: Default::default(),
            transcript_cache: TranscriptCache::default(), link_hits: Vec::new(), jump_hit: None, screen_width: 0, input_cursor: None,
            steer: Default::default(), last_ctrl_c: None, want_update: false, update_running: false, want_restart: false, should_quit: false, want_compact: None, compact_running: false,
            notice_merge: None,
        }
    }

    /// 临时提示：对话流里的一行（`Entry::Hint`），不落盘 → 重启后不存在。
    pub(super) fn push_hint(&mut self, msg: impl Into<String>) {
        self.entries.push(Entry::Hint { text: msg.into() });
        self.scroll_from_bottom = 0;
    }

    pub(super) fn push_notice(&mut self, msg: impl Into<String>) {
        self.entries.push(Entry::System { text: msg.into() });
        self.scroll_from_bottom = 0;
    }

    /// 执行器系统通知入列：同一 `from` 在窗口内连续到来→原位合并成一行（`合并 N 条｜…`）。
    pub(super) fn push_system_notice(&mut self, n: &crate::notify::Notice) {
        if let Some(m) = &mut self.notice_merge
            && m.from == n.from && m.at.elapsed() < NOTICE_MERGE_WINDOW && m.idx < self.entries.len()
        {
            m.count += 1;
            m.at = Instant::now();
            if n.md.is_some() { m.md = n.md.clone(); }
            let line = crate::notify::merged_line(&n.from, &n.text, m.md.as_deref(), m.count);
            if let Some(Entry::System { text }) = self.entries.get_mut(m.idx) { *text = line; }
            self.transcript_cache.invalidate(m.idx);
            self.scroll_from_bottom = 0;
            return;
        }
        self.push_notice(n.line());
        self.notice_merge = Some(NoticeMerge { from: n.from.clone(), md: n.md.clone(), count: 1, idx: self.entries.len() - 1, at: Instant::now() });
    }

    pub(super) fn push_error(&mut self, msg: impl Into<String>) {
        self.entries.push(Entry::Error { text: msg.into() });
        self.scroll_from_bottom = 0;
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
            self.push_error(err);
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
        self.steer.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if !self.running { return; }
        self.running = false;
        self.active_tool = None;
        self.active_since = None;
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
            KeyCode::PageUp => { ui.panel.scroll = ui.panel.scroll.saturating_sub(10); return; }
            KeyCode::PageDown => { ui.panel.scroll = ui.panel.scroll.saturating_add(10); return; }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('c') if ctrl => if ui.running { ui.cancel_active(); } else if ui.last_ctrl_c.is_some_and(|t| t.elapsed() <= Duration::from_secs(2)) { ui.should_quit = true; } else { ui.last_ctrl_c = Some(Instant::now()); ui.push_hint("再按一次 Ctrl+C 退出"); },
        KeyCode::Char('d') if ctrl && ui.input.is_empty() && !ui.running => ui.should_quit = true,
        KeyCode::Esc => { ui.select.clear(); if ui.panel.is_open() { ui.panel.close(); } else if ui.running { ui.cancel_active(); } }
        KeyCode::PageUp => ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(10),
        KeyCode::PageDown => ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(10),
        KeyCode::Enter if shift || alt => ui.insert_char('\n'),
        KeyCode::Char('j') if ctrl => ui.insert_char('\n'),
        KeyCode::Char('v') if ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER) => paste_from_clipboard(ui),
        KeyCode::Char('y') if ctrl => copy_to_clipboard("", ui),
        KeyCode::Enter => {
            let text = ui.take_input();
            if text.is_empty() || (!ui.running && handle_command(&text, ui)) { return; }
            if ui.running {
                ui.entries.push(Entry::User { text: text.clone(), ts: hhmmss_now() });
                ui.steer.lock().unwrap_or_else(|e| e.into_inner()).push(text);
                ui.push_hint("已插话（下一轮生效）");
                return;
            }
            spawn_turn(text, ui, agent, tx);
        }
        KeyCode::Backspace => ui.backspace(),
        KeyCode::Delete => ui.delete_char(),
        KeyCode::Left => ui.move_left(),
        KeyCode::Right => ui.move_right(),
        KeyCode::Home => ui.cursor = 0,
        KeyCode::End if ctrl || ui.input.is_empty() => ui.scroll_from_bottom = 0,
        KeyCode::End => ui.cursor = ui.input.len(),
        KeyCode::Up if !ui.input.contains('\n') => ui.hist_prev(),
        KeyCode::Down if !ui.input.contains('\n') => ui.hist_next(),
        KeyCode::Char(c) if !ctrl && !alt => {
            ui.insert_char(c);
            if matches!(c, 'M' | 'm') { strip_sgr_mouse_tail(&mut ui.input, &mut ui.cursor); }
        }
        _ => {}
    }
}

pub(super) fn insert_text(ui: &mut UiState, text: &str) {
    for ch in text.chars().filter(|&c| c != '\r') { ui.insert_char(ch); }
}

pub(super) fn paste_from_clipboard(ui: &mut UiState) {
    let data_dir = crate::data_dir().unwrap_or_else(|| ui.cwd.clone());
    match clipboard::read() {
        Ok(clipboard::Content::Text(text)) => insert_text(ui, &text),
        Ok(clipboard::Content::Png(png)) => match clipboard::save(&clipboard::dir(&data_dir), &png) {
            Ok(path) => {
                let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("clipboard.png").to_string();
                let tag = format!("[图片 {fname}]");
                if ui.input.contains(&tag) { ui.push_hint(format!("图片已在输入框：{fname}")); return; }
                insert_text(ui, &format!("{tag} "));
                ui.pending_images.push((tag, path));
                ui.push_hint(format!("已粘贴图片：{fname}"));
            }
            Err(err) => ui.push_error(err),
        },
        Err(err) => ui.push_error(err),
    }
}

fn copy_to_clipboard(arg: &str, ui: &mut UiState) {
    let text = history::copy_text(arg, &ui.entries);
    if text.trim().is_empty() { ui.push_notice("没有可复制的内容"); return; }
    match clipboard::write(&text) { Ok(()) => ui.push_hint(format!("已复制 {} 字", text.chars().count())), Err(err) => ui.push_error(err) }
}

fn handle_command(text: &str, ui: &mut UiState) -> bool {
    let cmd = text.split_whitespace().next().unwrap_or("");
    match cmd {
        "/clear" => {
            ui.entries.clear(); ui.transcript_cache.clear(); ui.streaming.clear();
            ui.history.clear(); ui.scroll_from_bottom = 0;
            match history::archive(&ui.cwd) {
                Some(path) => ui.push_hint(format!("已清空对话（旧历史已归档：{}）", path.file_name().and_then(|n| n.to_str()).unwrap_or("archive"))),
                None => ui.push_hint("已清空对话"),
            }
        }
        "/copy" => copy_to_clipboard(text.trim().strip_prefix("/copy").unwrap_or("").trim(), ui),
        "/lesson" => {
            let note = text.trim_start().strip_prefix("/lesson").unwrap_or("").trim();
            let Some(dir) = crate::data_dir() else { ui.push_error("找不到 HOME 目录"); return true; };
            let path = dir.join("lessons.md");
            if note.is_empty() { ui.push_notice(format!("用法：/lesson <一句经验>（文件：{}）", path.display())); return true; }
            let _ = std::fs::create_dir_all(&dir);
            let res = std::fs::OpenOptions::new().create(true).append(true).open(&path)
                .and_then(|mut f| std::io::Write::write_all(&mut f, format!("- {note}\n").as_bytes()));
            match res {
                Ok(()) => ui.push_notice("已记入 lessons.md（/restart 生效）"),
                Err(e) => ui.push_error(format!("写入失败：{e}")),
            }
        }
        "/session" => ui.push_notice(format!("Rumi 会话：{}（在线时可用 rumi send --session 投递）", history::session_key(&ui.cwd))),
        "/compact" => ui.want_compact = Some(text.trim().trim_start_matches("/compact").trim().to_string()),
        "/update" => ui.want_update = true,
        "/restart" => { ui.want_restart = true; ui.should_quit = true; }
        "/help" | "/?" => {
            ui.entries.push(Entry::Assistant { text: help_from_readme(), ts: hhmmss_now() });
            ui.scroll_from_bottom = 0;
        }
        _ if cmd.starts_with('/') => ui.push_notice(format!("未知命令：{cmd}（输入 /help 查看）")),
        _ => return false,
    }
    true
}

fn help_from_readme() -> String {
    let md = include_str!("../../README.md");
    let rest = md.split_once("## 用法速览").map(|(_, tail)| tail).unwrap_or(md);
    let body = rest.split("\n## ").next().unwrap_or(rest).trim();
    format!("**用法速览**（摘自 `README.md`）\n\n{body}")
}

fn strip_sgr_mouse_tail(input: &mut String, cursor: &mut usize) {
    let head = &input[..*cursor];
    let Some(start) = head.rfind("[<") else { return };
    let body = &head[start + 2..head.len() - 1];
    let parts: Vec<&str> = body.split(';').collect();
    if parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        input.drain(start..*cursor);
        *cursor = start;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_hint_adds_a_transient_transcript_line() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.scroll_from_bottom = 7;
        ui.push_hint("已复制 3 字");
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text == "已复制 3 字"), "提示进对话流");
        assert_eq!(ui.scroll_from_bottom, 0, "提示要滚回最新");
    }

    #[test]
    fn help_extracts_readme_usage_section() {
        let help = help_from_readme();
        assert!(help.contains("/restart"));
        assert!(help.contains("/lesson"));
        assert!(!help.contains("cargo run"));
    }

    #[test]
    fn system_notices_merge_same_from_and_split_others() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        let n = |from: &str, text: &str| crate::notify::Notice { from: from.into(), text: text.into(), md: Some("~/.rumi/notes/a.md".into()) };
        let sys = |ui: &UiState| -> Vec<String> {
            ui.entries.iter().filter_map(|e| match e { Entry::System { text } => Some(text.clone()), _ => None }).collect()
        };
        ui.push_system_notice(&n("dws", "钉钉新消息 1 条｜第一条"));
        ui.transcript_cache.set(0, Group::default(), Vec::new());
        ui.push_system_notice(&n("dws", "钉钉新消息 1 条｜第二条"));
        assert!(ui.transcript_cache.get(0, Group::default()).is_none(), "原位改写要作废该行渲染缓存，否则屏幕还是旧文案");
        let s = sys(&ui);
        assert_eq!(s.len(), 1, "同一来源应原位合并成一行：{s:?}");
        assert!(s[0].starts_with("通知｜dws｜合并 2 条｜钉钉新消息 1 条｜第二条"), "{s:?}");
        assert!(s[0].ends_with("详情 ~/.rumi/notes/a.md"), "{s:?}");
        ui.push_system_notice(&n("watch", "另一来源"));
        assert_eq!(sys(&ui).len(), 2, "不同来源不能串到同一行");
        // 普通 push_notice（非通知队列）不参与合并。
        ui.push_notice("普通提示");
        assert_eq!(sys(&ui).len(), 3);
    }

    #[test]
    fn strips_leaked_sgr_mouse_sequence() {
        let mut s = "hi [<64;136;40M".to_string();
        let mut cur = s.len();
        strip_sgr_mouse_tail(&mut s, &mut cur);
        assert_eq!(s, "hi ");
        assert_eq!(cur, 3);
        let mut normal = "hello [world]m".to_string();
        let mut nc = normal.len();
        strip_sgr_mouse_tail(&mut normal, &mut nc);
        assert_eq!(normal, "hello [world]m");
    }
}
