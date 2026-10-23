//! 会话事件循环：键盘、网络、任务完成都是 Note。主循环不 sync 等 Copilot。
//! Job：ask 入队，同时一个 inflight。断线把任务标成待重新指派，重连后重新 Say，等新 Job 再跑。
//! 不要对旧 job_id 发 Prog。完成回推：Prog 发回 hub，由房间汇合。/stop 才清队列。
//! 画面在同目录的部位文件里。这里不要加绘制。

use std::collections::{HashSet, VecDeque};
use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Frame;
use ratatui::Terminal;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::cli::ensure_hub;
use crate::copilot::{self, Ev, Opts};
use crate::intent::{self, Act};
use crate::protocol::{valid_name, ClientMsg, Hist, Phase, Scope, ServerMsg, RUMI, STOPPED};
use crate::theme::{self, Palette};
use crate::wire::{read_msg, write_msg};

mod composer;
mod frame;
mod login;
mod paint;
mod status;
mod suggest;
mod transcript;

use frame::draw;

const WHEEL: usize = 3;
const RECONNECT_MAX: u32 = 6;

pub struct ClientOpts {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub name: Option<String>,
    pub allow_tools: bool,
    pub accept_dm: bool,
    pub edit: bool,
    pub data: std::path::PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Login,
    Room,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginPick {
    Host,
    Custom,
}

#[derive(Clone, PartialEq, Eq)]
enum View {
    Room,
    Dm(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Human,
    Copilot,
    Sys,
}

#[derive(Clone)]
struct Bubble {
    job_id: Option<String>,
    scope: Scope,
    peer: Option<String>,
    kind: Kind,
    from: String,
    text: String,
    status: String,
    phase: Phase,
    ts: u64,
}

struct Inflight {
    cancel: watch::Sender<bool>,
    job: JobReq,
    gen: u64,
}

#[derive(Clone)]
struct JobReq {
    job_id: String,
    scope: Scope,
    asker: String,
    to: Option<String>,
    text: String,
    transcript: Vec<crate::protocol::Line>,
    edit: bool,
    rumi: bool,
    /// 断线挂起。job_id 已作废，必须重新 Say，等新 Job。不能拿它发 Prog。
    reissue: bool,
}

enum Note {
    Key(Event),
    Boot(
        Result<
            (
                tokio::net::tcp::OwnedReadHalf,
                tokio::net::tcp::OwnedWriteHalf,
            ),
            String,
        >,
    ),
    Srv(ServerMsg),
    Down(String),
    JobIdle(u64),
    Update(Result<(), String>),
}

struct UiState {
    pub name: String,
    pub peers: Vec<String>,
    pub view: View,
    pub bubbles: Vec<Bubble>,
    pub input: String,
    pub cursor: usize,
    pub scroll: usize,
    pub follow: bool,
    pub toast: String,
    pub accept_dm: bool,
    pub allow_tools: bool,
    pub queued: usize,
    pub spin: usize,
    pub unread: HashSet<String>,
    pub screen: Screen,
    pub login: String,
    pub login_cursor: usize,
    pub host_name: String,
    pub pick: LoginPick,
    pub busy: bool,
    pub view_h: u16,
    pub comp_i: usize,
    pub comp_key: String,
    pub stop_queued: bool,
    pub want_restart: bool,
    pub want_update: bool,
    pub want_reconnect: bool,
    pub palette: Palette,
    ask_marks: Vec<AskHit>,
    name_marks: Vec<NameHit>,
}

pub(super) struct AskHit {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub text: String,
}

pub(super) struct NameHit {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub name: String,
}

pub async fn run_client(opts: ClientOpts) -> io::Result<bool> {
    let mut term = RawTerm::enter()?;
    let (tx, mut rx) = mpsc::unbounded_channel::<Note>();
    let _keys = spawn_keys(tx.clone());
    let host_name = machine_name();
    let saved = if opts.name.is_some() {
        None
    } else {
        saved_name()
    };
    let pick = if saved.is_some() {
        LoginPick::Custom
    } else {
        LoginPick::Host
    };
    let login = opts.name.clone().unwrap_or(saved.unwrap_or_default());
    let login_cursor = login.chars().count();
    let mut ui = UiState {
        name: opts.name.clone().unwrap_or_default(),
        peers: Vec::new(),
        view: View::Room,
        bubbles: Vec::new(),
        input: String::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        accept_dm: opts.accept_dm,
        allow_tools: opts.allow_tools,
        queued: 0,
        spin: 0,
        unread: HashSet::new(),
        screen: Screen::Login,
        login,
        login_cursor,
        host_name,
        pick,
        busy: false,
        view_h: 1,
        comp_i: 0,
        comp_key: String::new(),
        stop_queued: false,
        want_restart: false,
        want_update: false,
        want_reconnect: false,
        palette: theme::load(),
        ask_marks: Vec::new(),
        name_marks: Vec::new(),
    };
    let mut net_tx: Option<mpsc::Sender<ClientMsg>> = None;
    let mut recon_fails: u32 = 0;
    let recon_gen = Arc::new(AtomicU64::new(0));
    let mut job_gen = 0u64;
    let mut reissue_wait: u32 = 0;
    let mut queue: VecDeque<JobReq> = VecDeque::new();
    let mut inflight: Option<Inflight> = None;
    let bin = copilot::which_bin();
    let cwd = copilot::cwd();
    let warm_bin = bin.clone();
    tokio::spawn(async move {
        let _ = copilot::warm(warm_bin, true).await;
    });
    let mut input_hist = InputHist::default();

    if opts.name.is_some() {
        ui.busy = true;
        spawn_boot(
            tx.clone(),
            opts.host.clone(),
            opts.port,
            opts.token.clone(),
            ui.login.clone(),
            opts.data.clone(),
            opts.edit,
        );
    }

    loop {
        term.draw(|f| draw(f, &mut ui))?;
        let thinking = ui
            .bubbles
            .iter()
            .any(|b| b.phase == Phase::Thinking && visible(b, &ui));
        let note = tokio::select! {
            biased;
            note = rx.recv() => note,
            _ = tokio::time::sleep(Duration::from_millis(80)), if thinking => {
                ui.spin = ui.spin.wrapping_add(1);
                continue;
            }
        };
        ui.spin = ui.spin.wrapping_add(1);
        let Some(note) = note else { break };
        match note {
            Note::Key(ev) => {
                if handle_key(
                    &mut ui,
                    ev,
                    &mut input_hist,
                    net_tx.as_ref(),
                    &mut inflight,
                    &tx,
                    &opts,
                ) {
                    break;
                }
                if ui.want_update {
                    ui.want_update = false;
                    ui.toast = "在编译".into();
                    spawn_update(tx.clone());
                }
                if ui.stop_queued {
                    if let Some(job) = inflight.take() {
                        let _ = job.cancel.send(true);
                    }
                    reject_queue(&mut queue, net_tx.as_ref());
                    reissue_wait = 0;
                    ui.queued = queue.len();
                    ui.stop_queued = false;
                }
                if ui.want_reconnect {
                    ui.want_reconnect = false;
                    if net_tx.is_some() {
                        ui.toast = "还连着".into();
                    } else if ui.screen == Screen::Room {
                        recon_fails = 0;
                        recon_gen.fetch_add(1, Ordering::SeqCst);
                        ui.toast = "重连中".into();
                        let who = if ui.name.is_empty() {
                            ui.login.clone()
                        } else {
                            ui.name.clone()
                        };
                        spawn_boot(
                            tx.clone(),
                            opts.host.clone(),
                            opts.port,
                            opts.token.clone(),
                            who,
                            opts.data.clone(),
                            opts.edit,
                        );
                    }
                }
            }
            Note::Boot(result) => {
                ui.busy = false;
                match result {
                    Ok((read, write)) => {
                        let again = ui.screen == Screen::Room && recon_fails > 0;
                        ui.screen = Screen::Room;
                        if ui.name.is_empty() {
                            ui.name = ui.login.clone();
                        } else {
                            ui.login = ui.name.clone();
                        }
                        save_name(&ui.name);
                        recon_fails = 0;
                        recon_gen.fetch_add(1, Ordering::SeqCst);
                        let (sx, sr) = mpsc::channel(64);
                        net_tx = Some(sx);
                        let notes = tx.clone();
                        tokio::spawn(net_loop(read, write, sr, notes));
                        let pump = pump_job(
                            &mut inflight,
                            &mut queue,
                            net_tx.as_ref(),
                            &tx,
                            CopilotLoc {
                                bin: &bin,
                                cwd: &cwd,
                            },
                            &mut job_gen,
                            &ui.name,
                        );
                        if pump.reissued {
                            reissue_wait = reissue_wait.saturating_add(1);
                        }
                        ui.queued = queue.len();
                        note_pump(&mut ui, &pump, again, true);
                    }
                    Err(e) => {
                        if ui.screen == Screen::Room {
                            let why = format!("重连失败: {e}");
                            schedule_reconnect(
                                &mut ui,
                                &mut recon_fails,
                                &recon_gen,
                                &tx,
                                &opts,
                                &why,
                            );
                        } else {
                            ui.screen = Screen::Login;
                            ui.toast = e;
                        }
                    }
                }
            }
            Note::Srv(msg) => {
                if let ServerMsg::Job {
                    job_id,
                    scope,
                    asker,
                    to,
                    text,
                    transcript,
                    edit,
                    rumi,
                } = msg
                {
                    let req = JobReq {
                        job_id,
                        scope,
                        asker,
                        to,
                        text,
                        transcript,
                        edit,
                        rumi,
                        reissue: false,
                    };
                    if req.scope == Scope::Dm && !ui.accept_dm {
                        if reissue_wait > 0 {
                            reissue_wait = reissue_wait.saturating_sub(1);
                            note_retry_fail(&mut ui, "未接受私信任务");
                        }
                        if let Some(net) = &net_tx {
                            let _ = net.try_send(prog(&req, Phase::Error, "未接受私信任务".into()));
                        }
                    } else if tracked(&inflight, &queue, &req.job_id) {
                        // 活着的 job_id 不再开第二轮。待重新指派的旧 id 不算。
                    } else if inflight.is_some() {
                        reissue_wait = reissue_wait.saturating_sub(1);
                        queue.push_back(req);
                        ui.queued = queue.len();
                    } else if let Some(net) = net_tx.clone() {
                        reissue_wait = reissue_wait.saturating_sub(1);
                        job_gen = job_gen.wrapping_add(1);
                        inflight = Some(start_job(req, net, tx.clone(), &bin, &cwd, true, job_gen));
                    }
                } else if let ServerMsg::Err { message } = msg {
                    if reissue_wait > 0 {
                        reissue_wait = reissue_wait.saturating_sub(1);
                        note_retry_fail(&mut ui, &message);
                    } else {
                        apply_server(&mut ui, ServerMsg::Err { message });
                    }
                } else {
                    apply_server(&mut ui, msg);
                }
            }
            Note::Down(why) => {
                if suspend(&mut inflight, &mut queue) {
                    reissue_wait = 0;
                }
                ui.queued = queue.len();
                let path = crate::log_err(&opts.data, &format!("连接断了: {why}"));
                let shown = format!("连接断了: {why}");
                for b in &mut ui.bubbles {
                    if matches!(b.phase, Phase::Thinking | Phase::Streaming) {
                        b.phase = Phase::Error;
                        if b.text.is_empty() {
                            b.text = shown.clone();
                        }
                        b.status.clear();
                    }
                }
                ui.bubbles.push(Bubble {
                    job_id: None,
                    scope: Scope::Room,
                    peer: None,
                    kind: Kind::Sys,
                    from: RUMI.into(),
                    text: format!("{shown} · {path}"),
                    status: String::new(),
                    phase: Phase::Done,
                    ts: crate::protocol::now_ms(),
                });
                ui.toast = format!("{shown} · {path}");
                net_tx = None;
                if !ui.want_restart {
                    let why = ui.toast.clone();
                    schedule_reconnect(&mut ui, &mut recon_fails, &recon_gen, &tx, &opts, &why);
                }
            }
            Note::Update(result) => match result {
                Ok(()) => {
                    ui.want_restart = true;
                    ui.toast = "编译好了，重启".into();
                    break;
                }
                Err(e) => ui.toast = e,
            },
            Note::JobIdle(gen) => {
                let stale = inflight.as_ref().is_some_and(|j| j.gen != gen);
                if inflight.as_ref().is_some_and(|j| j.gen == gen) {
                    inflight = None;
                }
                if !stale {
                    let pump = pump_job(
                        &mut inflight,
                        &mut queue,
                        net_tx.as_ref(),
                        &tx,
                        CopilotLoc {
                            bin: &bin,
                            cwd: &cwd,
                        },
                        &mut job_gen,
                        &ui.name,
                    );
                    if pump.reissued {
                        reissue_wait = reissue_wait.saturating_add(1);
                    }
                    note_pump(&mut ui, &pump, false, false);
                }
                ui.queued = queue.len();
            }
        }
    }
    Ok(ui.want_restart)
}

#[derive(Default)]
struct InputHist {
    items: Vec<String>,
    pos: Option<usize>,
}

fn handle_key(
    ui: &mut UiState,
    ev: Event,
    hist: &mut InputHist,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
    notes: &mpsc::UnboundedSender<Note>,
    opts: &ClientOpts,
) -> bool {
    match ev {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key_quit(&key) && ui.screen == Screen::Login {
                return true;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                if inflight.is_some() || ui.queued > 0 {
                    stop_job(inflight);
                    ui.stop_queued = true;
                    ui.toast = "停止".into();
                    return false;
                }
                return true;
            }
            match ui.screen {
                Screen::Login => login_key(ui, key, notes, opts),
                Screen::Room => room_key(ui, key, &mut hist.items, &mut hist.pos, net_tx, inflight),
            }
        }
        Event::Mouse(mouse) => {
            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                if !hand_error(ui, net_tx, mouse.column, mouse.row) {
                    click_name(ui, mouse.column, mouse.row);
                }
            }
            wheel(ui, mouse.kind);
            false
        }
        Event::Resize(_, _) => false,
        _ => false,
    }
}

fn login_key(
    ui: &mut UiState,
    key: KeyEvent,
    notes: &mpsc::UnboundedSender<Note>,
    opts: &ClientOpts,
) -> bool {
    if ui.busy {
        return false;
    }
    match key.code {
        KeyCode::Enter => {
            let name = match ui.pick {
                LoginPick::Host => ui.host_name.clone(),
                LoginPick::Custom => ui.login.trim().to_string(),
            };
            if name == RUMI {
                ui.toast = "rumi 是系统角色".into();
                return false;
            }
            if !valid_name(&name) {
                ui.toast = "名字 1-24，不能有空格或 /".into();
                return false;
            }
            ui.login = name.clone();
            ui.login_cursor = name.chars().count();
            ui.busy = true;
            ui.toast.clear();
            spawn_boot(
                notes.clone(),
                opts.host.clone(),
                opts.port,
                opts.token.clone(),
                name,
                opts.data.clone(),
                opts.edit,
            );
        }
        KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
            let next = if ui.pick == LoginPick::Host {
                LoginPick::Custom
            } else {
                LoginPick::Host
            };
            if next == LoginPick::Custom && ui.login.is_empty() {
                ui.login = ui.host_name.clone();
                ui.login_cursor = ui.login.chars().count();
            }
            ui.pick = next;
            ui.toast.clear();
        }
        KeyCode::Backspace if ui.pick == LoginPick::Custom => {
            del_before(&mut ui.login, &mut ui.login_cursor)
        }
        KeyCode::Left if ui.pick == LoginPick::Custom => {
            ui.login_cursor = ui.login_cursor.saturating_sub(1)
        }
        KeyCode::Right if ui.pick == LoginPick::Custom => {
            ui.login_cursor = (ui.login_cursor + 1).min(ui.login.chars().count());
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            if ui.pick == LoginPick::Host {
                ui.pick = LoginPick::Custom;
                ui.login.clear();
                ui.login_cursor = 0;
            }
            insert_at(&mut ui.login, &mut ui.login_cursor, c);
        }
        _ => {}
    }
    false
}

fn room_key(
    ui: &mut UiState,
    key: KeyEvent,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    match key.code {
        KeyCode::Enter => {
            sync_comp(ui);
            if let Some(hit) = pending_completion(ui) {
                let submit_now = !hit.replace.ends_with(' ') && hits(ui).len() == 1;
                apply_hit(ui, &hit);
                if !submit_now {
                    return false;
                }
            }
            let text = std::mem::take(&mut ui.input);
            ui.cursor = 0;
            *hist_pos = None;
            let text = text.trim().to_string();
            if text.is_empty() {
                return false;
            }
            history.push(text.clone());
            if handle_cmd(ui, &text, net_tx, inflight) {
                return true;
            }
        }
        KeyCode::Tab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            sync_comp(ui);
            if let Some(hit) = selected(ui) {
                apply_hit(ui, &hit);
            }
        }
        KeyCode::BackTab => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = if ui.comp_i == 0 { n - 1 } else { ui.comp_i - 1 };
            }
        }
        KeyCode::Backspace => del_before(&mut ui.input, &mut ui.cursor),
        KeyCode::Delete => del_at(&mut ui.input, &mut ui.cursor),
        KeyCode::Left => ui.cursor = ui.cursor.saturating_sub(1),
        KeyCode::Right => ui.cursor = (ui.cursor + 1).min(ui.input.chars().count()),
        KeyCode::Home => ui.cursor = 0,
        KeyCode::End => ui.cursor = ui.input.chars().count(),
        KeyCode::Up => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = if ui.comp_i == 0 { n - 1 } else { ui.comp_i - 1 };
            } else {
                recall(ui, history, hist_pos, true);
            }
        }
        KeyCode::Down => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = (ui.comp_i + 1) % n;
            } else {
                recall(ui, history, hist_pos, false);
            }
        }
        KeyCode::PageUp => scroll_by(ui, ui.view_h.max(1) as usize, true),
        KeyCode::PageDown => scroll_by(ui, ui.view_h.max(1) as usize, false),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let bytes = byte_at(&ui.input, ui.cursor);
            ui.input.replace_range(..bytes, "");
            ui.cursor = 0;
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => delete_word(ui),
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            let bytes = byte_at(&ui.input, ui.cursor);
            ui.input.truncate(bytes);
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => ui.cursor = 0,
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            ui.cursor = ui.input.chars().count()
        }
        KeyCode::Esc => {
            stop_job(inflight);
            ui.toast = "停止".into();
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_at(&mut ui.input, &mut ui.cursor, c);
            *hist_pos = None;
        }
        _ => {}
    }
    false
}

fn handle_cmd(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    if let Some(rest) = text.strip_prefix('/') {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().unwrap_or("").trim();
        match cmd {
            "quit" | "q" => return true,
            "allow-all" => {
                ui.allow_tools = true;
                copilot::reset();
                let bin = copilot::which_bin();
                tokio::spawn(async move {
                    let _ = copilot::warm(bin, true).await;
                });
                ui.toast = "已完全授权，可改文件".into();
            }
            "update" => ui.want_update = true,
            "restart" => {
                ui.want_restart = true;
                return true;
            }
            "msg" => match split_name(arg) {
                Some((name, body)) if !body.is_empty() => send_dm(net_tx, &name, body, false),
                _ => ui.toast = "用法 /msg 名字 内容".into(),
            },
            "open" => {
                if arg.is_empty() || !valid_name(arg) {
                    ui.toast = "用法 /open 名字".into();
                } else {
                    ui.view = View::Dm(arg.to_string());
                    ui.unread.remove(arg);
                    ui.follow = true;
                    ui.scroll = 0;
                }
            }
            "room" => {
                ui.view = View::Room;
                ui.follow = true;
                ui.scroll = 0;
            }
            "stop" => {
                stop_job(inflight);
                ui.stop_queued = true;
                ui.toast = "停止".into();
            }
            "reconnect" => ui.want_reconnect = true,
            "grant" | "revoke" => {
                if !valid_name(arg) {
                    ui.toast = format!("用法 /{cmd} 名字");
                } else if let Some(tx) = net_tx {
                    let _ = tx.try_send(ClientMsg::Grant {
                        name: arg.to_string(),
                        on: cmd == "grant",
                    });
                }
            }
            "name" => {
                if arg == RUMI {
                    ui.toast = "rumi 是系统角色".into();
                } else if !valid_name(arg) {
                    ui.toast = "用法 /name 新名字".into();
                } else if let Some(tx) = net_tx {
                    let _ = tx.try_send(ClientMsg::Rename {
                        name: arg.to_string(),
                    });
                }
            }
            "help" => ui.toast = "/stop 停下  /reconnect 重连  /update 编译重启".into(),
            _ => ui.toast = format!("未知命令 /{cmd}"),
        }
        return false;
    }
    if let Some(route) = agent_route(ui, text) {
        match route {
            AgentRoute::Bad(msg) => ui.toast = msg,
            AgentRoute::Mine(body) => send_ask(net_tx, &body, None),
            AgentRoute::Peer(to, body) => send_ask(net_tx, &body, Some(&to)),
            AgentRoute::Rumi(body) => send_ask(net_tx, &body, Some(RUMI)),
        }
        return false;
    }
    send_current(ui, net_tx, text, false);
    false
}

enum AgentRoute {
    Mine(String),
    Peer(String, String),
    Rumi(String),
    Bad(String),
}

fn agent_route(ui: &UiState, text: &str) -> Option<AgentRoute> {
    let hit = find_mention(ui, text)?;
    if hit.token == RUMI {
        let body = mention_body(text, hit.start, hit.end);
        if body.is_empty() {
            return Some(AgentRoute::Bad("用法 @rumi 内容".into()));
        }
        return Some(AgentRoute::Rumi(body));
    }
    if !hit.mine && !ui.peers.iter().any(|p| p == &hit.token) {
        return Some(AgentRoute::Bad(format!("{} 不在线", hit.token)));
    }
    let body = mention_body(text, hit.start, hit.end);
    if body.is_empty() {
        return Some(AgentRoute::Bad(format!("用法 @{} 内容", hit.token)));
    }
    if hit.mine {
        Some(AgentRoute::Mine(body))
    } else {
        Some(AgentRoute::Peer(hit.token, body))
    }
}

struct Mention {
    token: String,
    start: usize,
    end: usize,
    mine: bool,
}

fn find_mention(ui: &UiState, text: &str) -> Option<Mention> {
    let mut names = vec!["copilot".to_string(), RUMI.to_string(), ui.name.clone()];
    names.extend(ui.peers.iter().cloned());
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();

    let mut i = 0;
    while i < text.len() {
        let rel = text[i..].find('@')?;
        let at = i + rel;
        if !lead_boundary(text, at) {
            i = at + 1;
            continue;
        }
        let after = &text[at + 1..];
        if let Some(name) = names
            .iter()
            .find(|n| after.starts_with(n.as_str()) && trail_boundary(text, at + 1 + n.len()))
        {
            return Some(Mention {
                mine: name == "copilot" || name == &ui.name,
                end: skip_punct(text, at + 1 + name.len()),
                token: name.clone(),
                start: at,
            });
        }
        if token_start(text, at) {
            let token = after.split(char::is_whitespace).next().unwrap_or("");
            if !token.is_empty() && !token.contains('/') && valid_name(token) {
                return Some(Mention {
                    end: at + 1 + token.len(),
                    token: token.to_string(),
                    start: at,
                    mine: false,
                });
            }
        }
        i = at + 1;
    }
    None
}

fn mention_body(text: &str, start: usize, end: usize) -> String {
    let before = text[..start].trim();
    let after = text[end..].trim();
    match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_string(),
        (_, true) => before.to_string(),
        _ => format!("{before} {after}"),
    }
}

fn lead_boundary(text: &str, at: usize) -> bool {
    at == 0 || !name_cont(text[..at].chars().next_back().unwrap())
}

fn trail_boundary(text: &str, end: usize) -> bool {
    end >= text.len() || !name_cont(text[end..].chars().next().unwrap())
}

fn token_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().unwrap().is_whitespace()
}

fn name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

fn skip_punct(text: &str, mut end: usize) -> usize {
    while end < text.len() {
        let ch = text[end..].chars().next().unwrap();
        if "，。！？、,.!?:：;；".contains(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// 普通聊天不看 inflight。任务在后台跑，完成再由 Prog 汇合。
fn send_current(ui: &UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, text: &str, ask: bool) {
    let Some(tx) = net_tx else {
        return;
    };
    let msg = match &ui.view {
        View::Room => ClientMsg::Say {
            text: text.into(),
            ask,
            runner: None,
        },
        View::Dm(peer) => ClientMsg::Dm {
            to: peer.clone(),
            text: text.into(),
            ask,
        },
    };
    let _ = tx.try_send(msg);
}

fn hand_error(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, col: u16, row: u16) -> bool {
    if ui.screen != Screen::Room {
        return false;
    }
    let Some(text) = ui
        .ask_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.text.clone())
    else {
        return false;
    };
    if net_tx.is_none() {
        ui.toast = "还没连上".into();
        return true;
    }
    send_ask(net_tx, &text, Some(RUMI));
    ui.toast = "已丢给 rumi".into();
    ui.follow = true;
    ui.scroll = 0;
    true
}

fn click_name(ui: &mut UiState, col: u16, row: u16) {
    if ui.screen != Screen::Room {
        return;
    }
    let Some(name) = ui
        .name_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.name.clone())
    else {
        return;
    };
    insert_mention(ui, &name);
}

fn insert_mention(ui: &mut UiState, name: &str) {
    if name.is_empty() {
        return;
    }
    if let Some(Slot::At { start, end, .. }) = slot(&ui.input, ui.cursor) {
        apply_hit(
            ui,
            &Hit {
                show: format!("@{name}"),
                hint: "",
                replace: format!("@{name} "),
                start,
                end,
            },
        );
        return;
    }
    let chars: Vec<char> = ui.input.chars().collect();
    let cursor = ui.cursor.min(chars.len());
    let lead = cursor > 0 && !chars[cursor - 1].is_whitespace();
    let tail = cursor == chars.len() || !chars[cursor].is_whitespace();
    let mut piece = String::new();
    if lead {
        piece.push(' ');
    }
    piece.push('@');
    piece.push_str(name);
    if tail {
        piece.push(' ');
    }
    let at = byte_at(&ui.input, cursor);
    ui.input.insert_str(at, &piece);
    ui.cursor = cursor + piece.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
}

fn send_ask(net_tx: Option<&mpsc::Sender<ClientMsg>>, text: &str, runner: Option<&str>) {
    let Some(tx) = net_tx else {
        return;
    };
    let _ = tx.try_send(ClientMsg::Say {
        text: text.into(),
        ask: true,
        runner: runner.map(str::to_string),
    });
}

fn send_dm(net_tx: Option<&mpsc::Sender<ClientMsg>>, to: &str, text: &str, ask: bool) {
    let Some(tx) = net_tx else {
        return;
    };
    let _ = tx.try_send(ClientMsg::Dm {
        to: to.into(),
        text: text.into(),
        ask,
    });
}

fn split_name(arg: &str) -> Option<(String, &str)> {
    let arg = arg.trim();
    let (name, rest) = arg.split_once(char::is_whitespace)?;
    if valid_name(name) {
        Some((name.to_string(), rest.trim()))
    } else {
        None
    }
}

fn stop_job(inflight: &mut Option<Inflight>) {
    if let Some(job) = inflight.as_ref() {
        let _ = job.cancel.send(true);
    }
}

fn reject_queue(queue: &mut VecDeque<JobReq>, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(tx) = net else {
        queue.clear();
        return;
    };
    for job in queue.drain(..) {
        // 待重新指派的旧 id 已经作废，Prog 会被 hub 丢掉。/stop 只清本地队列。
        if job.reissue || job.job_id.is_empty() {
            continue;
        }
        let _ = tx.try_send(prog(&job, Phase::Error, STOPPED.into()));
    }
}

fn key_quit(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')
}

fn spawn_boot(
    tx: mpsc::UnboundedSender<Note>,
    host: String,
    port: u16,
    token: String,
    name: String,
    data: std::path::PathBuf,
    editor: bool,
) {
    tokio::spawn(async move {
        let result = dial(&host, port, &token, name, &data, editor).await;
        let _ = tx.send(Note::Boot(result));
    });
}

fn backoff_ms(fails: u32) -> u64 {
    let shift = fails.saturating_sub(1).min(5);
    200u64.saturating_mul(1u64 << shift)
}

fn schedule_reconnect(
    ui: &mut UiState,
    fails: &mut u32,
    gen: &Arc<AtomicU64>,
    notes: &mpsc::UnboundedSender<Note>,
    opts: &ClientOpts,
    why: &str,
) {
    *fails += 1;
    if *fails > RECONNECT_MAX {
        ui.toast = format!("{why} · 不再重连");
        return;
    }
    ui.toast = format!("{why} · 重连中");
    let wait = Duration::from_millis(backoff_ms(*fails));
    let mine = gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen = gen.clone();
    let notes = notes.clone();
    let host = opts.host.clone();
    let port = opts.port;
    let token = opts.token.clone();
    let data = opts.data.clone();
    let editor = opts.edit;
    let who = if ui.name.is_empty() {
        ui.login.clone()
    } else {
        ui.name.clone()
    };
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let result = dial(&host, port, &token, who, &data, editor).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let _ = notes.send(Note::Boot(result));
    });
}

async fn dial(
    host: &str,
    port: u16,
    token: &str,
    name: String,
    data: &std::path::Path,
    editor: bool,
) -> Result<
    (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ),
    String,
> {
    ensure_hub(host, port, token, data).await?;
    let sock = TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    let _ = sock.set_nodelay(true);
    let (r, mut w) = sock.into_split();
    write_msg(
        &mut w,
        &ClientMsg::Join {
            name,
            token: token.to_string(),
            agent: true,
            editor,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok((r, w))
}

async fn net_loop(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    mut rx: mpsc::Receiver<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
) {
    let why = loop {
        tokio::select! {
            biased;
            msg = rx.recv() => {
                match msg {
                    Some(msg) => {
                        if let Err(e) = write_msg(&mut write, &msg).await {
                            break format!("写出失败 ({e})");
                        }
                    }
                    None => return,
                }
            }
            incoming = read_msg::<ServerMsg>(&mut read) => {
                match incoming {
                    Ok(msg) => {
                        if notes.send(Note::Srv(msg)).is_err() {
                            return;
                        }
                    }
                    Err(e) => break read_why(&e),
                }
            }
        }
    };
    let _ = notes.send(Note::Down(why));
}

fn read_why(e: &std::io::Error) -> String {
    let kind = match e.kind() {
        std::io::ErrorKind::UnexpectedEof => "hub 关掉了连接",
        std::io::ErrorKind::ConnectionReset => "连接被重置",
        std::io::ErrorKind::ConnectionAborted => "连接被中止",
        std::io::ErrorKind::TimedOut => "读超时",
        std::io::ErrorKind::InvalidData => "帧坏了",
        _ => "读失败",
    };
    format!("{kind} ({e})")
}

fn spawn_update(notes: mpsc::UnboundedSender<Note>) {
    let Some(root) = workspace_root() else {
        let _ = notes.send(Note::Update(Err("找不到 Cargo.toml".into())));
        return;
    };
    let release = std::env::current_exe().ok().is_some_and(|p| {
        p.components().any(|c| c.as_os_str() == "release")
            && p.components().any(|c| c.as_os_str() == "target")
    });
    tokio::spawn(async move {
        let mut cmd = tokio::process::Command::new("cargo");
        cmd.arg("build")
            .current_dir(&root)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        if release {
            cmd.arg("--release");
        }
        let msg = match cmd.output().await {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(tail_line(&out.stderr)),
            Err(e) => Err(format!("编译失败: {e}")),
        };
        let _ = notes.send(Note::Update(msg));
    });
}

fn workspace_root() -> Option<std::path::PathBuf> {
    let mut starts = vec![copilot::cwd()];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            starts.push(dir.to_path_buf());
        }
    }
    for start in starts {
        let mut dir = start;
        for _ in 0..8 {
            if dir.join("Cargo.toml").is_file() {
                return Some(dir);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    None
}

fn tail_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("编译失败");
    let t = line.trim();
    t.chars().take(80).collect()
}

fn park_job(inflight: &mut Option<Inflight>, queue: &mut VecDeque<JobReq>) -> bool {
    let Some(cur) = inflight.take() else {
        return false;
    };
    let _ = cur.cancel.send(true);
    let mut job = cur.job;
    mark_reissue(&mut job);
    queue.push_front(job);
    true
}

/// 断线：inflight 放回队首，队列里已有的任务也改成待重新指派。与 /stop 清队列不同。
fn suspend(inflight: &mut Option<Inflight>, queue: &mut VecDeque<JobReq>) -> bool {
    let parked = park_job(inflight, queue);
    let pending = queue.iter().any(|job| !job.reissue);
    for job in queue.iter_mut() {
        mark_reissue(job);
    }
    parked || pending
}

fn mark_reissue(job: &mut JobReq) {
    job.reissue = true;
    job.job_id.clear();
}

fn next_retry(
    inflight: &Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    online: bool,
) -> Option<JobReq> {
    if inflight.is_some() || !online {
        return None;
    }
    // 待重新指派的不能当活 job 启动，否则会对已作废的 id 发 Prog。
    if queue.front().is_some_and(|job| job.reissue) {
        return None;
    }
    queue.pop_front()
}

fn tracked(inflight: &Option<Inflight>, queue: &VecDeque<JobReq>, id: &str) -> bool {
    let live = |job: &JobReq| !job.reissue && !job.job_id.is_empty() && job.job_id == id;
    inflight.as_ref().is_some_and(|j| live(&j.job)) || queue.iter().any(live)
}

fn reconnect_toast(again: bool, resumed: bool) -> String {
    match (again, resumed) {
        (true, true) => "已重连 · 断线任务已重试".into(),
        (true, false) => "已重连".into(),
        (false, true) => "断线任务已重试".into(),
        _ => String::new(),
    }
}

fn retry_fail(why: &str) -> String {
    format!("断线任务重试失败: {why}")
}

struct Pump {
    reissued: bool,
    failed: Option<String>,
}

fn note_retry_fail(ui: &mut UiState, why: &str) {
    let text = retry_fail(why);
    ui.toast = text.clone();
    ui.bubbles.push(Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text,
        status: String::new(),
        phase: Phase::Done,
        ts: crate::protocol::now_ms(),
    });
}

fn note_pump(ui: &mut UiState, pump: &Pump, again: bool, always: bool) {
    if let Some(why) = &pump.failed {
        let fail = retry_fail(why);
        ui.toast = if again {
            format!("已重连 · {fail}")
        } else {
            fail
        };
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: ui.toast.clone(),
            status: String::new(),
            phase: Phase::Done,
            ts: crate::protocol::now_ms(),
        });
        return;
    }
    if always || again || pump.reissued {
        ui.toast = reconnect_toast(again, pump.reissued);
    }
}

/// 等价的重新申请。asker 必须是自己，否则协议里伪造不了发起人。
fn reissue_msg(job: &JobReq, name: &str) -> Result<ClientMsg, String> {
    if job.text.trim().is_empty() {
        return Err("任务内容是空的".into());
    }
    if job.asker != name {
        return Err("不是你发起的，需要对方重试".into());
    }
    match job.scope {
        Scope::Room if job.rumi => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: Some(RUMI.into()),
        }),
        Scope::Room => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: None,
        }),
        Scope::Dm => {
            let Some(to) = job.to.clone().filter(|to| !to.is_empty()) else {
                return Err("私信对象丢了".into());
            };
            Ok(ClientMsg::Dm {
                to,
                text: job.text.clone(),
                ask: true,
            })
        }
    }
}

struct CopilotLoc<'a> {
    bin: &'a std::path::Path,
    cwd: &'a std::path::Path,
}

fn pump_job(
    inflight: &mut Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    loc: CopilotLoc<'_>,
    job_gen: &mut u64,
    name: &str,
) -> Pump {
    if inflight.is_some() || net.is_none() {
        return Pump {
            reissued: false,
            failed: None,
        };
    }
    if let Some(job) = queue.pop_front_if(|job| job.reissue) {
        let msg = match reissue_msg(&job, name) {
            Ok(msg) => msg,
            Err(why) => {
                return Pump {
                    reissued: false,
                    failed: Some(why),
                }
            }
        };
        // 只发 Say/Dm。等 ServerMsg::Job 再 start_job。不要对旧 id Prog。
        if net.unwrap().try_send(msg).is_err() {
            queue.push_front(job);
            return Pump {
                reissued: false,
                failed: Some("发不出去".into()),
            };
        }
        return Pump {
            reissued: true,
            failed: None,
        };
    }
    let Some(job) = next_retry(inflight, queue, true) else {
        return Pump {
            reissued: false,
            failed: None,
        };
    };
    let net = net.cloned().expect("online");
    *job_gen = job_gen.wrapping_add(1);
    let gen = *job_gen;
    *inflight = Some(start_job(
        job,
        net,
        notes.clone(),
        loc.bin,
        loc.cwd,
        true,
        gen,
    ));
    Pump {
        reissued: false,
        failed: None,
    }
}

fn start_job(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    allow_tools: bool,
    gen: u64,
) -> Inflight {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    tokio::spawn(async move {
        if job.rumi {
            run_rumi(job, net, bin, cwd, cancel_rx).await;
        } else {
            run_plain(job, net, bin, cwd, allow_tools, cancel_rx).await;
        }
        let _ = notes.send(Note::JobIdle(gen));
    });
    Inflight {
        cancel,
        job: kept,
        gen,
    }
}

async fn run_plain(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    allow_tools: bool,
    cancel: watch::Receiver<bool>,
) {
    let _ = net
        .send(prog(&job, Phase::Thinking, "正在接通中".into()))
        .await;
    let opts = Opts {
        bin,
        cwd,
        prompt: copilot::prompt_for(
            job.scope,
            &job.asker,
            &job.text,
            &job.transcript,
            allow_tools,
            false,
        ),
    };
    finish(&net, &job, drive(&net, &job, opts, cancel, true).await).await;
}

async fn run_rumi(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
) {
    if !intent::needs_confirm(intent::parse(&job.text)) {
        let _ = net
            .send(prog(&job, Phase::Thinking, "正在接通中".into()))
            .await;
        let opts = Opts {
            bin,
            cwd,
            prompt: copilot::rumi_chat_prompt(&job.asker, &job.text, &job.transcript),
        };
        finish(&net, &job, drive(&net, &job, opts, cancel, true).await).await;
        return;
    }
    let _ = net
        .send(prog(&job, Phase::Thinking, "正在判断中".into()))
        .await;
    let raw = match drive(
        &net,
        &job,
        Opts {
            bin: bin.clone(),
            cwd: cwd.clone(),
            prompt: copilot::classify_prompt(&job.asker, &job.text),
        },
        cancel.clone(),
        false,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
    match intent::decide(&raw, job.edit, &job.asker) {
        Act::Reply(text) => finish(&net, &job, Ok(text)).await,
        Act::Edit { ack } => {
            if net
                .send(ClientMsg::Rumi {
                    to: job.asker.clone(),
                    text: ack,
                })
                .await
                .is_err()
            {
                finish(&net, &job, Err("回复没发出去".into())).await;
                return;
            }
            let _ = net
                .send(prog(&job, Phase::Thinking, "正在改编辑器中".into()))
                .await;
            let edited = drive(
                &net,
                &job,
                Opts {
                    bin,
                    cwd,
                    prompt: copilot::prompt_for(
                        job.scope,
                        &job.asker,
                        &job.text,
                        &job.transcript,
                        true,
                        true,
                    ),
                },
                cancel,
                true,
            )
            .await;
            let notice = match &edited {
                Ok(summary) => Some(intent::done_notice(&job.asker, summary)),
                Err(e) if e.as_str() != STOPPED => Some(intent::fail_notice(&job.asker, e)),
                Err(_) => None,
            };
            finish(&net, &job, edited).await;
            if let Some(text) = notice {
                let _ = net
                    .send(ClientMsg::Rumi {
                        to: job.asker.clone(),
                        text,
                    })
                    .await;
            }
        }
    }
}

async fn drive(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    opts: Opts,
    cancel: watch::Receiver<bool>,
    stream: bool,
) -> Result<String, String> {
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let net2 = net.clone();
    let meta = job.clone();
    let forward = async move {
        while let Some(ev) = ev_rx.recv().await {
            if !stream {
                continue;
            }
            let (phase, text) = match ev {
                Ev::Status(s) => (Phase::Thinking, s),
                Ev::Delta(s) => (Phase::Streaming, s),
                Ev::Replace(s) => (Phase::Replace, s),
                Ev::Note(s) => (Phase::Note, s),
            };
            let _ = net2.send(prog(&meta, phase, text)).await;
        }
    };
    let (res, _) = tokio::join!(copilot::run(opts, ev_tx, cancel), forward);
    res
}

async fn finish(net: &mpsc::Sender<ClientMsg>, job: &JobReq, res: Result<String, String>) {
    let (phase, text) = match res {
        Ok(text) => (Phase::Done, text),
        Err(e) => (Phase::Error, e),
    };
    let _ = net.send(prog(job, phase, text)).await;
}

fn prog(job: &JobReq, phase: Phase, text: String) -> ClientMsg {
    ClientMsg::Prog {
        job_id: job.job_id.clone(),
        scope: job.scope,
        asker: job.asker.clone(),
        to: job.to.clone(),
        phase,
        text,
    }
}

fn seen_hist(ui: &UiState, item: &Hist) -> bool {
    match item {
        Hist::Msg { id, .. } => ui.bubbles.iter().any(|b| b.job_id.as_deref() == Some(id)),
        Hist::Sys { text, ts } => ui
            .bubbles
            .iter()
            .any(|b| b.kind == Kind::Sys && b.ts == *ts && b.text == *text),
        Hist::Prog {
            job_id,
            phase,
            text,
            ts,
            ..
        } => ui.bubbles.iter().any(|b| {
            b.job_id.as_deref() == Some(job_id.as_str())
                && b.phase == *phase
                && b.ts == *ts
                && b.text == *text
        }),
    }
}

fn apply_server(ui: &mut UiState, msg: ServerMsg) {
    match msg {
        ServerMsg::Ok {
            name,
            peers,
            room,
            dm,
            ..
        } => {
            ui.name = name;
            ui.peers = peers;
            for item in room {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
            for item in dm {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
        }
        ServerMsg::Err { message } => ui.toast = message,
        ServerMsg::Presence { peers, .. } => {
            ui.peers = peers;
        }
        ServerMsg::Name { name } => {
            let old = std::mem::replace(&mut ui.name, name.clone());
            if !old.is_empty() {
                for b in &mut ui.bubbles {
                    if b.from == old {
                        b.from = name.clone();
                    }
                }
            }
            ui.login = name.clone();
            save_name(&name);
            ui.toast = format!("已改名为 {name}");
        }
        ServerMsg::Sys { text, ts } => ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text,
            status: String::new(),
            phase: Phase::Done,
            ts,
        }),
        ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => {
            let peer = dm_peer(&ui.name, scope, &from, to.as_deref());
            note_unread(ui, scope, peer.as_deref());
            ui.bubbles.push(Bubble {
                job_id: Some(id),
                scope,
                peer,
                kind: Kind::Human,
                from,
                text,
                status: String::new(),
                phase: Phase::Done,
                ts,
            });
        }
        ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } => {
            let peer = match scope {
                Scope::Room => None,
                Scope::Dm => Some(if ui.name == runner {
                    asker.clone()
                } else {
                    runner.clone()
                }),
            };
            let _ = to;
            note_unread(ui, scope, peer.as_deref());
            if phase == Phase::Note {
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                place_bubble(
                    ui,
                    Bubble {
                        job_id: Some(job_id),
                        scope,
                        peer,
                        kind: Kind::Copilot,
                        from: runner,
                        text: text.to_string(),
                        status: String::new(),
                        phase: Phase::Done,
                        ts,
                    },
                );
                return;
            }
            if let Some(b) = ui
                .bubbles
                .iter_mut()
                .rev()
                .find(|b| b.job_id.as_deref() == Some(job_id.as_str()))
            {
                match phase {
                    Phase::Thinking => {
                        b.phase = Phase::Thinking;
                        b.status = text;
                    }
                    Phase::Streaming => {
                        b.phase = Phase::Streaming;
                        b.text.push_str(&text);
                    }
                    Phase::Replace => {
                        b.phase = Phase::Streaming;
                        b.text = text;
                    }
                    Phase::Done => {
                        b.phase = Phase::Done;
                        if !text.is_empty() {
                            b.text = text;
                        }
                        b.status.clear();
                    }
                    Phase::Error => {
                        b.phase = Phase::Error;
                        b.text = text;
                        b.status.clear();
                    }
                    Phase::Note => {}
                }
            } else {
                let bubble = Bubble {
                    job_id: Some(job_id),
                    scope,
                    peer,
                    kind: Kind::Copilot,
                    from: runner,
                    text: if phase == Phase::Thinking {
                        String::new()
                    } else {
                        text.clone()
                    },
                    status: if phase == Phase::Thinking {
                        text
                    } else {
                        String::new()
                    },
                    phase,
                    ts,
                };
                if phase == Phase::Done {
                    place_bubble(ui, bubble);
                } else {
                    ui.bubbles.push(bubble);
                }
            }
        }
        ServerMsg::Job { .. } => {}
    }
}

fn place_bubble(ui: &mut UiState, bubble: Bubble) {
    let live = ui.bubbles.iter().rposition(|b| {
        b.kind == Kind::Copilot
            && b.scope == bubble.scope
            && b.from == bubble.from
            && matches!(b.phase, Phase::Thinking | Phase::Streaming)
    });
    if let Some(i) = live {
        ui.bubbles.insert(i, bubble);
    } else {
        ui.bubbles.push(bubble);
    }
}

fn apply_hist(ui: &mut UiState, item: Hist) {
    match item {
        Hist::Sys { text, ts } => apply_server(ui, ServerMsg::Sys { text, ts }),
        Hist::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::Msg {
                id,
                scope,
                from,
                to,
                text,
                ts,
            },
        ),
        Hist::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::Prog {
                job_id,
                scope,
                asker,
                runner,
                to,
                phase,
                text,
                ts,
            },
        ),
    }
}

fn dm_peer(me: &str, scope: Scope, from: &str, to: Option<&str>) -> Option<String> {
    if scope != Scope::Dm {
        return None;
    }
    Some(if from == me {
        to.unwrap_or("").to_string()
    } else {
        from.to_string()
    })
}

fn note_unread(ui: &mut UiState, scope: Scope, peer: Option<&str>) {
    if scope != Scope::Dm {
        return;
    }
    let Some(peer) = peer else { return };
    if peer.is_empty() {
        return;
    }
    let viewing = matches!(&ui.view, View::Dm(p) if p == peer);
    if !viewing {
        ui.unread.insert(peer.to_string());
        ui.toast = format!("私信 · {peer}");
    }
}

fn visible(b: &Bubble, ui: &UiState) -> bool {
    match &ui.view {
        View::Room => b.scope == Scope::Room,
        View::Dm(peer) => b.scope == Scope::Dm && b.peer.as_deref() == Some(peer.as_str()),
    }
}

fn machine_name() -> String {
    let raw = cmd_trim("scutil", &["--get", "ComputerName"])
        .or_else(|| cmd_trim("hostname", &["-s"]))
        .unwrap_or_else(|| "rumi".into());
    sanitize_name(&raw)
}

fn cmd_trim(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn sanitize_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '/')
        .take(24)
        .collect();
    if valid_name(&s) {
        s
    } else {
        "rumi".into()
    }
}

fn name_file() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("RUMI_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir).join("name"));
    }
    let home = std::env::var_os("HOME")?;
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(home).join(".config"));
    Some(base.join("rumi").join("name"))
}

fn saved_name() -> Option<String> {
    let path = name_file()?;
    let text = std::fs::read_to_string(path).ok()?;
    let name = text.trim();
    valid_name(name).then(|| name.to_string())
}

fn save_name(name: &str) {
    let Some(path) = name_file() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, name);
}

struct Hit {
    show: String,
    hint: &'static str,
    replace: String,
    start: usize,
    end: usize,
}

enum Slot {
    Cmd {
        typed: String,
        start: usize,
        end: usize,
    },
    At {
        typed: String,
        start: usize,
        end: usize,
        bare: bool,
    },
    Name {
        typed: String,
        start: usize,
        end: usize,
    },
}

const CMDS: &[(&str, &str, bool)] = &[
    ("allow-all", "完全授权，可改文件", false),
    ("update", "编译并重启", false),
    ("restart", "重启", false),
    ("stop", "停掉当前任务", false),
    ("grant", "授权改 rumi", true),
    ("revoke", "收回授权", true),
    ("name", "改名", true),
    ("msg", "私信", true),
    ("open", "打开私信", true),
    ("room", "回房间", false),
    ("help", "帮助", false),
    ("quit", "退出", false),
];

fn hits(ui: &UiState) -> Vec<Hit> {
    let Some(slot) = slot(&ui.input, ui.cursor) else {
        return Vec::new();
    };
    let found = hits_for(ui, &slot);
    if already_complete(&slot, &found) {
        return Vec::new();
    }
    found
}

fn hits_for(ui: &UiState, slot: &Slot) -> Vec<Hit> {
    match slot {
        Slot::Cmd { typed, start, end } => CMDS
            .iter()
            .filter(|(c, _, _)| c.starts_with(typed))
            .map(|(c, hint, takes)| Hit {
                show: format!("/{c}"),
                hint,
                replace: if *takes {
                    format!("/{c} ")
                } else {
                    format!("/{c}")
                },
                start: *start,
                end: *end,
            })
            .collect(),
        Slot::At {
            typed,
            start,
            end,
            bare,
        } => {
            let mut hits = peer_hits(ui, typed, *start, *end, !bare);
            if !bare {
                hits.extend(agent_hits(ui, typed, *start, *end));
            }
            hits
        }
        Slot::Name { typed, start, end } => peer_hits(ui, typed, *start, *end, false),
    }
}

fn agent_hits(_ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    ["copilot", RUMI]
        .into_iter()
        .filter(|name| name.starts_with(typed))
        .map(|name| Hit {
            show: format!("@{name}"),
            hint: "",
            replace: format!("@{name} "),
            start,
            end,
        })
        .collect()
}

fn online_label(ui: &UiState) -> String {
    format!("{}人在线", ui.peers.len())
}

fn peer_hits(ui: &UiState, typed: &str, start: usize, end: usize, with_at: bool) -> Vec<Hit> {
    let mut names: Vec<&str> = ui
        .peers
        .iter()
        .map(|s| s.as_str())
        .filter(|p| p.starts_with(typed))
        .collect();
    names.sort_unstable();
    names
        .into_iter()
        .map(|name| Hit {
            show: if with_at {
                format!("@{name}")
            } else {
                name.to_string()
            },
            hint: if with_at {
                ""
            } else if name == ui.name {
                "自己"
            } else {
                "在线"
            },
            replace: if with_at {
                format!("@{name} ")
            } else {
                format!("{name} ")
            },
            start,
            end,
        })
        .collect()
}

fn already_complete(slot: &Slot, found: &[Hit]) -> bool {
    if found.len() != 1 {
        return false;
    }
    match slot {
        Slot::Cmd { typed, .. } => CMDS.iter().any(|(c, _, _)| *c == typed),
        Slot::At { typed, .. } => found[0].show.trim_start_matches('@') == typed,
        Slot::Name { typed, .. } => found[0].show == *typed,
    }
}

fn pending_completion(ui: &UiState) -> Option<Hit> {
    let slot = slot(&ui.input, ui.cursor)?;
    let found = hits_for(ui, &slot);
    if found.is_empty() || already_complete(&slot, &found) {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    found.into_iter().nth(i)
}

fn selected(ui: &UiState) -> Option<Hit> {
    let found = hits(ui);
    if found.is_empty() {
        return None;
    }
    let i = ui.comp_i.min(found.len() - 1);
    Some(found.into_iter().nth(i).unwrap())
}

fn apply_hit(ui: &mut UiState, hit: &Hit) {
    let start = byte_at(&ui.input, hit.start);
    let end = byte_at(&ui.input, hit.end);
    ui.input.replace_range(start..end, &hit.replace);
    ui.cursor = hit.start + hit.replace.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
}

fn sync_comp(ui: &mut UiState) {
    let key = match slot(&ui.input, ui.cursor) {
        Some(Slot::Cmd { typed, .. }) => format!("/{typed}"),
        Some(Slot::At { typed, bare, .. }) => format!("@{typed}:{bare}"),
        Some(Slot::Name { typed, .. }) => format!("n:{typed}"),
        None => String::new(),
    };
    if ui.comp_key != key {
        ui.comp_key = key;
        ui.comp_i = 0;
    }
    let n = hits(ui).len();
    if n == 0 {
        ui.comp_i = 0;
    } else if ui.comp_i >= n {
        ui.comp_i = n - 1;
    }
}

fn slot(input: &str, cursor: usize) -> Option<Slot> {
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let (start, end) = word_bounds(&chars, cursor);
    if start == end {
        return gap_name_slot(&chars, cursor);
    }
    let word: String = chars[start..end].iter().collect();
    if start == 0 {
        if let Some(typed) = word.strip_prefix('/') {
            return Some(Slot::Cmd {
                typed: typed.to_string(),
                start,
                end,
            });
        }
    }
    let bare = name_cmd_before(&chars, start);
    if let Some(typed) = word.strip_prefix('@') {
        return Some(Slot::At {
            typed: typed.to_string(),
            start,
            end,
            bare,
        });
    }
    if bare {
        return Some(Slot::Name {
            typed: word,
            start,
            end,
        });
    }
    None
}

fn word_bounds(chars: &[char], cursor: usize) -> (usize, usize) {
    let mut start = cursor;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = cursor;
    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }
    (start, end)
}

fn gap_name_slot(chars: &[char], cursor: usize) -> Option<Slot> {
    if cursor == 0 || !chars.get(cursor - 1).is_some_and(|c| c.is_whitespace()) {
        return None;
    }
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return None;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    if i < chars.len() {
        return None;
    }
    Some(Slot::Name {
        typed: String::new(),
        start: cursor,
        end: cursor,
    })
}

fn name_cmd_before(chars: &[char], word_start: usize) -> bool {
    let mut i = 0;
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    let s = i;
    while i < chars.len() && !chars[i].is_whitespace() {
        i += 1;
    }
    if i > word_start {
        return false;
    }
    let cmd: String = chars[s..i].iter().collect();
    if !is_name_cmd(&cmd) {
        return false;
    }
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i == word_start
}

fn is_name_cmd(word: &str) -> bool {
    matches!(word, "/msg" | "/open" | "/grant" | "/revoke" | "/name")
}

fn insert_at(s: &mut String, cursor: &mut usize, ch: char) {
    let at = byte_at(s, *cursor);
    s.insert(at, ch);
    *cursor += 1;
}

fn del_before(s: &mut String, cursor: &mut usize) {
    if *cursor == 0 {
        return;
    }
    let end = byte_at(s, *cursor);
    *cursor -= 1;
    let start = byte_at(s, *cursor);
    s.replace_range(start..end, "");
}

fn del_at(s: &mut String, cursor: &mut usize) {
    let start = byte_at(s, *cursor);
    if start >= s.len() {
        return;
    }
    let end = byte_at(s, *cursor + 1);
    s.replace_range(start..end, "");
}

fn delete_word(ui: &mut UiState) {
    if ui.cursor == 0 {
        return;
    }
    let chars: Vec<char> = ui.input.chars().collect();
    let mut i = ui.cursor;
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    while i > 0 && !chars[i - 1].is_whitespace() {
        i -= 1;
    }
    let start = byte_at(&ui.input, i);
    let end = byte_at(&ui.input, ui.cursor);
    ui.input.replace_range(start..end, "");
    ui.cursor = i;
}

fn byte_at(s: &str, cursor: usize) -> usize {
    s.char_indices()
        .nth(cursor)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn recall(ui: &mut UiState, history: &[String], pos: &mut Option<usize>, up: bool) {
    if history.is_empty() {
        return;
    }
    let next = match (*pos, up) {
        (None, true) => history.len() - 1,
        (Some(0), true) => 0,
        (Some(i), true) => i - 1,
        (None, false) => return,
        (Some(i), false) if i + 1 >= history.len() => {
            *pos = None;
            ui.input.clear();
            ui.cursor = 0;
            return;
        }
        (Some(i), false) => i + 1,
    };
    *pos = Some(next);
    ui.input = history[next].clone();
    ui.cursor = ui.input.chars().count();
}

fn wheel(ui: &mut UiState, kind: MouseEventKind) {
    if ui.screen != Screen::Room {
        return;
    }
    match kind {
        MouseEventKind::ScrollUp => scroll_by(ui, WHEEL, true),
        MouseEventKind::ScrollDown => scroll_by(ui, WHEEL, false),
        _ => {}
    }
}

fn scroll_by(ui: &mut UiState, n: usize, up: bool) {
    if up {
        ui.follow = false;
        ui.scroll = ui.scroll.saturating_add(n.max(1));
    } else if ui.scroll <= n {
        ui.scroll = 0;
        ui.follow = true;
    } else {
        ui.scroll -= n;
    }
}

fn spawn_keys(tx: mpsc::UnboundedSender<Note>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || loop {
        match crossterm::event::poll(Duration::from_millis(200)) {
            Ok(true) => {
                if let Ok(ev) = crossterm::event::read() {
                    if let Event::Mouse(mouse) = &ev {
                        let scroll = matches!(
                            mouse.kind,
                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                        );
                        let click = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
                        if !scroll && !click {
                            continue;
                        }
                    }
                    if tx.send(Note::Key(ev)).is_err() {
                        break;
                    }
                }
            }
            Ok(false) => {
                if tx.is_closed() {
                    break;
                }
            }
            Err(_) => break,
        }
    })
}

struct RawTerm {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl RawTerm {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        // 滚轮交给会话区，终端不要把进程序前的日志翻出来。
        execute!(
            stdout,
            EnterAlternateScreen,
            Clear(ClearType::Purge),
            EnableMouseCapture,
            crossterm::cursor::Hide
        )?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self { terminal })
    }

    fn draw(&mut self, f: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.terminal.draw(f)?;
        Ok(())
    }
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = self.terminal.backend_mut().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use tokio::sync::mpsc;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn drop_keeps_the_io_reason() {
        let eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "unexpected eof");
        assert!(read_why(&eof).starts_with("hub 关掉了连接"));
        let reset = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        assert!(read_why(&reset).contains("连接被重置"));
    }

    fn job(text: &str) -> JobReq {
        JobReq {
            job_id: text.into(),
            scope: Scope::Room,
            asker: "ada".into(),
            to: None,
            text: text.into(),
            transcript: Vec::new(),
            edit: false,
            rumi: false,
            reissue: false,
        }
    }

    #[test]
    fn down_keeps_queue_and_parks_inflight() {
        let (cancel, _) = watch::channel(false);
        let mut inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
        });
        let mut queue = VecDeque::from([job("wait")]);
        assert!(park_job(&mut inflight, &mut queue));
        assert!(inflight.is_none());
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].text, "run");
        assert!(queue[0].reissue);
        assert!(queue[0].job_id.is_empty());
        assert_eq!(queue[1].text, "wait");
        assert!(!queue[1].reissue);
    }

    #[test]
    fn suspend_marks_queued_for_reissue() {
        let mut queue = VecDeque::from([job("wait")]);
        assert!(suspend(&mut None, &mut queue));
        assert!(queue[0].reissue);
        assert!(queue[0].job_id.is_empty());
        assert_eq!(queue[0].text, "wait");
    }

    #[test]
    fn offline_does_not_drop_the_queue() {
        let mut queue = VecDeque::from([job("wait")]);
        let inflight = None;
        assert!(next_retry(&inflight, &mut queue, false).is_none());
        assert_eq!(queue.len(), 1);
        let started = next_retry(&inflight, &mut queue, true).unwrap();
        assert_eq!(started.text, "wait");
        assert!(queue.is_empty());
    }

    #[test]
    fn tracked_job_is_not_started_twice() {
        let (cancel, _) = watch::channel(false);
        let inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
        });
        let queue = VecDeque::from([job("wait")]);
        assert!(tracked(&inflight, &queue, "run"));
        assert!(tracked(&inflight, &queue, "wait"));
        assert!(!tracked(&inflight, &queue, "other"));
        let mut parked = VecDeque::from([job("old")]);
        mark_reissue(&mut parked[0]);
        assert!(!tracked(&None, &parked, "old"));
    }

    #[test]
    fn parked_pump_reasks_and_does_not_prog_old_id() {
        let (tx, mut rx) = mpsc::channel(4);
        let (notes, _) = mpsc::unbounded_channel();
        let (cancel, _) = watch::channel(false);
        let mut inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
        });
        let mut queue = VecDeque::from([job("wait")]);
        assert!(suspend(&mut inflight, &mut queue));
        let mut gen = 1u64;
        let pump = pump_job(
            &mut inflight,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut gen,
            "ada",
        );
        assert!(pump.reissued);
        assert!(pump.failed.is_none());
        assert!(inflight.is_none(), "reissue must not start_job");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].text, "wait");
        let msg = rx.try_recv().expect("re-ask");
        match msg {
            ClientMsg::Say { text, ask, runner } => {
                assert!(ask);
                assert_eq!(text, "run");
                assert!(runner.is_none());
            }
            other => panic!("expected Say, got {other:?}"),
        }
        assert!(rx.try_recv().is_err(), "must not Prog the old id");
    }

    #[test]
    fn reissue_of_rumi_uses_rumi_runner() {
        let mut rumi = job("@rumi 改一下");
        rumi.rumi = true;
        mark_reissue(&mut rumi);
        let msg = reissue_msg(&rumi, "ada").unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Say { ask: true, runner: Some(r), .. } if r == RUMI
        ));
    }

    #[test]
    fn foreign_reissue_fails_instead_of_prog() {
        let (tx, mut rx) = mpsc::channel(1);
        let (notes, _) = mpsc::unbounded_channel();
        let mut foreign = job("别人的");
        foreign.asker = "bob".into();
        let mut queue = VecDeque::from([foreign]);
        mark_reissue(&mut queue[0]);
        let mut gen = 0u64;
        let pump = pump_job(
            &mut None,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut gen,
            "ada",
        );
        assert!(!pump.reissued);
        assert_eq!(pump.failed.as_deref(), Some("不是你发起的，需要对方重试"));
        assert!(queue.is_empty());
        assert!(rx.try_recv().is_err());
        assert_eq!(
            retry_fail("不是你发起的，需要对方重试"),
            "断线任务重试失败: 不是你发起的，需要对方重试"
        );
    }

    #[test]
    fn reissue_send_failure_is_not_silent() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let (notes, _) = mpsc::unbounded_channel();
        let mut queue = VecDeque::from([job("run")]);
        mark_reissue(&mut queue[0]);
        let mut gen = 0u64;
        let pump = pump_job(
            &mut None,
            &mut queue,
            Some(&tx),
            &notes,
            CopilotLoc {
                bin: std::path::Path::new("."),
                cwd: std::path::Path::new("."),
            },
            &mut gen,
            "ada",
        );
        assert!(!pump.reissued);
        assert_eq!(pump.failed.as_deref(), Some("发不出去"));
        assert_eq!(queue.len(), 1);
        assert!(queue[0].reissue);
    }

    #[test]
    fn retry_toast_names_the_resume() {
        assert_eq!(reconnect_toast(true, true), "已重连 · 断线任务已重试");
        assert_eq!(reconnect_toast(true, false), "已重连");
        assert_eq!(reconnect_toast(false, true), "断线任务已重试");
        assert!(reconnect_toast(false, false).is_empty());
    }

    #[test]
    fn reconnect_waits_grow_then_cap() {
        assert_eq!(backoff_ms(1), 200);
        assert_eq!(backoff_ms(2), 400);
        assert_eq!(backoff_ms(3), 800);
        assert_eq!(backoff_ms(6), 6400);
        assert_eq!(backoff_ms(12), 6400);
    }

    #[test]
    fn replay_keeps_the_error_bubble() {
        let mut ui = sample();
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Room,
            peer: None,
            kind: Kind::Sys,
            from: RUMI.into(),
            text: "连接断了: reset · ~/x".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 9,
        });
        let seen = Hist::Sys {
            text: "bob 进入".into(),
            ts: 1,
        };
        assert!(!seen_hist(&ui, &seen));
        apply_hist(&mut ui, seen.clone());
        assert!(seen_hist(&ui, &seen));
        assert!(ui.bubbles.iter().any(|b| b.text.starts_with("连接断了")));
    }

    pub(super) fn sample() -> UiState {
        UiState {
            name: "alice".into(),
            peers: vec!["alice".into(), "bob".into()],
            view: View::Room,
            bubbles: vec![
                Bubble {
                    job_id: None,
                    scope: Scope::Room,
                    peer: None,
                    kind: Kind::Human,
                    from: "bob".into(),
                    text: "登录态用什么存".into(),
                    status: String::new(),
                    phase: Phase::Done,
                    ts: 1_700_000_000_000,
                },
                Bubble {
                    job_id: Some("j".into()),
                    scope: Scope::Room,
                    peer: None,
                    kind: Kind::Copilot,
                    from: "bob".into(),
                    text: String::new(),
                    status: "正在思考中".into(),
                    phase: Phase::Thinking,
                    ts: 1_700_000_000_000,
                },
            ],
            input: String::new(),
            cursor: 0,
            scroll: 0,
            follow: true,
            toast: String::new(),
            accept_dm: true,
            allow_tools: false,
            queued: 0,
            spin: 1,
            unread: HashSet::new(),
            screen: Screen::Room,
            login: String::new(),
            login_cursor: 0,
            host_name: "mbp".into(),
            pick: LoginPick::Host,
            busy: false,
            view_h: 10,
            comp_i: 0,
            comp_key: String::new(),
            stop_queued: false,
            want_restart: false,
            want_update: false,
            want_reconnect: false,
            palette: Palette::vivid(),
            ask_marks: Vec::new(),
            name_marks: Vec::new(),
        }
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())
    }

    fn tab() -> KeyEvent {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::empty())
    }

    fn press(ui: &mut UiState, key: KeyEvent) -> bool {
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(ui, key, &mut hist, &mut pos, None, &mut inflight)
    }

    pub(super) fn frame_text(term: &Terminal<TestBackend>) -> String {
        let mut text = String::new();
        let buf = term.backend().buffer();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                if x > 0
                    && cell.symbol() == " "
                    && UnicodeWidthStr::width(buf[(x - 1, y)].symbol()) >= 2
                {
                    continue;
                }
                text.push_str(cell.symbol());
            }
            text.push('\n');
        }
        text
    }

    pub(super) fn cell_x(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
        let buf = term.backend().buffer();
        let chars: Vec<char> = needle.chars().collect();
        if chars.is_empty() {
            return None;
        }
        for y in 0..buf.area.height {
            let mut x = 0u16;
            while x + chars.len() as u16 <= buf.area.width {
                let ok = chars
                    .iter()
                    .enumerate()
                    .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
                if ok {
                    return Some(x);
                }
                x += 1;
            }
        }
        None
    }

    pub(super) fn cell_y(term: &Terminal<TestBackend>, needle: &str) -> Option<u16> {
        let buf = term.backend().buffer();
        let chars: Vec<char> = needle.chars().collect();
        if chars.is_empty() {
            return None;
        }
        for y in 0..buf.area.height {
            let mut x = 0u16;
            while x + chars.len() as u16 <= buf.area.width {
                let ok = chars
                    .iter()
                    .enumerate()
                    .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
                if ok {
                    return Some(y);
                }
                x += 1;
            }
        }
        None
    }

    #[test]
    fn name_roundtrip_and_sanitize() {
        assert_eq!(sanitize_name("永杰的 Mac"), "永杰的Mac");
        assert_eq!(sanitize_name("a/b"), "ab");
        assert_eq!(sanitize_name("   "), "rumi");
        let dir = std::env::temp_dir().join(format!("rumi-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("RUMI_CONFIG_DIR", &dir);
        save_name("ada");
        assert_eq!(saved_name().as_deref(), Some("ada"));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::remove_var("RUMI_CONFIG_DIR");
    }

    #[test]
    fn note_lands_above_spinner() {
        let mut ui = sample();
        apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: "note1".into(),
                scope: Scope::Room,
                asker: "alice".into(),
                runner: "bob".into(),
                to: None,
                phase: Phase::Note,
                text: "先看输入框".into(),
                ts: 2,
            },
        );
        let note = ui
            .bubbles
            .iter()
            .position(|b| b.text == "先看输入框")
            .unwrap();
        let spin = ui
            .bubbles
            .iter()
            .position(|b| b.phase == Phase::Thinking)
            .unwrap();
        assert!(note < spin);
        assert_eq!(ui.bubbles[spin].phase, Phase::Thinking);
    }

    #[test]
    fn slash_and_at_complete() {
        let mut ui = sample();
        ui.input = "/al".into();
        ui.cursor = 3;
        press(&mut ui, tab());
        assert_eq!(ui.input, "/allow-all");

        ui.input = "@b".into();
        ui.cursor = 2;
        press(&mut ui, tab());
        assert_eq!(ui.input, "@bob ");

        ui.input = "/msg ".into();
        ui.cursor = 5;
        press(&mut ui, tab());
        assert!(ui.input.starts_with("/msg "), "{}", ui.input);
        assert!(
            ui.input.contains("alice") || ui.input.contains("bob"),
            "{}",
            ui.input
        );
    }

    #[test]
    fn at_agent_completes_and_asks() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        ui.input = "@c".into();
        ui.cursor = 2;
        press(&mut ui, tab());
        assert_eq!(ui.input, "@copilot ");

        ui.input = "@copilot 看一下".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { text, ask, runner } => {
                assert_eq!(text, "看一下");
                assert!(ask);
                assert!(runner.is_none());
            }
            other => panic!("{other:?}"),
        }

        ui.input = "@bob 看".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { text, ask, runner } => {
                assert_eq!(text, "看");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some("bob"));
            }
            other => panic!("{other:?}"),
        }

        ui.peers.retain(|p| p != "bob");
        ui.input = "@bob hi".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("不在线"), "{}", ui.toast);

        for (input, text, runner) in [
            ("看一下 @copilot", "看一下", None),
            ("帮我 @copilot 看一下", "帮我 看一下", None),
            ("看一下@copilot", "看一下", None),
            ("帮我@copilot看一下", "帮我 看一下", None),
            ("看 @bob", "看", Some("bob")),
            ("看一下 @rumi", "看一下", Some("rumi")),
        ] {
            ui.peers = vec!["alice".into(), "bob".into()];
            ui.input = input.into();
            ui.cursor = ui.input.chars().count();
            room_key(
                &mut ui,
                enter(),
                &mut hist,
                &mut pos,
                Some(&tx),
                &mut inflight,
            );
            match rx.try_recv().unwrap() {
                ClientMsg::Say {
                    text: got,
                    ask,
                    runner: got_runner,
                } => {
                    assert_eq!(got, text, "{input}");
                    assert!(ask, "{input}");
                    assert_eq!(got_runner.as_deref(), runner, "{input}");
                }
                other => panic!("{input}: {other:?}"),
            }
        }

        ui.input = "user@bob.com".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { text, ask, runner } => {
                assert_eq!(text, "user@bob.com");
                assert!(!ask);
                assert!(runner.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn enter_sends_without_copilot() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut ui = sample();
        ui.input = "你好".into();
        ui.cursor = 2;
        let mut hist = Vec::new();
        let mut pos = None;
        let mut inflight = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { text, ask, runner } => {
                assert_eq!(text, "你好");
                assert!(!ask);
                assert!(runner.is_none());
            }
            other => panic!("{other:?}"),
        }

        ui.view = View::Dm("bob".into());
        ui.input = "/msg bob 看一下".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Dm { to, text, ask } => {
                assert_eq!(to, "bob");
                assert_eq!(text, "看一下");
                assert!(!ask);
            }
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn cell_at(term: &Terminal<TestBackend>, needle: &str) -> Option<(u16, u16)> {
        let buf = term.backend().buffer();
        let chars: Vec<char> = needle.chars().collect();
        if chars.is_empty() {
            return None;
        }
        for y in 0..buf.area.height {
            let mut x = 0u16;
            while x + chars.len() as u16 <= buf.area.width {
                let ok = chars
                    .iter()
                    .enumerate()
                    .all(|(i, ch)| buf[(x + i as u16, y)].symbol() == ch.to_string());
                if ok {
                    return Some((x, y));
                }
                x += 1;
            }
        }
        None
    }

    pub(super) fn fg_at(term: &Terminal<TestBackend>, x: u16, y: u16) -> Option<Color> {
        term.backend().buffer()[(x, y)].style().fg
    }

    pub(super) fn first_glyph(term: &Terminal<TestBackend>, y: u16) -> Option<u16> {
        let buf = term.backend().buffer();
        (0..buf.area.width).find(|&x| buf[(x, y)].symbol() != " ")
    }

    #[test]
    fn click_name_fills_mention_and_keeps_the_cursor_after_it() {
        let mut ui = sample();
        ui.name_marks = vec![NameHit {
            x: 2,
            y: 1,
            w: 3,
            name: "bob".into(),
        }];
        click_name(&mut ui, 2, 1);
        assert_eq!(ui.input, "@bob ");
        assert_eq!(ui.cursor, ui.input.chars().count());

        ui.input = "你好".into();
        ui.cursor = 2;
        click_name(&mut ui, 4, 1);
        assert_eq!(ui.input, "你好 @bob ");
        assert_eq!(ui.cursor, ui.input.chars().count());

        let kept = ui.input.clone();
        click_name(&mut ui, 0, 0);
        assert_eq!(ui.input, kept);

        ui.input = "@b".into();
        ui.cursor = 2;
        click_name(&mut ui, 2, 1);
        assert_eq!(ui.input, "@bob ");
        assert_eq!(ui.cursor, 5);

        ui.screen = Screen::Login;
        ui.input.clear();
        ui.cursor = 0;
        click_name(&mut ui, 2, 1);
        assert!(ui.input.is_empty());
    }

    #[test]
    fn ask_button_sends_the_error_to_rumi() {
        let mut ui = sample();
        ui.ask_marks = vec![AskHit {
            x: 4,
            y: 2,
            w: 2,
            text: "这个报错帮我看一下（bob）：\nerror: boom".into(),
        }];
        hand_error(&mut ui, None, 4, 2);
        assert_eq!(ui.toast, "还没连上");

        let (tx, mut rx) = mpsc::channel(1);
        hand_error(&mut ui, Some(&tx), 5, 2);
        match rx.try_recv().unwrap() {
            ClientMsg::Say { text, ask, runner } => {
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
                assert!(text.contains("error: boom"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ui.toast, "已丢给 rumi");
        hand_error(&mut ui, Some(&tx), 1, 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn wheel_scrolls_inside_the_room() {
        let mut ui = sample();
        assert!(ui.follow);
        wheel(&mut ui, MouseEventKind::ScrollUp);
        assert!(!ui.follow);
        assert_eq!(ui.scroll, WHEEL);
        wheel(&mut ui, MouseEventKind::ScrollDown);
        assert_eq!(ui.scroll, 0);
        assert!(ui.follow);
        ui.screen = Screen::Login;
        wheel(&mut ui, MouseEventKind::ScrollUp);
        assert_eq!(ui.scroll, 0);
        assert!(ui.follow);
    }
}
