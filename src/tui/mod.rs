//! rumi-styled TUI wired directly to `rig` + `rig-tools`.

mod agent;
mod app;
mod candidates;
pub(crate) mod clipboard;
mod detail;
mod dicts;
pub(crate) mod history;
mod links;
mod markdown;
mod paint;
pub(crate) mod platform;
mod select;
mod termbg;
mod view;

use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, EventStream, MouseButton, MouseEventKind};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode};
use crossterm::{execute, queue};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use rig_agent::agent::Agent;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::turn::AgentMsg;

pub(crate) use agent::SteerQueue;
use agent::apply_agent_msg;
use app::{UiState, handle_key, insert_text, paste_from_clipboard};
use platform::{macos_cmd_down, macos_v_key_down, macos_window_is_frontmost};

const WHEEL_STEP: usize = 3;
const FRAME_MIN: Duration = Duration::from_millis(16);
/// 窗口改尺寸后多久开始补「清屏＋全量重画」。macOS「终端」改尺寸时会把缓冲区内容重新折行（reflow），
/// 这一下有时晚于程序自己那一帧（ratatui 的 autoresize 已经清屏重画过一次）→ 刚画好的帧又被折成乱码，
/// 屏幕上就是新旧两套文字叠着（用户 01-01 报）。折行的时刻拿不准，所以隔一会儿连补几次。
const RESYNC_DELAY: Duration = Duration::from_millis(250);
/// 补画之间的间隔与次数：首补之后再来 `RESYNC_LEFT` 次（拖得久一点才折完的那种也盖得住）。
const RESYNC_STEP: Duration = Duration::from_millis(450);
const RESYNC_LEFT: u8 = 2;

/// 把「上一帧」缓冲填成哨兵（`?`）：下一次 draw 的 diff 就变成逐格全写——空格也真写出去，
/// 屏幕上早先帧留下的字这才擦得掉（只清两个缓冲时空格与空格相等、diff 跳过，旧字永远留在屏上）。
fn force_full_cells<B: ratatui::backend::Backend>(terminal: &mut Terminal<B>) {
    terminal.swap_buffers(); // 上一帧缓冲 → current，填哨兵
    for cell in &mut terminal.current_buffer_mut().content { cell.set_symbol("?"); }
    terminal.swap_buffers(); // 它成了 previous，下一帧 diff 逐格全写
}

/// 记下「重排后要补画」：首补在 `RESYNC_DELAY` 之后，之后再隔 `RESYNC_STEP` 补 `RESYNC_LEFT` 次。
fn note_resize(ui: &mut UiState) { ui.resync_at = Some(Instant::now() + RESYNC_DELAY); ui.resync_left = RESYNC_LEFT; }

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture, DisableBracketedPaste);
    }
}

pub(crate) struct Services {
    pub(crate) jobs: crate::jobs::Jobs,
    pub(crate) approval: crate::approval::Approval,
    pub(crate) undo: crate::undo::Undo,
}

pub async fn run(agent: Agent, steer: SteerQueue, ctl: crate::models::ModelCtl, cwd: PathBuf, stats: crate::turn::StatsHandle, client: rig::providers::openai::OpenAI, svc: Services) -> anyhow::Result<()> {
    let Services { jobs, approval, undo } = svc;
    let mut inbox = crate::inbox::Inbox::open(&history::session_key(&cwd))?;
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    let _guard = TermGuard;
    termbg::darken(); // 宿主终端窗口的背景压成纯黑（OSC 11；退出时 OSC 111 复位）

    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear()?;

    let mut ui = UiState::new(crate::theme::load(), ctl.current.lock().unwrap_or_else(|e| e.into_inner()).clone(), cwd);
    ui.models = ctl.options;
    ui.current = ctl.current;
    ui.steer = steer;
    ui.stats = stats;
    ui.approval = Some(approval.clone());
    ui.undo = Some(undo.clone());
    ui.jobs = Some(jobs.clone());
    ui.load_history();
    let mut events = EventStream::new();
    // 被 `kill`（SIGTERM／SIGHUP／SIGINT）不能就地死：终端还留在 raw mode ＋ 备屏，那个窗口就废了。
    // 三路信号接进事件循环，走其它退出同一条收尾（`_guard` 还原终端、`inbox` 放会话锁）。
    let (mut sig_term, mut sig_hup, mut sig_int) = (signal(SignalKind::terminate())?, signal(SignalKind::hangup())?, signal(SignalKind::interrupt())?);
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentMsg>();
    crate::update::watch(&ui.cwd, tx.clone());      // 后台看主线有无新提交：底条版本号带 ↑ 直接一点
    let mut tick = tokio::time::interval(Duration::from_millis(80));
    let mut paste_poll = tokio::time::interval(Duration::from_millis(40));
    ui.set_notices(crate::notify::items());          // 清单照磁盘：重启也还是现状（没有已读）
    let mut notice_poll = tokio::time::interval(Duration::from_millis(1000));
    let poll_macos_paste = cfg!(target_os = "macos") && std::env::var_os("SSH_CONNECTION").is_none();
    let mut cmd_v_was_down = false;
    let mut last_draw = Instant::now() - FRAME_MIN;
    let mut frame_gap = FRAME_MIN;
    let mut dirty = true;

    loop {
        // 让会话锁知道本窗口在不在执行：空闲时后来者可以顶替，执行中不让（它的追问从 inbox.rs 那条路走）。
        inbox.busy.store(ui.running || ui.compact_running || ui.update_running, Ordering::Relaxed);
        if dirty && last_draw.elapsed() >= frame_gap {
            queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
            let draw_res = (|| -> io::Result<()> {
                // 窗口刚改过尺寸：过一会儿补几次清屏＋全量重画（见 `note_resize`）。
                if ui.resync_at.is_some_and(|at| Instant::now() >= at) {
                    ui.resync_at = None;
                    terminal.clear()?;
                    if ui.resync_left > 0 { ui.resync_left -= 1; ui.resync_at = Some(Instant::now() + RESYNC_STEP); }
                }
                // 滚到头还在滚：把**每个格子**都真写出去（空格也写），一是把终端被滚走的视图钉回来，
                // 二是把早先帧留在屏上的字真擦掉。做法：把「上一帧」缓冲填成哨兵，这一帧的 diff 就成了整屏。
                // 只清两个缓冲不行（`0.24.4` 那样）：空格与空格相等 → diff 跳过 → 屏上旧字永远擦不掉（用户 01-01 报错位混排）；
                // 也不能用 `terminal.clear()`：清屏是黑一帧再画，滚起来就闪（`0.24.3` 的毛病）。
                else if std::mem::take(&mut ui.panel.dirty_repaint) || std::mem::take(&mut ui.want_repaint) { force_full_cells(&mut terminal); }
                terminal.draw(|frame| view::draw(frame, &mut ui))?;
                // 隐藏的终端光标仍是输入法候选框的锚点：ratatui 画完停在最后改动的格子，进行中「正在 …」行每 80ms 重画会把预编辑文字带跑，这里移回输入光标。
                if let Some(p) = ui.input_cursor { terminal.set_cursor_position(p)?; }
                Ok(())
            })();
            let end_res = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
            draw_res?;
            end_res?;
            last_draw = Instant::now();
            frame_gap = FRAME_MIN;
            dirty = false;
            // 重排后那一下「补画」还没到点：定个闹钟到点再来一帧（不连续重画）。
            if let Some(at) = ui.resync_at { dirty = true; frame_gap = at.saturating_duration_since(last_draw).max(FRAME_MIN); }
        }
        let flush_deadline = dirty.then(|| last_draw + frame_gap);
        tokio::select! {
            maybe_ev = events.next() => {
                let Some(Ok(ev)) = maybe_ev else { break; };
                match ev {
                    Event::Key(key) => {
                        handle_key(key, &mut ui, &agent, &tx);
                        if let Some(decision) = ui.approval_reply.take()
                            && let Some(a) = &ui.approval
                        {
                            a.answer(decision);
                        }
                        if ui.want_undo {
                            ui.want_undo = false;
                            match undo.undo_last() {
                                Ok(lines) => ui.push_hint(format!("已撤销上一轮改动：{}", lines.join("；"))),
                                Err(e) => ui.push_hint(e),
                            }
                        }
                        if ui.want_update { ui.want_update = false; spawn_update(&mut ui, &tx); }
                        if let Some(arg) = ui.want_compact.take() { spawn_compact(&mut ui, &tx, &client, &arg); }
                        frame_gap = FRAME_MIN;
                        dirty = true;
                    }
                    Event::Mouse(mouse) => {
                        let changed = handle_mouse(mouse.kind, mouse.column, mouse.row, &mut ui, &tx);
                        // 点了对话里的选项：它就是用户的下一句话，照常开一轮（与回车发送同一条路径）。
                        if let Some(prompt) = ui.pending_choice.take() {
                            agent::start_turn(prompt, Vec::new(), &mut ui, &agent, &tx);
                        }
                        if changed { frame_gap = FRAME_MIN; dirty = true; }
                    }
                    Event::Resize(_, _) => { frame_gap = FRAME_MIN; dirty = true; note_resize(&mut ui); }
                    Event::Paste(text) => {
                        if text.is_empty() { paste_from_clipboard(&mut ui); } else { insert_text(&mut ui, &text); }
                        frame_gap = FRAME_MIN;
                        dirty = true;
                    }
                    _ => {}
                }
            }
            Some(prompt) = inbox.rx.recv(), if !ui.running => {
                agent::start_turn(prompt, Vec::new(), &mut ui, &agent, &tx);
                dirty = true;
            }
            Some(()) = inbox.evict.recv() => {
                // 后来的窗口要接这个会话：真的闲着才让位（刚好起了新的一轮就不让，那边会报正在执行）。
                if !ui.running && !ui.compact_running && !ui.update_running { ui.should_quit = true; }
                dirty = true;
            }
            maybe_msg = rx.recv() => {
                if let Some(msg) = maybe_msg {
                    apply_agent_msg(msg, &mut ui);
                    if !ui.running {
                        let rest: Vec<String> = ui.steer.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
                        if !rest.is_empty() { agent::continue_turn(rest.join("\n"), &mut ui, &agent, &tx); }
                    }
                    dirty = true;
                }
            }
            _ = async {
                if let Some(at) = flush_deadline {
                    tokio::time::sleep_until(at.into()).await;
                }
            }, if flush_deadline.is_some() => {}
            _ = tick.tick(), if ui.running || ui.token_anim_running() => {
                if ui.running && let Some(a) = &ui.approval {
                    let cur = a.current();
                    if ui.pending_approval != cur { ui.pending_approval = cur; ui.approval_idx = 0; }
                }
                maybe_summarize_reasoning(&mut ui, &client, &tx);
                dirty = true;
            }
            _ = notice_poll.tick() => {
                let mut changed = ui.set_notices(crate::notify::items());   // 现状：事情有结论、源端撤了文件就消失
                // `panel_percent` 热加载：config.json 改了就把宽度重算并重画（1 秒内跟上，不用重启）
                let pct = crate::config::panel_percent();
                if pct != ui.panel_percent { ui.panel_percent = pct; changed = true; }
                let running = jobs.running();
                if ui.jobs_running != running { ui.jobs_running = running; changed = true; }
                let finished = jobs.take_finished();
                for done in &finished {
                    ui.push_hint(format!("后台 {} 已完成（{}）：{}", done.id, done.status, done.command));
                    changed = true;
                }
                let wakeup: Vec<_> = finished.into_iter().filter(|j| j.status != "killed").collect();
                if !wakeup.is_empty() {
                    let mut msg = String::from("[后台作业完成]\n");
                    for j in wakeup {
                        msg.push_str(&format!("- {}（{}）：{}\n", j.id, j.status, j.command));
                        if !j.tail.is_empty() { msg.push_str(&format!("  结果摘要：{}\n", j.tail)); }
                    }
                    msg.push_str("请根据以上后台结果继续处理或简短向用户汇报。");
                    if !ui.running && !ui.compact_running && !ui.update_running && ui.pending_approval.is_none() {
                        agent::continue_turn(msg, &mut ui, &agent, &tx);
                    } else {
                        ui.steer.lock().unwrap_or_else(|e| e.into_inner()).push(msg);
                    }
                    changed = true;
                }
                if ui.panel.is_open() && ui.panel.target == detail::Target::Jobs && (running > 0 || changed) {
                    ui.job_items = jobs.snapshot();
                    ui.panel.invalidate();
                    changed = true;
                }
                if changed { dirty = true; }
            }
            _ = paste_poll.tick(), if poll_macos_paste => {
                let down = macos_cmd_down() && macos_v_key_down();
                if down && !cmd_v_was_down && macos_window_is_frontmost() && !clipboard::has_text() {
                    paste_from_clipboard(&mut ui);
                    dirty = true;
                }
                cmd_v_was_down = down;
            }
            _ = sig_term.recv() => ui.should_quit = true,
            _ = sig_hup.recv() => ui.should_quit = true,
            _ = sig_int.recv() => ui.should_quit = true,
        }

        if ui.should_quit { ui.cancel_active(); break; }
    }
    let want_restart = ui.want_restart;
    let want_land = ui.want_land.take();
    drop(_guard);
    drop(inbox);
    if want_restart {
        use std::os::unix::process::CommandExt;
        // 不复位底色：下一个 rumi 进来会重新压黑（`/restart` 不该闪一下灰）。
        return Err(std::process::Command::new(std::env::current_exe()?).args(std::env::args_os().skip(1)).exec().into());
    }
    termbg::restore(); // `/land` 也先复位：对端 rumi 要黑会自己再压一次
    // `/land <host>`：终端已经恢复，直接进那条 ssh（成功不返回；失败把错误交回去）。
    if let Some(args) = want_land { return crate::session::land(&args); }
    Ok(())
}

fn spawn_compact(ui: &mut UiState, tx: &mpsc::UnboundedSender<AgentMsg>, client: &rig::providers::openai::OpenAI, arg: &str) {
    if ui.running { ui.push_hint("正在生成中，等这轮结束再 /compact"); return; }
    if ui.compact_running { ui.push_hint("已经在压缩上下文了"); return; }
    ui.compact_running = true; ui.push_hint("正在压缩上下文…");
    let keep_now = crate::compact::Keep::parse(arg);
    // 发起就把底栏数字开始往下降（保留段 + 固定开销，摘要还没回来）：亮起 + 动画同时起。
    let reported = ui.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens;
    if let Some(projected) = crate::compact::projected_tokens(&ui.history, keep_now, reported) {
        ui.stats.lock().unwrap_or_else(|e| e.into_inner()).context_tokens = projected;
    }
    let (client, model, cwd, tx, keep) = (client.clone(), ui.model_name.clone(), ui.cwd.clone(), tx.clone(), keep_now);
    let messages = ui.history.clone();
    tokio::spawn(async move {
        let result = crate::compact::run(&client, &model, &cwd, messages, keep, reported).await;
        let _ = tx.send(AgentMsg::CompactDone(result));
    });
}

fn spawn_update(ui: &mut UiState, tx: &mpsc::UnboundedSender<AgentMsg>) {
    if ui.update_running { ui.push_hint("更新仍在执行"); return; }
    ui.update_running = true; ui.push_hint("正在编译更新…");
    let tx = tx.clone();
    let cwd = ui.cwd.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            crate::update::run_at(&cwd, crate::update::UpdateOptions { progress: false })
        })
        .await
        .map_err(|e| format!("更新失败：{e}"))
        .and_then(|res| res);
        let _ = tx.send(AgentMsg::UpdateDone(result));
    });
}

fn handle_mouse(kind: MouseEventKind, col: u16, row: u16, ui: &mut UiState, tx: &mpsc::UnboundedSender<AgentMsg>) -> bool {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(btn) = ui.panel_hits.iter().find(|(y, lo, hi, _)| row == *y && col >= *lo && col < *hi).map(|h| h.3) {
                select::clear(ui);
                match btn { detail::PanelBtn::Back => ui.panel.back(), detail::PanelBtn::Forward => ui.panel.forward(), detail::PanelBtn::Close => ui.panel.close() }
                return true;
            }
            if ui.notice_hit.is_some_and(|(y, lo, hi)| row == y && col >= lo && col < hi) {
                select::clear(ui); open_notices(ui); return true;
            }
            if ui.jobs_hit.is_some_and(|(y, lo, hi)| row == y && col >= lo && col < hi) {
                select::clear(ui); open_jobs(ui); return true;
            }
            if ui.update_hit.is_some_and(|(y, lo, hi)| row == y && col >= lo && col < hi) {
                select::clear(ui); ui.restart_after_update = true; spawn_update(ui, tx); return true;
            }
            if ui.jump_hit.is_some_and(|(r0, r1, lo, hi)| row >= r0 && row < r1 && col >= lo && col < hi) {
                select::clear(ui); ui.scroll_from_bottom = 0; return true;
            }
            select::down(col, row, ui); true
        }
        MouseEventKind::Drag(MouseButton::Left) => { select::drag(col, row, ui); true }
        // 单击（没拖过）才算点击链接：拖选不应把链接打开。
        MouseEventKind::Up(MouseButton::Left) => { if select::up(col, row, ui) { open_link(col, row, ui, tx); } true }
        MouseEventKind::ScrollUp => {
            select::clear(ui);
            if ui.panel.is_open() {
                if ui.panel.scroll == 0 { ui.want_repaint = true; }
                ui.panel.scroll = ui.panel.scroll.saturating_sub(WHEEL_STEP);
            }
            else {
                // 已经贴顶了还往上滚：对话流没得滚，终端可能把这一下吞成自己的滚动视图（露出进 rumi 前的主屏），
                // 记一次全量重写把视图拉回来；还在中段滚动时不动它（每帧全量重写会闪）。
                if ui.scroll_from_bottom.saturating_add(WHEEL_STEP) >= ui.scroll_max { ui.want_repaint = true; }
                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_add(WHEEL_STEP);
            }
            true
        }
        MouseEventKind::ScrollDown => {
            if ui.panel.is_open() { select::clear(ui); ui.panel.scroll = ui.panel.scroll.saturating_add(WHEEL_STEP); true }
            else if ui.scroll_from_bottom > 0 {
                select::clear(ui);
                if ui.scroll_from_bottom <= WHEEL_STEP { ui.want_repaint = true; }
                ui.scroll_from_bottom = ui.scroll_from_bottom.saturating_sub(WHEEL_STEP);
                true
            }
            // 已经贴底了还往下滚：同上，整屏重写把被终端滚走的视图拉回来。
            else { select::clear(ui); ui.want_repaint = true; true }
        }
        _ => false,
    }
}

/// 底栏通知徽标点击：展开/收起右侧通知面板（清单取自磁盘，看一眼不清零）。
fn open_notices(ui: &mut UiState) {
    if ui.panel.is_open() && ui.panel.target == detail::Target::Notices { ui.panel.close(); return; }
    if ui.screen_width < detail::MIN_TOTAL_WIDTH {
        ui.push_hint("窗口太窄，拉宽后才能打开侧边栏");
        return;
    }
    ui.set_notices(crate::notify::items());
    ui.panel.switch(detail::Target::Notices);
}

/// 底栏「后台 N」徽标点击：展开/收起右侧后台作业面板。
fn open_jobs(ui: &mut UiState) {
    if ui.panel.is_open() && ui.panel.target == detail::Target::Jobs { ui.panel.close(); return; }
    if ui.screen_width < detail::MIN_TOTAL_WIDTH {
        ui.push_hint("窗口太窄，拉宽后才能打开侧边栏");
        return;
    }
    if let Some(svc) = ui.jobs.as_ref() { ui.job_items = svc.snapshot(); }
    ui.panel.switch(detail::Target::Jobs);
}

fn maybe_summarize_reasoning(ui: &mut UiState, client: &rig::providers::openai::OpenAI, tx: &mpsc::UnboundedSender<AgentMsg>) {
    if !ui.running || ui.active_tool.is_some() || !ui.streaming.is_empty() || ui.reasoning_inflight { return; }
    let total = ui.reasoning.chars().count();
    if total.saturating_sub(ui.reasoning_sent_len) < 120 { return; }
    if ui.reasoning_last_at.is_some_and(|t| t.elapsed() < Duration::from_millis(2500)) { return; }
    let snippet: String = ui.reasoning.chars().rev().take(500).collect::<String>().chars().rev().collect();
    ui.reasoning_inflight = true;
    ui.reasoning_sent_len = total;
    ui.reasoning_last_at = Some(Instant::now());
    let seq = ui.reasoning_gen;
    let client = client.clone();
    let tx = tx.clone();
    let model = crate::models::think_model().to_string();
    tokio::spawn(async move {
        let prompt = format!("把下面这段思考片段概括成一句 6–14 字的中文进行中状态（如：核对流式事件字段）。只输出这一句短语，不加「正在」，不加引号、句号或解释。\n\n{snippet}");
        let req = rig_core::completion::CompletionRequest::new(prompt.as_str())
            .max_tokens(Some(32))
            .additional_params(serde_json::json!({"chat_template_kwargs": {"enable_thinking": false}}));
        let text = match tokio::time::timeout(Duration::from_secs(5), client.completion(&model).call(req)).await {
            Ok(Ok(resp)) => clean_think_summary(&resp.text()),
            _ => String::new(),
        };
        let _ = tx.send(AgentMsg::ReasoningSummary { seq, text });
    });
}

fn clean_think_summary(raw: &str) -> String {
    let s = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let s = s.trim_matches(['"', '\'', '“', '”', '「', '」', '*', '`']);
    let s = s.strip_prefix("正在").unwrap_or(s).trim();
    let s = s.trim_end_matches(['。', '.', '！', '？', '…', '：', ':']);
    if s.chars().count() < 3 { return String::new(); }
    if s.chars().count() <= 18 { s.to_string() } else { format!("{}…", s.chars().take(17).collect::<String>()) }
}

/// 网页交给系统浏览器；本地文档优先相对于来源目录解析。
fn open_link(col: u16, row: u16, ui: &mut UiState, tx: &mpsc::UnboundedSender<AgentMsg>) {
    let Some((raw, base_dir)) = ui.link_hits.iter()
        .find(|h| h.row == row && col >= h.col && col < h.end)
        .map(|h| (h.path.clone(), h.base_dir.clone())) else { return };
    // `rumi-choice` 选项：点一下就把链接文字当作下一句发出去，像 AVG 一样开始下一轮；
    // 选过的旧选项渲染时已不带目标，不再命中这里。
    if let Some(label) = links::choice_payload(&raw) {
        if ui.running { ui.push_hint("正在生成中，等这轮结束再点选项"); return; }
        ui.pending_choice = Some(label.to_string());
        return;
    }
    if links::web_url(&raw).is_some() {
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Err(err) = links::open_web(raw).await {
                let _ = tx.send(AgentMsg::BrowserOpenFailed(err));
            }
        });
        return;
    }
    // 贴进来的图（占位里的真文件名）：点开交给预览.app；缓存被清掉就说一声，不当死链接。
    let image = std::path::PathBuf::from(raw.as_ref());
    if links::is_image_path(&image) {
        if image.is_file() { links::open_in_preview(&image); } else { ui.push_hint("图片已不在（缓存已清）"); }
        return;
    }
    let path = base_dir.as_deref()
        .and_then(|dir| markdown::resolve_doc_target(&raw, dir))
        .or_else(|| markdown::resolve_doc_target(&raw, &ui.cwd));
    // 死路径（不存在或解析不到）不弹提示也不报错：渲染时本来就不该把它算成可点链接，
    // 兜这一道只是应付渲染后文件被删/移走的极端情形。
    let Some(path) = path else { return; };
    if ui.screen_width < detail::MIN_TOTAL_WIDTH {
        ui.push_hint("窗口太窄，拉宽后才能打开侧边栏");
        return;
    }
    ui.panel.switch(detail::Target::Doc(path));
}
