//! UI state, transcript render cache, keyboard handling, and slash commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rig_agent::agent::Agent;
use rig_core::message::{CallId, Message};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;
use crate::turn::AgentMsg;

use super::agent::spawn_turn;
use super::candidates::Candidate;
use super::clipboard;
use super::detail::PanelState;
use super::history;
use super::links::RenderLine;

/// 插话（运行中按回车）的提示文字：既是给用户看的回执，也是渲染时认「这一行是插话」的标记
/// （view 靠它把插话归入同一轮，不再重复带发言名）。
pub(super) const STEER_HINT: &str = "已插话（下一轮生效）";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
    User { text: String },
    Assistant { text: String },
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
    /// 这段是当前会话最新一条回复且不在生成中：里面的 `rumi-choice` 选项可点；其余情况选项失活。
    pub(super) choices_live: bool,
    /// 紧随这段回复之后的第一条用户消息在 `entries` 里的下标（用于给已选中的 `rumi-choice` 选项高亮）。
    pub(super) chosen_reply: Option<usize>,
    /// 活跃 `rumi-choice` 的当前高亮项下标（只有 `choices_live` 为 true 时有值，变化时缓存自动重绘）。
    pub(super) choice_sel: Option<usize>,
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
    /// 当前模型（展示用；`/model` 切换时与 `current` 一起改）。
    pub(super) model_name: String,
    /// 可选模型清单（网关 `/models`，启动时拿一次）＋ 当前模型共享槽（`ContextHook` 每轮读槽选模型）。
    pub(super) models: Vec<crate::models::ModelOption>,
    pub(super) current: crate::models::CurrentModel,
    pub(super) cwd: PathBuf,
    /// 底栏左侧要显示的目录：家目录前缀已经缩成 `~`（启动时算一次，不每帧拼）。
    pub(super) cwd_label: String,
    pub(super) entries: Vec<Entry>,
    pub(super) streaming: String,
    /// 本轮进行中的思考流临时缓冲（不落盘，只在状态行取最新一句摘要；ToolStart/Finished 清空）。
    pub(super) reasoning: String,
    pub(super) reasoning_summary: String,
    pub(super) reasoning_gen: u64,
    pub(super) reasoning_sent_len: usize,
    pub(super) reasoning_last_at: Option<Instant>,
    pub(super) reasoning_inflight: bool,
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
    /// 右侧面板占屏宽的百分比（`~/.rumi/config.json` 的 `panel_percent`，默认 75）；
    /// 1s 轮询里发现 config 改了就更新并重画（热加载，不用重启）。
    pub(super) panel_percent: u16,
    pub(super) select: super::select::State,
    pub(super) panel_select: super::select::State,
    pub(super) transcript_cache: TranscriptCache,
    pub(super) link_hits: Vec<LinkHit>,
    /// 回到最新按钮的命中区（row_lo, row_hi, col_lo, col_hi）；每帧重画时重建。
    pub(super) jump_hit: Option<(u16, u16, u16, u16)>,
    pub(super) screen_width: u16, pub(super) input_cursor: Option<(u16, u16)>,
    pub(super) steer: super::agent::SteerQueue, pub(super) last_ctrl_c: Option<Instant>,
    /// 模型调用统计（`turn::ContextHook` 每轮 outcome 里写）；底栏右端的上下文 token 从 `context_tokens` 读。
    pub(super) stats: crate::turn::StatsHandle,
    /// 底栏 token 数字的变化动画（新值到达时从当前显示值缓动过去）；
    /// `None`／到点后不占额外重绘。
    pub(super) token_anim: Option<TokenAnim>,
    pub(super) want_update: bool, pub(super) update_running: bool, pub(super) want_restart: bool, pub(super) should_quit: bool, pub(super) want_compact: Option<String>, pub(super) compact_running: bool,
    /// `/land <host>` 的参数：退出 TUI 后交给 `session::land`（只退界面，不另开机制）。
    pub(super) want_land: Option<Vec<String>>,
    /// 下一帧全量重写（不发 `ESC[2J`，只把两个缓冲区清空让 diff 变全量）：滚轮已经滚到头、
    /// 轮子没处去时用——终端可能不把那个滚轮交给本程序而是把自己的滚动视图往回滚
    /// （露出进 rumi 前的主屏内容，画面整体错位），只有整屏重写能把视图拉回底部。
    pub(super) want_repaint: bool,
    /// 上一帧算出的对话流可滚动上限（`max_scroll`）：滚轮在边界时用它判断“滚不动了”。
    pub(super) scroll_max: usize,
    /// 重排（窗口改尺寸）后要补一次清屏＋全量重画的时刻：macOS「终端」的 reflow 有时晚于
    /// 程序那一帧，不清一次屏就会把两套文字叠在屏上（见 `mod.rs::note_resize`）。
    pub(super) resync_at: Option<Instant>,
    /// 重排后还剩几次补画（见 `mod.rs::note_resize`）。
    pub(super) resync_left: u8,
    /// 输入框浮着的候选（一个机制两种来源：斜杠命令 / `/land` 后的 host）与高亮下标。
    pub(super) candidates: Vec<Candidate>, pub(super) cand_idx: usize,
    /// 名字列固定宽度（按整份来源清单里最长的标签算，打字过滤时列不跳）。
    pub(super) cand_col: usize,
    /// 上次算候选时的输入（变了就清高亮、收起状态；`cand_hidden` 是 Esc 收起的）。
    pub(super) cand_input: String, pub(super) cand_hidden: bool,
    /// host 清单只读一次 ssh 配置（懒加载；单测直接塞一份进来，不碰真 `~/.ssh/config`）。
    pub(super) hosts: Option<Vec<crate::session::LandHost>>,
    /// 后台检查到主线有新提交（`update::watch` 写）：底栏版本号整段可点、染主题色，点一下 update + restart。
    pub(super) update_available: bool,
    /// 点过一次「更新后自动重启」：`UpdateDone` 成功后直接重启。
    pub(super) restart_after_update: bool,
    /// 点了对话里 `rumi-choice` 选项后待发的下一句话，由事件循环取出开一轮。
    pub(super) pending_choice: Option<String>,
    /// 当前活着的 `rumi-choice` 完整选项句列表（由 view::draw 每帧刷新），以及当前高亮下标（默认 0）。
    pub(super) live_choices: Vec<String>,
    pub(super) choice_idx: usize,
    /// 底栏版本号的命中区（行, 列左, 列右）；有更新时每帧重画时重建。
    pub(super) update_hit: Option<(u16, u16, u16)>,
    /// 底栏 token 的保持截止时间：压缩完成后一瞬间落位，不再缓动，但要亮着停一拍（到点落回 `dim`）。
    pub(super) token_glow_until: Option<Instant>,
    /// 执行器通知（不进对话流）：当前挂着的清单（每秒照磁盘重读）、底栏徽标命中区（每帧重画时重建）。
    pub(super) notices: Vec<crate::notify::Notice>,
    pub(super) notice_hit: Option<(u16, u16, u16)>,
    /// 变更类工具正在等用户用 ↑/↓ + Enter 选择的确认（A. 允许一次 / B. 本会话都允许 / C. 拒绝）；
    /// 以及当前选中项索引、用户刚按下的决定（事件循环拿去回给工具）。
    pub(super) pending_approval: Option<crate::approval::Prompt>,
    pub(super) approval_idx: usize,
    pub(super) approval_reply: Option<crate::approval::Decision>,
    /// 后台作业数（底栏徽标读它，事件循环每秒按 Jobs::running() 刷新）。
    pub(super) jobs_running: usize,
    pub(super) jobs_hit: Option<(u16, u16, u16)>,
    pub(super) job_items: Vec<crate::jobs::JobInfo>,
    pub(super) jobs: Option<crate::jobs::Jobs>,
    /// `/undo` 的请求标记（事件循环拿去调 undo_last）。
    pub(super) want_undo: bool,
    /// 运行时注入的确认与撤销句柄（UiState::new 里为空，tui::run 启动时装上）。
    pub(super) approval: Option<crate::approval::Approval>,
    pub(super) undo: Option<crate::undo::Undo>,
    /// 上下文越过 150K 软上限后是否已经提醒过（`/clear` 或 `/compact` 后重置）。
    pub(super) compact_warned: bool,
    /// 详情面板顶栏按钮（‹ › ×）的命中区（行, 列左, 列右, 按钮）；每帧重画时重建。
    pub(super) panel_hits: Vec<(u16, u16, u16, super::detail::PanelBtn)>,
}

/// 底栏 token 数字的变化动画时长（≈ 400ms，按 80ms 的 tick 推进，约 5 帧）。
pub(super) const TOKEN_ANIM_MS: u64 = 400;
/// 数字停下后，底栏 token 再保持多久主题色才落回 `dim`（≈ 1.5s）：跟着一轮的收尾停一拍。
pub(super) const TOKEN_HOLD_MS: u64 = 1500;

/// 底栏 token 显示值的缓动：从 `from` 走到 `to`，`started` 起算（ease-out：先快后慢）。
#[derive(Clone, Copy)]
pub(super) struct TokenAnim { pub(super) from: u64, pub(super) to: u64, pub(super) started: Instant }

impl UiState {
    pub(super) fn new(palette: Palette, model_name: String, cwd: PathBuf) -> Self {
        // 槽里先摆上启动时的模型：还没 `/model` 切过，`ContextHook` 选的就是它。
        let current: crate::models::CurrentModel = Default::default();
        *current.lock().unwrap_or_else(|e| e.into_inner()) = model_name.clone();
        Self {
            palette, model_name, models: Vec::new(), current, cwd_label: crate::turn::redact_home(&cwd.to_string_lossy(), crate::turn::home_dir().as_deref()), cwd, entries: Vec::new(), streaming: String::new(),
            reasoning: String::new(), reasoning_summary: String::new(), reasoning_gen: 0, reasoning_sent_len: 0, reasoning_last_at: None, reasoning_inflight: false,
            active_tool: None, active_since: None, history: Vec::new(), input: String::new(), cursor: 0,
            pending_images: Vec::new(), input_hist: Vec::new(), hist_idx: None,
            scroll_from_bottom: 0, running: false, active_task: None,
            panel: PanelState::default(), panel_percent: crate::config::panel_percent(), select: Default::default(), panel_select: Default::default(),
            transcript_cache: TranscriptCache::default(), link_hits: Vec::new(), jump_hit: None, screen_width: 0, input_cursor: None,
            steer: Default::default(), last_ctrl_c: None, stats: Default::default(), token_anim: None, want_update: false, update_running: false, want_restart: false, should_quit: false, want_compact: None, compact_running: false, want_land: None, want_repaint: false, scroll_max: 0, resync_at: None, resync_left: 0, update_available: false, restart_after_update: false, pending_choice: None, live_choices: Vec::new(), choice_idx: 0, update_hit: None, token_glow_until: None,
            candidates: Vec::new(), cand_idx: 0, cand_col: 0, cand_input: String::new(), cand_hidden: false, hosts: None,
            notices: Vec::new(), notice_hit: None, panel_hits: Vec::new(),
            pending_approval: None, approval_idx: 0, approval_reply: None, jobs_running: 0, want_undo: false, approval: None, undo: None,
            jobs_hit: None, job_items: Vec::new(), jobs: None,
            compact_warned: false,
        }
    }

    /// 底栏 token 还要继续重绘：缓动中，或刚停下仍在保持期内（保持期到点要落回 `dim`）。
    pub(super) fn token_anim_running(&self) -> bool {
        self.token_anim.is_some_and(|a| a.started.elapsed() < Duration::from_millis(TOKEN_ANIM_MS + TOKEN_HOLD_MS))
    }

    /// 临时提示：对话流里的一行（`Entry::Hint`），不落盘 → 重启后不存在。
    /// 操作反馈（已停止本轮、正在编译更新、窗口太窄、未知命令…）一律走这里；
    /// `Entry::System` 只留给真事件（如上下文已压缩），那种才该留在历史里。
    pub(super) fn push_hint(&mut self, msg: impl Into<String>) {
        self.entries.push(Entry::Hint { text: msg.into() });
        self.scroll_from_bottom = 0;
    }

    pub(super) fn reset_reasoning(&mut self) {
        self.reasoning.clear();
        self.reasoning_summary.clear();
        self.reasoning_sent_len = 0;
        self.reasoning_last_at = None;
        self.reasoning_inflight = false;
        self.reasoning_gen = self.reasoning_gen.wrapping_add(1);
    }

    /// 通知清单照磁盘重读：不进对话流，只留给底栏徽标/右侧面板；变了才返回 true。
    /// 没有已读：看一眼不清零，源端撤了文件才消失（面板开着就作废缓存重排）。
    pub(super) fn set_notices(&mut self, items: Vec<crate::notify::Notice>) -> bool {
        if self.notices == items { return false; }
        self.notices = items;
        if self.panel.target == super::detail::Target::Notices { self.panel.invalidate(); }
        true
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
        // 上下文长度也跟着历史长回来：重启/重开就直接摆回上次的数，不等下一轮（不播动画）。
        self.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens = loaded.context_tokens;
        self.token_anim = (loaded.context_tokens > 0).then(|| TokenAnim { from: loaded.context_tokens, to: loaded.context_tokens, started: Instant::now() });
    }

    pub(super) fn save_history(&mut self) {
        let context_tokens = self.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens;
        if let Err(err) = history::save(&self.cwd, &self.entries, &self.history, &self.input_hist, context_tokens) {
            self.push_error(err);
        }
    }

    pub(super) fn flush_streaming(&mut self) {
        if !self.streaming.trim().is_empty() {
            let text = std::mem::take(&mut self.streaming);
            self.entries.push(Entry::Assistant { text });
        } else {
            self.streaming.clear();
        }
    }

    pub(super) fn cancel_active(&mut self) {
        if let Some(handle) = self.active_task.take() { handle.abort(); }
        if let Some(a) = &self.approval { a.cancel(); }
        if let Some(u) = &self.undo { u.commit_turn(); }
        self.pending_approval = None;
        self.approval_reply = None;
        self.steer.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if !self.running { return; }
        self.running = false;
        self.reset_reasoning();
        self.active_tool = None;
        self.active_since = None;
        for entry in &mut self.entries {
            if let Entry::Tool { done, is_err, .. } = entry {
                if !*done { *done = true; *is_err = true; }
            }
        }
        self.flush_streaming();
        self.push_hint("已停止本轮");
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

    /// 多行输入时向上移一行（按显示列宽对齐）；已在首行则回到文首。
    pub(super) fn move_up(&mut self) {
        let line_start = self.input[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        if line_start == 0 {
            self.cursor = 0;
            return;
        }
        let target_col = UnicodeWidthStr::width(&self.input[line_start..self.cursor]);
        let prev_end = line_start - 1;
        let prev_start = self.input[..prev_end].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = prev_start + byte_at_col(&self.input[prev_start..prev_end], target_col);
    }

    /// 多行输入时向下移一行（按显示列宽对齐）；已在末行则去到文末。
    pub(super) fn move_down(&mut self) {
        let line_start = self.input[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let target_col = UnicodeWidthStr::width(&self.input[line_start..self.cursor]);
        let Some(rel_end) = self.input[self.cursor..].find('\n') else {
            self.cursor = self.input.len();
            return;
        };
        let next_start = self.cursor + rel_end + 1;
        let next_end = self.input[next_start..].find('\n').map_or(self.input.len(), |i| next_start + i);
        self.cursor = next_start + byte_at_col(&self.input[next_start..next_end], target_col);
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

    /// ↑/↓ 这两键此刻归「切 rumi-choice 选项」：活着的选项在、不在生成中、输入不是多行。
    /// 单行时即使输入框有字也归选项（01-02 用户定：有选项时 ↑/↓ 只切选项、不翻输入历史）；多行仍给光标。
    pub(super) fn choice_nav_live(&self) -> bool {
        !self.running && !self.live_choices.is_empty() && !self.input.contains('\n')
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

/// 面板开着、输入框为空时，这几个键归面板：`Esc` 先退一级历史、退到根再关（`[`/`]` 后退/前进、PageUp/PageDown 翻页）。
fn panel_esc(ui: &mut UiState) {
    if ui.panel.can_back() { ui.panel.back(); } else { ui.panel.close(); }
}

fn panel_key(code: KeyCode, ui: &mut UiState) -> bool {
    if !ui.panel.is_open() { return false; }
    match code {
        KeyCode::Esc => panel_esc(ui),
        KeyCode::Char('[') => ui.panel.back(),
        KeyCode::Char(']') => ui.panel.forward(),
        KeyCode::PageUp => ui.panel.scroll = ui.panel.scroll.saturating_sub(10),
        KeyCode::PageDown => ui.panel.scroll = ui.panel.scroll.saturating_add(10),
        _ => return false,
    }
    true
}

pub(super) fn handle_approval_key(key: KeyEvent, ui: &mut UiState) -> bool {
    if ui.pending_approval.is_none() || key.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    match key.code {
        KeyCode::Up | KeyCode::BackTab => ui.approval_idx = (ui.approval_idx + 2) % 3,
        KeyCode::Down | KeyCode::Tab => ui.approval_idx = (ui.approval_idx + 1) % 3,
        KeyCode::Enter => {
            ui.approval_reply = Some(match ui.approval_idx {
                0 => crate::approval::Decision::AllowOnce,
                1 => crate::approval::Decision::AllowSession,
                _ => crate::approval::Decision::Deny,
            });
            ui.approval_idx = 0;
        }
        KeyCode::Esc => {
            ui.approval_reply = Some(crate::approval::Decision::Deny);
            ui.approval_idx = 0;
        }
        _ => {}
    }
    true
}

pub(super) fn handle_key(key: KeyEvent, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    if handle_approval_key(key, ui) { return; }
    handle_key_inner(key, ui, agent, tx);
    ui.refresh_candidates(); // 每次按键后重算候选（纯内存过滤，只读一回 ssh 配置）
}

fn handle_key_inner(key: KeyEvent, ui: &mut UiState, agent: &Agent, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ui.input.is_empty() && panel_key(key.code, ui) { return; }

    match key.code {
        KeyCode::Char('c') if ctrl => if ui.running { ui.cancel_active(); } else if ui.last_ctrl_c.is_some_and(|t| t.elapsed() <= Duration::from_secs(2)) { ui.should_quit = true; } else { ui.last_ctrl_c = Some(Instant::now()); ui.push_hint("再按一次 Ctrl+C 退出"); },
        KeyCode::Char('d') if ctrl && ui.input.is_empty() && !ui.running => ui.should_quit = true,
        KeyCode::Esc => { super::select::clear(ui); if !ui.dismiss_candidates() { if ui.panel.is_open() { panel_esc(ui); } else if ui.running { ui.cancel_active(); } } }
        KeyCode::Tab => { ui.complete_candidate(); }
        KeyCode::BackTab => ui.cand_step(-1),
        KeyCode::PageUp => {
            if ui.scroll_from_bottom + 10 >= ui.scroll_max { ui.want_repaint = true; }
            ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(10);
        }
        KeyCode::PageDown => {
            if ui.scroll_from_bottom <= 10 { ui.want_repaint = true; }
            ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(10);
        }
        KeyCode::Enter if shift || alt => ui.insert_char('\n'),
        KeyCode::Char('j') if ctrl => ui.insert_char('\n'),
        KeyCode::Char('v') if ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER) => paste_from_clipboard(ui),
        KeyCode::Char('y') if ctrl => copy_to_clipboard("", ui),
        KeyCode::Enter => {
            if ui.accept_candidate() { return; }
            if ui.input.is_empty() && !ui.running && ui.candidates.is_empty() && !ui.live_choices.is_empty() {
                let idx = ui.choice_idx.min(ui.live_choices.len() - 1);
                let choice = ui.live_choices[idx].clone();
                ui.live_choices.clear();
                ui.choice_idx = 0;
                spawn_turn(choice, ui, agent, tx);
                return;
            }
            let text = ui.take_input();
            if text.is_empty() || (!ui.running && handle_command(&text, ui)) { return; }
            if ui.running {
                ui.entries.push(Entry::User { text: text.clone() });
                ui.steer.lock().unwrap_or_else(|e| e.into_inner()).push(text);
                ui.push_hint(STEER_HINT);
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
        KeyCode::Up if !ui.candidates.is_empty() => ui.cand_step(-1),
        KeyCode::Down if !ui.candidates.is_empty() => ui.cand_step(1),
        KeyCode::Up if ui.choice_nav_live() => {
            let n = ui.live_choices.len();
            ui.choice_idx = (ui.choice_idx + n - 1) % n;
        }
        KeyCode::Down if ui.choice_nav_live() => {
            let n = ui.live_choices.len();
            ui.choice_idx = (ui.choice_idx + 1) % n;
        }
        KeyCode::Up if ui.input.contains('\n') => ui.move_up(),
        KeyCode::Down if ui.input.contains('\n') => ui.move_down(),
        KeyCode::Up => ui.hist_prev(),
        KeyCode::Down => ui.hist_next(),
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
    let dir = clipboard::dir().unwrap_or_else(|| ui.cwd.join("cache/clipboard"));
    match clipboard::read() {
        Ok(clipboard::Content::Text(text)) => insert_text(ui, &text),
        Ok(clipboard::Content::Png(png)) => match clipboard::save(&dir, &png) {
            Ok(path) => {
                // 占位写磁盘上的真文件名：历史、/copy、重启后都指得回那张图。
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("clipboard.png").to_string();
                let tag = format!("[图片 {name}]");
                if ui.input.contains(&tag) { ui.push_hint("这张图片已经在输入框里了"); return; }
                insert_text(ui, &format!("{tag} "));
                ui.pending_images.push((tag, path));
            }
            Err(err) => ui.push_error(err),
        },
        Err(err) => ui.push_error(err),
    }
}

fn copy_to_clipboard(arg: &str, ui: &mut UiState) {
    let text = history::copy_text(arg, &ui.entries);
    if text.trim().is_empty() { ui.push_hint("没有可复制的内容"); return; }
    if let Err(err) = clipboard::write(&text) { ui.push_error(err); }
}

fn handle_command(text: &str, ui: &mut UiState) -> bool {
    let cmd = text.split_whitespace().next().unwrap_or("");
    match cmd {
        "/clear" => {
            ui.entries.clear(); ui.transcript_cache.clear(); ui.streaming.clear();
            ui.history.clear(); ui.scroll_from_bottom = 0;
            // 对话清空，上下文长度也归零（下次模型调用后重新长上来）。
            ui.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens = 0;
            ui.token_anim = None;
            ui.compact_warned = false;
            match history::archive(&ui.cwd) {
                Some(_) => ui.push_hint("已清空对话，上一轮已存档"),
                None => ui.push_hint("已清空对话"),
            }
        }
        "/copy" => copy_to_clipboard(text.trim().strip_prefix("/copy").unwrap_or("").trim(), ui),
        "/history" => {
            let q = text.trim().strip_prefix("/history").unwrap_or("").trim();
            ui.entries.push(Entry::Assistant { text: history::search_markdown(q, &ui.cwd) });
            ui.scroll_from_bottom = 0;
        }
        "/session" => ui.push_hint(format!("会话 ID：{}（在别的窗口运行 rumi send --session 可发消息给它）", history::session_key(&ui.cwd))),
        "/compact" => ui.want_compact = Some(text.trim().trim_start_matches("/compact").trim().to_string()),
        "/undo" => {
            if ui.running { ui.push_hint("正在生成中，等这轮结束再 /undo"); }
            else { ui.want_undo = true; }
        }
        "/model" => model_command(text, ui),
        "/update" => ui.want_update = true,
        "/restart" => { ui.want_restart = true; ui.should_quit = true; }
        "/land" => { land_command(text, ui); }
        "/help" | "/?" => {
            ui.entries.push(Entry::Assistant { text: help_from_readme() });
            ui.scroll_from_bottom = 0;
        }
        _ if cmd.starts_with('/') => ui.push_hint(format!("未知命令：{cmd}（输入 /help 查看）")),
        _ => return false,
    }
    true
}

/// `/land <host> [--port <端口>]`：参数跟 CLI 的 `rumi land` 共用 `session::parse_land_args`；
/// 正在生成时先拦一句（不丢本轮），拦下后退出 TUI，由 `tui::run` 末尾 exec 到对端。
fn land_command(text: &str, ui: &mut UiState) {
    if ui.running { ui.push_hint("正在生成中，等这轮结束再 /land"); return; }
    let args: Vec<String> = text.split_whitespace().skip(1).map(str::to_string).collect();
    if args.is_empty() {
        // 空参：把可用 host 列出来（与 `rumi land` 空参、候选列表同一份清单）。
        let hosts = ui.hosts.get_or_insert_with(crate::session::land_hosts);
        let names: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
        let text = if names.is_empty() { "用法：/land <host> [--port <端口>]（~/.ssh/config 里没有可用的 Host 条目）".to_string() } else { format!("可用 host：{}（用法：/land <host> [--port <端口>]）", names.join("、")) };
        ui.push_hint(text);
        return;
    }
    match crate::session::parse_land_args(&args) {
        Ok(crate::session::LandArgs::Target { .. }) => { ui.want_land = Some(args); ui.should_quit = true; }
        Ok(crate::session::LandArgs::Help) => ui.push_hint("用法：/land <host> [--port <端口>]"),
        Err(err) => ui.push_error(err.to_string()),
    }
}

/// `/model`（空参）列可用模型；`/model <id|唯一后缀>` 切当前模型：只改共享槽，下一轮模型调用就生效
/// （路由已注册，不重建 agent、不丢上下文），并写回 `~/.rumi/llm.json`（下次启动直接用它）。
fn model_command(text: &str, ui: &mut UiState) {
    if ui.running { ui.push_hint("正在生成中，等这轮结束再 /model"); return; }
    let arg = text.trim().strip_prefix("/model").unwrap_or("").trim();
    if arg.is_empty() {
        let mut lines = vec![format!("**可用模型**（当前 `{}`）", ui.model_name)];
        lines.extend(ui.models.iter().map(|m| format!("- `{}` — {}{}", m.id, m.name, if m.id == ui.model_name { " · 当前" } else { "" })));
        ui.entries.push(Entry::Assistant { text: lines.join("\n") });
        ui.scroll_from_bottom = 0;
        return;
    }
    match crate::models::resolve(&ui.models, arg) {
        Err(err) => ui.push_error(err),
        Ok(m) if m.id == ui.model_name => ui.push_hint(format!("已经是 {} 了", m.id)),
        Ok(m) => {
            let id = m.id.clone();
            *ui.current.lock().unwrap_or_else(|e| e.into_inner()) = id.clone();
            ui.model_name = id.clone();
            match crate::models::save_current(&id) {
                Ok(_) => ui.push_hint(format!("模型已切到 {id}（下一轮生效，已写回 llm.json）")),
                Err(err) => ui.push_hint(format!("模型已切到 {id}（下一轮生效；写回 llm.json 失败：{err}）")),
            }
        }
    }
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

/// 在单行切片内找到显示列宽最接近 `target_col`（不超过）的字符字节偏移。
fn byte_at_col(line: &str, target_col: usize) -> usize {
    let mut col = 0usize;
    for (idx, ch) in line.char_indices() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if col + w > target_col {
            return idx;
        }
        col += w;
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_lists_switches_and_refuses_while_running() {
        let mut ui = UiState::new(crate::theme::load(), "a/one".into(), ".".into());
        ui.models = [("a/one", "One"), ("b/two", "Two")]
            .iter().map(|(id, name)| crate::models::ModelOption { id: id.to_string(), name: name.to_string() }).collect();
        ui.running = true;
        assert!(handle_command("/model b/two", &mut ui));
        assert_eq!(ui.model_name, "a/one", "生成中不切");
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text.contains("正在生成中")));
        ui.running = false;
        assert!(handle_command("/model", &mut ui));
        let Some(Entry::Assistant { text }) = ui.entries.iter().rev().find(|e| matches!(e, Entry::Assistant { .. })) else { panic!("清单进对话流") };
        assert!(text.contains("`a/one` — One · 当前") && text.contains("`b/two` — Two"), "列出全部、标出当前：{text}");
        assert!(handle_command("/model two", &mut ui));
        assert_eq!(ui.model_name, "b/two", "唯一后缀能切");
        assert_eq!(*ui.current.lock().unwrap(), "b/two", "共享槽也改了（ContextHook 下一轮读它）");
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text.contains("模型已切到 b/two")));
        assert!(handle_command("/model nope", &mut ui));
        assert_eq!(ui.model_name, "b/two", "没这个模型就不动");
        assert!(matches!(ui.entries.last(), Some(Entry::Error { text }) if text.contains("没有这个模型")));
    }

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
        assert!(help.contains("/land"), "速览里带上 /land");
        assert!(!help.contains("cargo run"));
    }

    #[test]
    fn land_waits_for_the_running_turn_and_passes_the_args_to_ssh() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.hosts = Some(vec![host("mac-studio", "briefguo@100.83.197.97")]);
        ui.running = true;
        assert!(handle_command("/land mac-studio", &mut ui));
        assert!(ui.want_land.is_none() && !ui.should_quit, "正在生成中：先拦一句，不退出、不丢本轮");
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text.contains("正在生成中")), "给出提示");
        ui.running = false;
        assert!(handle_command("/land", &mut ui));
        assert!(ui.want_land.is_none() && !ui.should_quit, "没给 host：只列候选");
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text.contains("可用 host：mac-studio")), "空参把可用 host 列出来");
        assert!(handle_command("/land a b", &mut ui));
        assert!(ui.want_land.is_none(), "两个目标：报错不放行");
        assert!(matches!(ui.entries.last(), Some(Entry::Error { .. })), "报错进对话流");
        assert!(handle_command("/land mac-studio-direct --port 9802", &mut ui));
        assert_eq!(ui.want_land, Some(vec!["mac-studio-direct".into(), "--port".into(), "9802".into()]), "原样把参数交给 session::land");
        assert!(ui.should_quit, "拦完之后退出 TUI，让 tui::run 去 exec");
    }

    fn host(alias: &str, detail: &str) -> crate::session::LandHost {
        let (user, rest) = match detail.split_once('@') { Some((u, r)) => (Some(u.to_string()), r), None => (None, detail) };
        let (hostname, port) = match rest.split_once(':') { Some((h, p)) => (Some(h.to_string()), Some(p.to_string())), None => (Some(rest.to_string()), None) };
        crate::session::LandHost { alias: alias.to_string(), user, hostname, port }
    }

    #[test]
    fn candidates_cover_slash_commands_then_land_hosts() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.hosts = Some(vec![host("mac-studio", "briefguo@100.83.197.97"), host("mac-studio-direct", "briefguo@wt.picoo.studio:9802")]);
        ui.input = "/".into(); ui.refresh_candidates();
        let labels: Vec<&str> = ui.candidates.iter().map(|c| c.label.as_str()).collect();
        assert!(labels.contains(&"/land <host> [--port <端口>]"), "命令来自 README（与 /help 同源）：{labels:?}");
        assert!(ui.candidates.iter().any(|c| c.insert == "/clear "), "补全带尾空格：{labels:?}");
        let widest = unicode_width::UnicodeWidthStr::width("/land <host> [--port <端口>]");
        assert!(ui.cand_col >= widest, "名字列宽按最长的标签算：{}", ui.cand_col);
        let col = ui.cand_col;
        ui.input = "/l".into(); ui.refresh_candidates();
        assert!(!ui.candidates.is_empty() && ui.candidates.iter().all(|c| c.label.starts_with("/l")), "按前缀过滤");
        assert_eq!(ui.cand_col, col, "过滤窄了列宽也不变（打字时列不跳）");
        ui.input = "/land ".into(); ui.refresh_candidates();
        assert_eq!(ui.candidates.len(), 2, "第二段浮的是 host");
        assert_eq!(ui.cand_col, unicode_width::UnicodeWidthStr::width("mac-studio-direct"), "host 的名字列宽按最长的别名算");
        assert_eq!(ui.candidates[1].label, "mac-studio-direct");
        assert_eq!(ui.candidates[1].detail, "briefguo@wt.picoo.studio:9802", "行里带地址");
        ui.input = "/land mac-studio-d".into(); ui.refresh_candidates();
        assert_eq!(ui.candidates.len(), 1, "host 也按前缀过滤");
        ui.input = "/land mac".into(); ui.refresh_candidates();
        assert!(ui.complete_candidate());
        assert_eq!(ui.input, "/land mac-studio", "Tab 补全高亮那条，host 补完不加尾空格");
        ui.input = "/land mac-studio".into(); ui.refresh_candidates();
        ui.cand_step(1);
        assert_eq!(ui.cand_idx, 1);
        assert!(ui.complete_candidate());
        assert_eq!(ui.input, "/land mac-studio-direct", "上下选完再 Tab：补开的是选中的那条");
        ui.input = "/land ".into(); ui.refresh_candidates();
        ui.cand_step(1); assert_eq!(ui.cand_idx, 1);
        ui.cand_step(1); assert_eq!(ui.cand_idx, 0, "Tab 循环");
        ui.cand_step(-1); assert_eq!(ui.cand_idx, 1, "Shift+Tab 反向也循环");
        assert!(ui.dismiss_candidates() && ui.candidates.is_empty(), "Esc 只收候选");
        assert!(!ui.dismiss_candidates(), "没候选了不再拦 Esc");
        ui.input = "/land ma".into(); ui.refresh_candidates();
        assert!(!ui.candidates.is_empty(), "再动输入又把它叫回来");
        ui.input = "/land mac-studio --port ".into(); ui.refresh_candidates();
        assert!(ui.candidates.is_empty(), "第三段不列候选");
        ui.input = "/compact ".into(); ui.refresh_candidates();
        assert!(ui.candidates.is_empty(), "带空格的命令段（不是 /land）不列候选");
    }

    #[test]
    fn enter_completes_the_candidate_unless_it_would_change_nothing() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.hosts = Some(vec![host("mac-studio", "briefguo@100.83.197.97")]);
        ui.input = "/cl".into(); ui.refresh_candidates();
        assert!(ui.accept_candidate(), "Enter 拿候选补全，不发送");
        assert_eq!(ui.input, "/clear ", "补的是高亮那条（Tab 那份 insert）");
        assert_eq!(ui.cursor, ui.input.len(), "光标落到尾");
        ui.refresh_candidates();
        assert!(!ui.accept_candidate(), "补完再回车不再拦：输入已等于补全结果，照旧发送");
        ui.input = "/land mac-studio".into(); ui.refresh_candidates();
        assert!(!ui.accept_candidate(), "host 写得完全对上了也直接发送，不卡住");
        ui.input = "/land mac".into(); ui.refresh_candidates();
        assert!(ui.accept_candidate() && ui.input == "/land mac-studio", "只对了一半：Enter 补齐");
        ui.input = "@zzz".into(); ui.refresh_candidates();
        assert!(ui.candidates.is_empty() && !ui.accept_candidate(), "没候选就不拦 Enter");
    }

    #[test]
    fn panel_nav_stack_backs_and_forwards_between_docs() {
        use super::super::detail::Target;
        let mut p = PanelState::default();
        let (a, b) = (Target::Doc("/tmp/a.md".into()), Target::Doc("/tmp/b.md".into()));
        p.switch(a.clone());
        assert!(p.is_open() && !p.can_back() && !p.can_forward(), "刚打开没历史");
        p.switch(b.clone());
        assert!(p.can_back() && !p.can_forward(), "点进第二篇：能退回");
        p.back();
        assert_eq!(p.target, a);
        assert!(p.can_forward(), "退回后能前进");
        p.forward();
        assert_eq!(p.target, b);
        p.back();
        p.back();
        assert_eq!(p.target, a, "栈空再按后退就不动");
        p.close();
        assert!(!p.is_open() && !p.can_back() && !p.can_forward(), "关面板清栈");
    }

    #[test]
    fn panel_keys_close_and_step_history_only_when_panel_is_open() {
        use super::super::detail::Target;
        use crossterm::event::KeyCode;
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        let (a, b) = (Target::Doc("/tmp/a.md".into()), Target::Doc("/tmp/b.md".into()));
        ui.panel.switch(a.clone());
        ui.panel.switch(b);
        assert!(panel_key(KeyCode::Char('['), &mut ui));
        assert_eq!(ui.panel.target, a, "[ 后退");
        assert!(panel_key(KeyCode::Char(']'), &mut ui));
        assert_eq!(ui.panel.target, Target::Doc("/tmp/b.md".into()), "] 前进");
        assert!(panel_key(KeyCode::Esc, &mut ui));
        assert_eq!(ui.panel.target, a, "Esc 先回退一级，不直接关");
        assert!(ui.panel.is_open(), "还有历史时 Esc 不关闭");
        assert!(panel_key(KeyCode::Esc, &mut ui));
        assert!(!ui.panel.is_open(), "退到根（history 空）再 Esc 才关闭");
        assert!(!panel_key(KeyCode::Char('['), &mut ui), "面板关了就不抢键");
    }

    #[test]
    fn notices_are_a_disk_snapshot_not_transcript_entries() {
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        let n = |from: &str, text: &str| crate::notify::Notice { from: from.into(), text: text.into(), md: Some("~/.rumi/notes/a.md".into()) };
        let sys = |ui: &UiState| -> Vec<String> {
            ui.entries.iter().filter_map(|e| match e { Entry::System { text } => Some(text.clone()), _ => None }).collect()
        };
        let snap = vec![n("dws", "钉钉新消息 1 条｜第一条"), n("goal", "口径待你拍板 4 条")];
        assert!(ui.set_notices(snap.clone()), "清单变了要重绘");
        assert!(!ui.set_notices(snap), "同一份清单不重复重绘");
        assert_eq!(ui.notices.len(), 2, "通知只进清单");
        assert_eq!(crate::notify::badge(&ui.notices), "dws 1 · goal 1", "徽标按来源分档数条数");
        assert!(sys(&ui).is_empty(), "通知不该再插进对话流：{:?}", sys(&ui));
        // 操作反馈（UI 提示）进对话流但只算临时提示，也不是通知。
        ui.push_hint("普通提示");
        assert!(sys(&ui).is_empty(), "操作提示不落成 System：{:?}", sys(&ui));
        assert!(matches!(ui.entries.last(), Some(Entry::Hint { text }) if text == "普通提示"), "操作提示进对话流但为临时提示");
        // 现状语义：源端撤了文件（事情有结论）就消失，没有已读/未读这回事。
        assert!(ui.set_notices(vec![n("goal", "口径待你拍板 4 条")]));
        assert_eq!(crate::notify::badge(&ui.notices), "goal 1");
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
    #[test]
    fn arrows_go_to_live_choices_not_input_history() {
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/tmp".into());
        ui.input_hist = vec!["上一句".into()];
        ui.live_choices = vec!["A 选项".into(), "B 选项".into()];
        // 有选项、单行：输入框有字也不翻历史，↑/↓ 仍归选项（01-02 用户定）
        ui.input = "打了一半".into();
        assert!(ui.choice_nav_live(), "有字也不翻历史：↑/↓ 仍归选项");
        // 多行输入：↑/↓ 先给光标（仍不翻历史）
        ui.input = "第一行\n第二行".into();
        assert!(!ui.choice_nav_live(), "多行时 ↑/↓ 移光标");
        // 生成中选项不活：↑/↓ 回输入／历史
        ui.input = "打了一半".into();
        ui.running = true;
        assert!(!ui.choice_nav_live(), "生成中选项不活，↑/↓ 归输入／历史");
        // 没选项：↑/↓ 照旧翻输入历史
        ui.running = false;
        ui.live_choices.clear();
        assert!(!ui.choice_nav_live(), "没选项时 ↑/↓ 照旧翻历史");
    }

    #[test]
    fn multiline_up_and_down_move_by_display_width_and_clamp_at_ends() {
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/tmp".into());
        ui.input = "你好ab\n123456\nx".into();
        // 第二行 '4' 前面（显示列 3：123），往上应落到第一行显示列 3 附近（"你" 占 2 列、"好" 会超 3 列，停在 "好" 前）
        ui.cursor = "你好ab\n123".len();
        ui.move_up();
        assert_eq!(&ui.input[..ui.cursor], "你", "按显示列宽对齐到第一行");
        // 首行再按 ↑：到行首（文首），不翻历史
        ui.move_up();
        assert_eq!(ui.cursor, 0, "首行按 ↑ 停在行首");
        // 移到第一行末尾（显示列 6）往下：第二行刚好 6 列，落到第二行末
        ui.cursor = "你好ab".len();
        ui.move_down();
        assert_eq!(&ui.input[..ui.cursor], "你好ab\n123456");
        // 再往下到短第三行 "x"：停在第三行末
        ui.move_down();
        assert_eq!(ui.cursor, ui.input.len(), "短行落到行尾");
        // 末行再按 ↓：停在文末
        ui.cursor = "你好ab\n123456\n".len();
        ui.move_down();
        assert_eq!(ui.cursor, ui.input.len(), "末行按 ↓ 停在行尾");
    }

}
