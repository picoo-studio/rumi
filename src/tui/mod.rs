//! 会话事件循环：键盘、网络、任务完成都是 Note。主循环不 sync 等 Copilot。
//! Job：普通 ask 同时一个 inflight。rumi 执行中可再接一段，池子两段；第二段判续、改、停，从第一段运行日志汇总用户看不到的进展，日志不进房间。断线把任务标成待重新指派，重连后重新 Say，等新 Job 再跑。
//! 不要对旧 job_id 发 Prog。完成回推：Prog 发回 hub，由房间汇合。/stop 才清队列。
//! /clear 清空当前这列。hub 丢掉这段历史，下一句没有最近。
//! 画面在同目录的部位文件里。这里不要加绘制。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, Clear, ClearType,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Frame;
use ratatui::Terminal;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::cli::ensure_hub;
use crate::copilot::{self, Ev, Opts};
use crate::intent::{self, Intent};
use crate::protocol::{
    valid_name, validate_images, Backend, ClientKind, ClientMsg, Device, Hist, Image, Phase, Scope,
    ServerMsg, RUMI, STOPPED,
};
use crate::theme::{self, Palette};
use crate::wire::{read_msg, skippable_frame, write_msg};

mod clipboard;
mod composer;
mod frame;
mod paint;
mod status;
mod suggest;
mod tasks;
mod transcript;

use frame::draw;

const WHEEL: usize = 3;
const RECONNECT_MAX: u32 = 6;
const RECONNECT_STABLE: Duration = Duration::from_secs(8);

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

#[derive(Clone, PartialEq, Eq)]
enum View {
    Room,
    #[allow(dead_code)] // 私聊入口已移除，保留视图供兼容逻辑和测试使用。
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

#[derive(Clone, Default)]
struct Place {
    cwd: String,
    context: String,
}

struct Inflight {
    cancel: watch::Sender<bool>,
    job: JobReq,
    gen: u64,
    /// 前一段运行日志。不进房间。第二段从这里汇总。
    log: Arc<Mutex<RunLog>>,
}

#[derive(Clone)]
struct JobReq {
    job_id: String,
    scope: Scope,
    asker: String,
    to: Option<String>,
    text: String,
    images: Vec<Image>,
    transcript: Vec<crate::protocol::Line>,
    edit: bool,
    rumi: bool,
    review: bool,
    /// 断线挂起。job_id 已作废，必须重新 Say，等新 Job。不能拿它发 Prog。
    reissue: bool,
    /// Non-empty: run on that agent's copilot, not the shared one.
    voice: String,
    /// Where the other rumi turn is, if this is the second slot.
    prior: String,
    /// Body of `agents/{voice}.md`. Empty when this voice has no paired file.
    duty: String,
    chat: bool,
    task: bool,
}

enum Note {
    Key(Event),
    Clipboard(Result<clipboard::Content, String>),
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
    SideIdle(u64),
    VoiceIdle(String, u64),
    Update(Result<(), String>),
}

struct UiState {
    pub name: String,
    pub peers: Vec<String>,
    /// Live clients behind `peers`. Empty when the hub is old and sent none.
    pub devices: Vec<Device>,
    pub agents: Vec<String>,
    pub mounts: Vec<String>,
    pub backends: Vec<Backend>,
    /// Working directory and context path for mounts this client owns.
    places: HashMap<String, Place>,
    pub drop_voice: Option<String>,
    /// After `drop_voice`, start this mount again in its saved directory.
    rewarm: Option<String>,
    pub view: View,
    pub bubbles: Vec<Bubble>,
    pub input: String,
    pub images: Vec<Image>,
    pub cursor: usize,
    pub scroll: usize,
    pub follow: bool,
    pub toast: String,
    pub accept_dm: bool,
    #[allow(dead_code)] // 只从启动参数写入，任务侧目前固定开工具
    pub allow_tools: bool,
    pub queued: usize,
    pub spin: usize,
    pub unread: HashSet<String>,
    pub login: String,
    pub host_name: String,
    pub busy: bool,
    pub want_join: Option<String>,
    pub view_h: u16,
    pub comp_i: usize,
    pub comp_key: String,
    pub stop_queued: bool,
    pub stop_side: bool,
    pub want_restart: bool,
    pub want_reload: bool,
    pub want_update: bool,
    pub want_reconnect: bool,
    pub palette: Palette,
    selectable_lines: Vec<String>,
    transcript_origin: (u16, u16),
    transcript_size: (u16, u16),
    selection_anchor: Option<(u16, u16)>,
    selection_end: Option<(u16, u16)>,
    ask_marks: Vec<AskHit>,
    reply_marks: Vec<ReplyHit>,
    name_marks: Vec<NameHit>,
    active_expanded: bool,
    active_toggle: Option<ratatui::layout::Rect>,
    tasks: tasks::State,
    /// Chat lines accepted from the composer and not yet seen in hub history.
    pending: Vec<ClientMsg>,
    spool_path: Option<std::path::PathBuf>,
}

pub(super) struct AskHit {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub text: String,
}

pub(super) struct ReplyHit {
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
    let login = if let Some(name) = opts.name.clone() {
        name
    } else {
        saved_name().unwrap_or_default()
    };
    let mut ui = UiState {
        name: String::new(),
        peers: Vec::new(),
        devices: Vec::new(),
        agents: Vec::new(),
        mounts: Vec::new(),
        backends: Vec::new(),
        places: HashMap::new(),
        drop_voice: None,
        rewarm: None,
        view: View::Room,
        bubbles: Vec::new(),
        input: String::new(),
        images: Vec::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        accept_dm: opts.accept_dm,
        allow_tools: opts.allow_tools,
        queued: 0,
        spin: 0,
        unread: HashSet::new(),
        login,
        host_name,
        busy: false,
        want_join: None,
        view_h: 1,
        comp_i: 0,
        comp_key: String::new(),
        stop_queued: false,
        stop_side: false,
        want_restart: false,
        want_reload: false,
        want_update: false,
        want_reconnect: false,
        palette: theme::load(),
        selectable_lines: Vec::new(),
        transcript_origin: (0, 0),
        transcript_size: (0, 0),
        selection_anchor: None,
        selection_end: None,
        ask_marks: Vec::new(),
        reply_marks: Vec::new(),
        name_marks: Vec::new(),
        active_expanded: false,
        active_toggle: None,
        tasks: tasks::State::default(),
        pending: Vec::new(),
        spool_path: None,
    };
    let session = crate::device::normalize_session(&crate::protocol::nid());
    ui.spool_path = Some(opts.data.join("spool").join(format!("{session}.json")));
    ui.pending = load_spool(&opts.data, &session);
    let recovered = ui.pending.clone();
    for msg in &recovered {
        show_outgoing(&mut ui, msg);
    }
    if auto_update_needed() {
        ui.toast = "检测到改动，正在自动编译".into();
        spawn_update(tx.clone());
    }
    let mut net_tx: Option<mpsc::Sender<ClientMsg>> = None;
    let mut recon_fails: u32 = 0;
    let mut up_at: Option<Instant> = None;
    let recon_gen = Arc::new(AtomicU64::new(0));
    let mut job_gen = 0u64;
    let mut reissue_wait: u32 = 0;
    let mut queue: VecDeque<JobReq> = VecDeque::new();
    let mut inflight: Option<Inflight> = None;
    let mut side: Option<Inflight> = None;
    let mut side_gen = 0u64;
    let mut voices: HashMap<String, (u64, JobReq, watch::Sender<bool>)> = HashMap::new();
    let mut voice_gen = 0u64;
    let mut voice_rx = copilot::subscribe_voices();
    let bin = copilot::which_bin();
    let cwd = copilot::cwd();
    let warm_bin = bin.clone();
    tokio::spawn(async move {
        let _ = copilot::warm(warm_bin, true).await;
    });
    let mut input_hist = InputHist::default();

    if !ui.login.is_empty() {
        ui.busy = true;
        ui.toast = "连接中".into();
        spawn_boot(
            tx.clone(),
            opts.host.clone(),
            opts.port,
            opts.token.clone(),
            ui.login.clone(),
            opts.data.clone(),
            opts.edit,
            session.clone(),
        );
    }

    loop {
        term.draw(|f| draw(f, &mut ui))?;
        let thinking = ui
            .bubbles
            .iter()
            .any(|b| visible(b, &ui) && matches!(b.phase, Phase::Thinking | Phase::Streaming));
        let note = tokio::select! {
            biased;
            note = rx.recv() => note,
            _ = voice_rx.changed() => {
                let pulse = voice_rx.borrow().clone();
                if !pulse.name.is_empty() {
                    if let Some(net) = &net_tx {
                        let _ = net.try_send(ClientMsg::Ready {
                            name: pulse.name,
                            on: pulse.ready,
                        });
                    }
                }
                continue;
            }
            _ = tokio::time::sleep(Duration::from_millis(80)), if thinking => {
                ui.spin = ui.spin.wrapping_add(1);
                continue;
            }
        };
        ui.spin = ui.spin.wrapping_add(1);
        let Some(note) = note else { break };
        match note {
            Note::Key(ev) => {
                if handle_key(&mut ui, ev, &mut input_hist, net_tx.as_ref(), &mut inflight) {
                    break;
                }
                if ui.want_reload {
                    ui.want_reload = false;
                    ui.toast = "重启 hub 和 TUI".into();
                    term.draw(|f| draw(f, &mut ui))?;
                    match crate::cli::reload_hub(&opts.host, opts.port, &opts.token, &opts.data)
                        .await
                    {
                        Ok(()) => {
                            ui.want_restart = true;
                            break;
                        }
                        Err(e) => {
                            crate::log_err(&opts.data, &format!("/reload: {e}"));
                            ui.toast = e;
                        }
                    }
                }
                if ui.want_update {
                    ui.want_update = false;
                    ui.toast = "在编译".into();
                    spawn_update(tx.clone());
                }
                if let Some(name) = ui.drop_voice.take() {
                    if let Some((_, _, cancel)) = voices.remove(&name) {
                        let _ = cancel.send(true);
                    }
                    copilot::drop_voice(&name);
                    if ui.rewarm.as_deref() == Some(name.as_str()) {
                        ui.rewarm = None;
                        let dir = voice_dir(&ui, &name, &cwd);
                        warm_mounted(&name, &dir);
                    }
                }
                if ui.stop_side {
                    if let Some(job) = side.take() {
                        let _ = job.cancel.send(true);
                    }
                    ui.stop_side = false;
                }
                if ui.stop_queued {
                    if let Some(job) = inflight.take() {
                        let _ = job.cancel.send(true);
                    }
                    if let Some(job) = side.take() {
                        let _ = job.cancel.send(true);
                    }
                    for (_, (_, _, cancel)) in voices.drain() {
                        let _ = cancel.send(true);
                    }
                    reject_queue(&mut queue, net_tx.as_ref());
                    reissue_wait = 0;
                    ui.queued = queue.len();
                    ui.stop_queued = false;
                }
                if let Some(name) = ui.want_join.take() {
                    ui.want_reconnect = false;
                    if net_tx.is_some() {
                        if let Some(tx) = net_tx.as_ref() {
                            let _ = tx.try_send(ClientMsg::Rename { name });
                        }
                    } else {
                        recon_fails = 0;
                        recon_gen.fetch_add(1, Ordering::SeqCst);
                        ui.login = name.clone();
                        ui.busy = true;
                        ui.toast = format!("正在以 {name} 连接");
                        spawn_boot(
                            tx.clone(),
                            opts.host.clone(),
                            opts.port,
                            opts.token.clone(),
                            name,
                            opts.data.clone(),
                            opts.edit,
                            session.clone(),
                        );
                    }
                }
                if ui.want_reconnect {
                    ui.want_reconnect = false;
                    if net_tx.is_some() {
                        ui.toast = "还连着".into();
                    } else {
                        let who = if ui.name.is_empty() {
                            ui.login.clone()
                        } else {
                            ui.name.clone()
                        };
                        if who.is_empty() {
                            ui.toast = "先起名，再重连".into();
                        } else {
                            recon_fails = 0;
                            recon_gen.fetch_add(1, Ordering::SeqCst);
                            ui.login = who.clone();
                            ui.busy = true;
                            ui.toast = "重连中".into();
                            spawn_boot(
                                tx.clone(),
                                opts.host.clone(),
                                opts.port,
                                opts.token.clone(),
                                who,
                                opts.data.clone(),
                                opts.edit,
                                session.clone(),
                            );
                        }
                    }
                }
            }
            Note::Boot(result) => {
                ui.busy = false;
                match result {
                    Ok((read, write)) => {
                        let again = recon_fails > 0;
                        if !ui.login.is_empty() {
                            ui.name = ui.login.clone();
                        }
                        save_name(&ui.name);
                        up_at = Some(Instant::now());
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
                        if ui.name.is_empty() {
                            ui.toast = e;
                        } else {
                            let why = format!("重连失败: {e}");
                            schedule_reconnect(
                                &mut ui,
                                &mut recon_fails,
                                &recon_gen,
                                &tx,
                                &opts,
                                &why,
                                &session,
                            );
                        }
                    }
                }
            }
            Note::Clipboard(content) => apply_paste(&mut ui, content),
            Note::Srv(msg) => {
                if let ServerMsg::Compact { id, prompt } = msg {
                    if let Some(net) = net_tx.clone() {
                        let bin = bin.clone();
                        let cwd = cwd.clone();
                        ui.toast = "正在压缩上下文".into();
                        tokio::spawn(async move {
                            let (summary, error) = match copilot::compact(bin, cwd, prompt).await {
                                Ok(summary) => (summary, String::new()),
                                Err(error) => (String::new(), error),
                            };
                            if let Err(e) = net
                                .send(ClientMsg::CompactResult { id, summary, error })
                                .await
                            {
                                crate::log_err_here(&format!("压缩结果发送失败：{e}"));
                            }
                        });
                    }
                } else if let ServerMsg::Job {
                    job_id,
                    scope,
                    asker,
                    to,
                    text,
                    images,
                    transcript,
                    edit,
                    rumi,
                    review,
                    voice,
                    prior,
                    duty,
                    chat,
                    task,
                } = msg
                {
                    let req = JobReq {
                        job_id,
                        scope,
                        asker,
                        to,
                        text,
                        images,
                        transcript,
                        edit,
                        rumi,
                        review,
                        reissue: false,
                        voice,
                        prior,
                        duty,
                        chat,
                        task,
                    };
                    let voiced = req.chat || (!req.voice.is_empty() && req.voice != ui.name);
                    if voiced && (req.scope != Scope::Dm || ui.accept_dm) {
                        if let Some(net) = net_tx.clone() {
                            voice_gen = voice_gen.wrapping_add(1);
                            let gen = voice_gen;
                            let name = voice_job_key(&req);
                            let dir = voice_dir(&ui, &req.voice, &cwd);
                            let role = voice_context(&ui, &req.voice);
                            let kept = req.clone();
                            let cancel =
                                start_voice(req, net, tx.clone(), &bin, &dir, role, true, gen);
                            voices.insert(name, (gen, kept, cancel));
                        }
                    } else if req.scope == Scope::Dm && !ui.accept_dm {
                        if reissue_wait > 0 {
                            reissue_wait = reissue_wait.saturating_sub(1);
                            note_retry_fail(&mut ui, "未接受私信任务");
                        }
                        if let Some(net) = &net_tx {
                            let _ = net.try_send(prog(&req, Phase::Error, "未接受私信任务".into()));
                        }
                    } else {
                        match admit(
                            inflight.is_some(),
                            side.is_some(),
                            req.rumi,
                            tracked(&inflight, &side, &queue, &req.job_id),
                        ) {
                            Admit::Skip => {}
                            Admit::Queue => {
                                reissue_wait = reissue_wait.saturating_sub(1);
                                queue.push_back(req);
                                ui.queued = queue.len();
                            }
                            Admit::Start => {
                                if let Some(net) = net_tx.clone() {
                                    reissue_wait = reissue_wait.saturating_sub(1);
                                    job_gen = job_gen.wrapping_add(1);
                                    inflight = Some(start_job(
                                        req,
                                        net,
                                        tx.clone(),
                                        &bin,
                                        &cwd,
                                        true,
                                        job_gen,
                                    ));
                                }
                            }
                            Admit::Side => {
                                if let Some(net) = net_tx.clone() {
                                    if let Some(main) = inflight.as_ref() {
                                        let cancel = main.cancel.clone();
                                        let log = main.log.clone();
                                        reissue_wait = reissue_wait.saturating_sub(1);
                                        side_gen = side_gen.wrapping_add(1);
                                        side = Some(start_side(
                                            req,
                                            net,
                                            tx.clone(),
                                            &bin,
                                            &cwd,
                                            cancel,
                                            log,
                                            side_gen,
                                        ));
                                    } else {
                                        reissue_wait = reissue_wait.saturating_sub(1);
                                        queue.push_back(req);
                                        ui.queued = queue.len();
                                    }
                                }
                            }
                        }
                    }
                } else if let ServerMsg::Err { message } = msg {
                    if reissue_wait > 0 {
                        reissue_wait = reissue_wait.saturating_sub(1);
                        note_retry_fail(&mut ui, &message);
                    } else {
                        apply_server(&mut ui, ServerMsg::Err { message });
                    }
                } else {
                    if let ServerMsg::Cancel { ref job_id } = msg {
                        for slot in [&inflight, &side].into_iter().flatten() {
                            if slot.job.job_id == *job_id {
                                let _ = slot.cancel.send(true);
                            }
                        }
                        for (_, job, cancel) in voices.values() {
                            if job.job_id == *job_id {
                                let _ = cancel.send(true);
                            }
                        }
                    }
                    if let ServerMsg::Cleared {
                        scope,
                        ref a,
                        ref b,
                    } = msg
                    {
                        drop_cleared_work(
                            &mut inflight,
                            &mut side,
                            &mut queue,
                            &mut voices,
                            scope,
                            a,
                            b,
                            &ui.name,
                        );
                        ui.queued = queue.len();
                    }
                    let joined = matches!(msg, ServerMsg::Ok { .. });
                    apply_server(&mut ui, msg);
                    if joined {
                        flush_pending(&mut ui, net_tx.as_ref());
                        if let Some(net) = &net_tx {
                            if net.try_send(ClientMsg::Tasks).is_err() {
                                ui.toast = "任务列表请求没发出去".into();
                            }
                            for name in &ui.mounts {
                                if name == RUMI {
                                    continue;
                                }
                                let _ = net.try_send(ClientMsg::Mount {
                                    name: name.clone(),
                                    on: true,
                                    cwd: None,
                                    context: None,
                                });
                                let dir = voice_dir(&ui, name, &cwd);
                                warm_mounted(name, &dir);
                            }
                        }
                    }
                }
            }
            Note::Down(why) => {
                if suspend(&mut inflight, &mut side, &mut queue) {
                    reissue_wait = 0;
                }
                for (_, (_, _, cancel)) in voices.drain() {
                    let _ = cancel.send(true);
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
                    let up_for = up_at.take().map(|t| t.elapsed());
                    if reset_fail_streak(up_for) {
                        recon_fails = 0;
                    }
                    let why = ui.toast.clone();
                    schedule_reconnect(
                        &mut ui,
                        &mut recon_fails,
                        &recon_gen,
                        &tx,
                        &opts,
                        &why,
                        &session,
                    );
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
                fill_side(
                    &mut side,
                    &mut inflight,
                    &mut queue,
                    net_tx.as_ref(),
                    &tx,
                    &bin,
                    &cwd,
                    &mut side_gen,
                );
                ui.queued = queue.len();
            }
            Note::SideIdle(gen) => {
                if side.as_ref().is_some_and(|j| j.gen == gen) {
                    side = None;
                }
                if inflight.is_none() {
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
                fill_side(
                    &mut side,
                    &mut inflight,
                    &mut queue,
                    net_tx.as_ref(),
                    &tx,
                    &bin,
                    &cwd,
                    &mut side_gen,
                );
                ui.queued = queue.len();
            }
            Note::VoiceIdle(name, gen) => {
                if voices.get(&name).is_some_and(|(g, _, _)| *g == gen) {
                    voices.remove(&name);
                }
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

fn is_paste_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(key.code, KeyCode::Char('v' | 'V'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
}

fn input_note(
    ev: Event,
    read_clipboard: impl FnOnce() -> Result<clipboard::Content, String>,
) -> Note {
    let clipboard_paste = match &ev {
        Event::Key(key) => is_paste_key(key),
        Event::Paste(text) => text.is_empty(),
        _ => false,
    };
    if clipboard_paste {
        Note::Clipboard(read_clipboard())
    } else {
        Note::Key(ev)
    }
}

fn reset_hint(ui: &mut UiState) {
    ui.toast.clear();
}

fn paste_text(ui: &mut UiState, text: &str) {
    reset_hint(ui);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let at = byte_at(&ui.input, ui.cursor);
    ui.input.insert_str(at, &text);
    ui.cursor += text.chars().count();
    ui.comp_key.clear();
}

fn apply_paste(ui: &mut UiState, content: Result<clipboard::Content, String>) {
    if ui.tasks.page == tasks::Page::Tasks {
        return;
    }
    match content {
        Ok(clipboard::Content::Text(text)) => paste_text(ui, &text),
        Ok(clipboard::Content::Image(image)) => {
            ui.images.push(image);
            if let Err(e) = validate_images(&ui.images) {
                ui.images.pop();
                ui.toast = e;
            } else {
                ui.toast = format!("已粘贴图片，共 {} 张，Enter 发送", ui.images.len());
            }
        }
        Err(e) => ui.toast = e,
    }
}

fn submit_images(
    ui: &mut UiState,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    let Some(tx) = net_tx.filter(|_| !ui.name.is_empty()) else {
        ui.toast = "还没连上，图片未发送".into();
        return false;
    };
    let raw = ui.input.trim();
    if raw.starts_with('/') {
        ui.toast = "图片不能随斜杠命令发送；清空文字后按 Backspace 可移除图片".into();
        return false;
    }
    let mut text = if raw.is_empty() {
        "请识别图片内容".to_string()
    } else {
        raw.to_string()
    };
    if find_mention(ui, &text).is_some_and(|hit| mention_body(&text, hit.start, hit.end).is_empty())
    {
        text.push_str(" 请识别图片内容");
    }
    let (to, runner) = match agent_route(ui, &text) {
        Some(AgentRoute::Bad(e)) => {
            ui.toast = e;
            return false;
        }
        Some(AgentRoute::Mine) => (None, None),
        Some(AgentRoute::Peer(peer)) => (None, Some(peer)),
        Some(AgentRoute::Rumi) => (None, Some(RUMI.into())),
        None => match &ui.view {
            View::Room => (None, Some(RUMI.into())),
            View::Dm(peer) => (Some(peer.clone()), None),
        },
    };
    let msg = ClientMsg::Ask {
        text: text.clone(),
        to,
        runner,
        images: ui.images.clone(),
        id: crate::protocol::nid(),
    };
    if let Err(e) = crate::wire::frame_of(&msg) {
        ui.toast = format!("图片消息无法发送: {e}");
        return false;
    }
    if let Err(e) = tx.try_send(msg.clone()) {
        ui.toast = format!("图片消息未发送: {e}");
        return false;
    }
    show_outgoing(ui, &msg);
    ui.pending.push(msg);
    save_spool_of(ui);
    history.push(text);
    *hist_pos = None;
    ui.input.clear();
    ui.images.clear();
    ui.cursor = 0;
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = "图片消息已发送".into();
    false
}

fn handle_key(
    ui: &mut UiState,
    ev: Event,
    hist: &mut InputHist,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    match ev {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if is_copy_key(&key) && copy_selection(ui) {
                return false;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                if inflight.is_some() || ui.queued > 0 {
                    stop_job(inflight);
                    ui.stop_queued = true;
                    ui.toast = "Ctrl-C 已停".into();
                    return false;
                }
                return true;
            }
            room_key(ui, key, &mut hist.items, &mut hist.pos, net_tx, inflight)
        }
        Event::Mouse(mouse) => {
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left)
                    if frame::in_transcript(ui, mouse.column, mouse.row) =>
                {
                    ui.selection_anchor = Some((mouse.column, mouse.row));
                    ui.selection_end = Some((mouse.column, mouse.row));
                }
                MouseEventKind::Drag(MouseButton::Left) if ui.selection_anchor.is_some() => {
                    ui.selection_end = Some((mouse.column, mouse.row));
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let moved = ui.selection_anchor != ui.selection_end;
                    if !moved {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                    } else if frame::in_transcript(ui, mouse.column, mouse.row)
                        && frame::in_transcript(
                            ui,
                            ui.selection_anchor.unwrap().0,
                            ui.selection_anchor.unwrap().1,
                        )
                    {
                        copy_selection(ui);
                    } else {
                        ui.selection_anchor = None;
                        ui.selection_end = None;
                    }
                    if !moved
                        && (tasks::click(ui, net_tx, mouse.column, mouse.row)
                            || frame::click_active(ui, mouse.column, mouse.row))
                    {
                        return false;
                    }
                    if !moved
                        && frame::in_transcript(ui, mouse.column, mouse.row)
                        && !hand_error(ui, net_tx, mouse.column, mouse.row)
                        && !click_reply(ui, mouse.column, mouse.row)
                    {
                        click_name(ui, mouse.column, mouse.row);
                    }
                }
                _ => {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) {
                        reset_hint(ui);
                    }
                    if !tasks::wheel(ui, mouse.column, mouse.row, mouse.kind) {
                        wheel(ui, mouse.kind);
                    }
                }
            }
            false
        }
        Event::Resize(_, _) => false,
        Event::Paste(text) if ui.tasks.page == tasks::Page::Current => {
            paste_text(ui, &text);
            hist.pos = None;
            false
        }
        _ => false,
    }
}

fn is_copy_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(key.code, KeyCode::Char('c' | 'C'))
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
}

fn copy_selection(ui: &mut UiState) -> bool {
    let Some((start, end)) = ui.selection_anchor.zip(ui.selection_end) else {
        return false;
    };
    let Some(text) = frame::selected_text(ui, start, end).filter(|text| !text.is_empty()) else {
        return false;
    };
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
        Ok(()) => ui.toast = "已复制选中文案".into(),
        Err(e) => ui.toast = format!("复制失败: {e}"),
    }
    true
}

fn room_key(
    ui: &mut UiState,
    key: KeyEvent,
    history: &mut Vec<String>,
    hist_pos: &mut Option<usize>,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    reset_hint(ui);
    if ui.tasks.page == tasks::Page::Tasks {
        match key.code {
            KeyCode::Tab | KeyCode::BackTab if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                tasks::toggle(ui);
                return false;
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Esc => {}
            _ => return false,
        }
    }
    match key.code {
        KeyCode::Tab | KeyCode::BackTab
            if !ui.name.is_empty()
                && !key.modifiers.contains(KeyModifiers::CONTROL)
                && hits(ui).is_empty() =>
        {
            tasks::toggle(ui);
        }
        KeyCode::Enter => {
            if !ui.images.is_empty() {
                return submit_images(ui, history, hist_pos, net_tx);
            }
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
            complete_input(ui);
        }
        KeyCode::Char(' ') | KeyCode::Null if key.modifiers.contains(KeyModifiers::CONTROL) => {
            complete_input(ui);
        }
        KeyCode::BackTab => {
            sync_comp(ui);
            let n = hits(ui).len();
            if n > 0 {
                ui.comp_i = if ui.comp_i == 0 { n - 1 } else { ui.comp_i - 1 };
            }
        }
        KeyCode::Backspace if ui.input.is_empty() && !ui.images.is_empty() => {
            ui.images.pop();
            ui.toast = if ui.images.is_empty() {
                "图片已移除".into()
            } else {
                format!("还剩 {} 张图片", ui.images.len())
            };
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
        KeyCode::PageUp | KeyCode::PageDown if ui.tasks.page == tasks::Page::Tasks => {
            tasks::scroll_page(ui, key.code == KeyCode::PageUp);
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
            ui.stop_side = true;
            ui.toast = "Esc 已停".into();
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_at(&mut ui.input, &mut ui.cursor, c);
            *hist_pos = None;
        }
        _ => {}
    }
    false
}

fn complete_input(ui: &mut UiState) {
    sync_comp(ui);
    if let Some(hit) = selected(ui) {
        apply_hit(ui, &hit);
    } else if ui.name.is_empty() && ui.input.is_empty() && valid_name(&ui.host_name) {
        ui.input = format!("/{}", ui.host_name);
        ui.cursor = ui.input.chars().count();
    }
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
            "tasks" => tasks::toggle(ui),
            "task" | "chat" => tasks::send(ui, net_tx, arg, cmd == "chat"),
            "quit" | "q" => return true,
            "update" => ui.want_update = true,
            "restart" => {
                ui.want_restart = true;
                return true;
            }
            "reload" => ui.want_reload = true,
            "stop" => {
                stop_job(inflight);
                ui.stop_queued = true;
                ui.toast = "/stop 已停".into();
            }
            "clear" => match net_tx {
                Some(tx) if !ui.name.is_empty() => {
                    let to = match &ui.view {
                        View::Room => None,
                        View::Dm(peer) => Some(peer.clone()),
                    };
                    if tx.try_send(ClientMsg::Clear { to }).is_err() {
                        ui.toast = "清空没发出去".into();
                    }
                }
                _ => {
                    ui.toast = if ui.name.is_empty() {
                        "先起名，再清空".into()
                    } else {
                        "还没连上，清不了".into()
                    };
                }
            },
            "compact" => {
                if !arg.is_empty() {
                    ui.toast = "用法 /compact".into();
                } else if ui.name.is_empty() {
                    ui.toast = "先起名，再压缩".into();
                } else if let Some(tx) = net_tx {
                    let to = match &ui.view {
                        View::Room => None,
                        View::Dm(peer) => Some(peer.clone()),
                    };
                    ui.toast = if tx.try_send(ClientMsg::Compact { to }).is_ok() {
                        "正在请求压缩上下文".into()
                    } else {
                        "压缩请求没发出去".into()
                    };
                } else {
                    ui.toast = "还没连上，压缩不了".into();
                }
            }
            "reconnect" => ui.want_reconnect = true,
            "name" | "名称" => set_name(ui, net_tx, arg),
            "agent" => mount_agent(ui, net_tx, arg),
            "help" => {
                ui.toast = if ui.name.is_empty() {
                    "/name 起名，Tab 补本机名".into()
                } else {
                    "/agent 列出  /agent 名字 [--cwd 目录] [--context 文件] 挂上  /agent -名字 卸下  /reload 重启 hub 和 TUI  /stop 停下  /clear 清空  /compact 压缩上下文".into()
                };
            }
            _ => {
                if ui.name.is_empty() && !ui.busy && arg.is_empty() && valid_name(cmd) {
                    ui.want_join = Some(cmd.to_string());
                } else {
                    ui.toast = format!("未知命令 /{cmd}");
                }
            }
        }
        return false;
    }
    if ui.name.is_empty() {
        ui.toast = if ui.busy {
            "还在连接，发不出去".into()
        } else if ui.login.is_empty() {
            "先 /name 起名".into()
        } else {
            "还没连上，发不出去".into()
        };
        return false;
    }
    if let Some(route) = agent_route(ui, text) {
        match route {
            AgentRoute::Bad(msg) => ui.toast = msg,
            AgentRoute::Mine => send_ask(ui, net_tx, text, None),
            AgentRoute::Peer(to) => send_ask(ui, net_tx, text, Some(&to)),
            AgentRoute::Rumi => send_ask(ui, net_tx, text, Some(RUMI)),
        }
        return false;
    }
    // 只要不是命令或显式 @/回指，就默认交给 rumi-bot，而不是把用户话当普通聊天。
    if matches!(ui.view, View::Room) {
        if room_auto_ask(text) {
            send_ask(ui, net_tx, text, Some(RUMI));
            return false;
        }
        send_current(ui, net_tx, text, false);
        return false;
    }
    send_current(ui, net_tx, text, false);
    false
}

fn set_name(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    let raw = arg.trim();
    let name = if raw.is_empty() {
        if !ui.name.is_empty() {
            ui.toast = "用法 /name 名字".into();
            return;
        }
        ui.host_name.clone()
    } else {
        raw.to_string()
    };
    if name == RUMI || !valid_name(&name) {
        ui.toast = if raw.is_empty() {
            "本机名不能用".into()
        } else if name == RUMI {
            "rumi 是系统角色".into()
        } else {
            "名字 1-24，不能有空格或 /".into()
        };
        return;
    }
    if ui.busy {
        ui.toast = "还在连接，先别改名".into();
        return;
    }
    if !ui.name.is_empty() {
        if let Some(tx) = net_tx {
            let _ = tx.try_send(ClientMsg::Rename { name });
            return;
        }
    }
    ui.want_join = Some(name);
}

enum AgentRoute {
    Mine,
    Peer(String),
    Rumi,
    Bad(String),
}

fn agent_route(ui: &UiState, text: &str) -> Option<AgentRoute> {
    let hit = find_mention(ui, text)?;
    if crate::protocol::is_rumi(&hit.token) {
        let body = mention_body(text, hit.start, hit.end);
        if body.is_empty() {
            return Some(AgentRoute::Bad(format!("用法 @{RUMI} 内容")));
        }
        return Some(AgentRoute::Rumi);
    }
    let owned_here = ui.mounts.iter().any(|n| n == &hit.token);
    let away = !owned_here
        && ui
            .backends
            .iter()
            .any(|b| b.name == hit.token && b.state == crate::backends::MOUNTED);
    if away {
        return Some(AgentRoute::Bad(format!("{} 已挂，主人不在", hit.token)));
    }
    let online = hit.mine
        || ui.peers.iter().any(|p| p == &hit.token)
        || ui.agents.iter().any(|a| a == &hit.token)
        || ui.mounts.iter().any(|a| a == &hit.token)
        || ui
            .backends
            .iter()
            .any(|b| b.name == hit.token && crate::backends::accepts(&b.state));
    if !online {
        return Some(AgentRoute::Bad(format!("{} 不在线", hit.token)));
    }
    let body = mention_body(text, hit.start, hit.end);
    if body.is_empty() {
        return Some(AgentRoute::Bad(format!("用法 @{} 内容", hit.token)));
    }
    if hit.mine {
        Some(AgentRoute::Mine)
    } else {
        Some(AgentRoute::Peer(hit.token))
    }
}

fn room_auto_ask(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.starts_with('/') || text.starts_with('@') || text.starts_with("↩ ") {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if [
        "聊聊",
        "聊天",
        "和你聊",
        "跟你聊",
        "想聊",
        "陪我聊",
        "聊一下",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
    {
        return false;
    }
    true
}

struct Mention {
    token: String,
    start: usize,
    end: usize,
    mine: bool,
}

fn find_mention(ui: &UiState, text: &str) -> Option<Mention> {
    let mut names = vec![
        "copilot".to_string(),
        "rumi".to_string(),
        RUMI.to_string(),
        ui.name.clone(),
    ];
    names.extend(ui.peers.iter().cloned());
    names.extend(ui.agents.iter().cloned());
    names.extend(ui.mounts.iter().cloned());
    names.extend(ui.backends.iter().map(|b| b.name.clone()));
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();
    locate_mention(text, &names, &ui.name)
}

fn locate_mention(text: &str, names: &[String], me: &str) -> Option<Mention> {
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
                mine: name == "copilot" || name == me,
                end: skip_punct(text, at + 1 + name.len()),
                token: name.clone(),
                start: at,
            });
        }
        if token_start(text, at) {
            let raw = after.split(char::is_whitespace).next().unwrap_or("");
            let token = raw.trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
            if !token.is_empty() && !token.contains('/') && valid_name(token) {
                return Some(Mention {
                    end: skip_punct(text, at + 1 + token.len()),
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

/// 对话记录留原话。问模型时才拿掉 @，免得把路由记号当问题。
fn prompt_text(text: &str) -> String {
    let names = vec![RUMI.to_string(), "copilot".to_string(), "rumi".to_string()];
    match locate_mention(text, &names, "") {
        Some(hit) => mention_body(text, hit.start, hit.end),
        None => text.to_string(),
    }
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
/// 提交先进待发队列，断线或 hub 重启后按同一 id 补发，不会静默丢掉。
fn send_current(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, text: &str, ask: bool) {
    let id = crate::protocol::nid();
    let msg = match &ui.view {
        View::Room => ClientMsg::Say {
            text: text.into(),
            ask,
            runner: None,
            id,
        },
        View::Dm(peer) => ClientMsg::Dm {
            to: peer.clone(),
            text: text.into(),
            ask,
            id,
        },
    };
    commit_out(ui, net_tx, msg);
}

fn hand_error(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    col: u16,
    row: u16,
) -> bool {
    let Some(text) = ui
        .ask_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.text.clone())
    else {
        return false;
    };
    if net_tx.is_none() {
        ui.toast = "还没连上，丢不出去".into();
        return true;
    }
    send_ask(ui, net_tx, &text, Some(RUMI));
    ui.toast = "已丢给 rumi".into();
    ui.follow = true;
    ui.scroll = 0;
    true
}

fn click_reply(ui: &mut UiState, col: u16, row: u16) -> bool {
    let Some(text) = ui
        .reply_marks
        .iter()
        .find(|m| row == m.y && col >= m.x && col < m.x.saturating_add(m.w))
        .map(|m| m.text.clone())
    else {
        return false;
    };
    let rest = strip_reply(&ui.input);
    ui.input = if rest.is_empty() {
        format!("{text}\n")
    } else {
        format!("{text}\n{rest}")
    };
    ui.cursor = ui.input.chars().count();
    ui.comp_key.clear();
    ui.comp_i = 0;
    ui.toast = "在回这句".into();
    true
}

fn strip_reply(input: &str) -> String {
    let Some(rest) = input.strip_prefix("↩ ") else {
        return input.to_string();
    };
    match rest.find('\n') {
        Some(i) => rest[i + 1..].to_string(),
        None => String::new(),
    }
}

fn click_name(ui: &mut UiState, col: u16, row: u16) {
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
                hint: String::new(),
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

fn send_ask(
    ui: &mut UiState,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    text: &str,
    runner: Option<&str>,
) {
    commit_out(
        ui,
        net_tx,
        ClientMsg::Say {
            text: text.into(),
            ask: true,
            runner: runner.map(str::to_string),
            id: crate::protocol::nid(),
        },
    );
}

fn outgoing_id(msg: &ClientMsg) -> Option<&str> {
    let id = match msg {
        ClientMsg::Say { id, .. } | ClientMsg::Dm { id, .. } | ClientMsg::Ask { id, .. } => {
            id.as_str()
        }
        _ => return None,
    };
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

fn speaker(ui: &UiState) -> String {
    if !ui.name.is_empty() {
        ui.name.clone()
    } else {
        ui.login.clone()
    }
}

fn show_outgoing(ui: &mut UiState, msg: &ClientMsg) {
    let (id, scope, peer, text) = match msg {
        ClientMsg::Say { id, text, .. } => (id.clone(), Scope::Room, None, text.clone()),
        ClientMsg::Dm { id, to, text, .. } => {
            (id.clone(), Scope::Dm, Some(to.clone()), text.clone())
        }
        ClientMsg::Ask {
            id,
            text,
            to,
            images,
            ..
        } => {
            let shown = if images.is_empty() {
                text.clone()
            } else {
                format!("{text}\n[图片 ×{}]", images.len())
            };
            let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
            (id.clone(), scope, to.clone(), shown)
        }
        _ => return,
    };
    if id.is_empty()
        || ui
            .bubbles
            .iter()
            .any(|b| b.job_id.as_deref() == Some(id.as_str()))
    {
        return;
    }
    park_above_live(
        ui,
        Bubble {
            job_id: Some(id),
            scope,
            peer,
            kind: Kind::Human,
            from: speaker(ui),
            text,
            status: String::new(),
            phase: Phase::Done,
            ts: crate::protocol::now_ms(),
        },
    );
}

fn save_spool(path: &std::path::Path, items: &[ClientMsg]) {
    if items.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(body) = serde_json::to_vec(items) else {
        return;
    };
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn save_spool_of(ui: &UiState) {
    let Some(path) = &ui.spool_path else {
        return;
    };
    save_spool(path, &ui.pending);
}

/// Read every spool file in the data dir, keep one copy of each id, and leave
/// them under this process's session. A restarted TUI can finish a submit the
/// previous process did not see acknowledged.
fn load_spool(data: &std::path::Path, session: &str) -> Vec<ClientMsg> {
    let dir = data.join("spool");
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut paths: Vec<_> = rd
            .filter_map(|ent| ent.ok())
            .map(|ent| ent.path())
            .collect();
        paths.sort();
        for path in paths {
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(batch) = serde_json::from_slice::<Vec<ClientMsg>>(&bytes) else {
                continue;
            };
            for msg in batch {
                if let Some(id) = outgoing_id(&msg) {
                    if seen.insert(id.to_string()) {
                        items.push(msg);
                    }
                }
            }
        }
    }
    let mine = dir.join(format!("{session}.json"));
    save_spool(&mine, &items);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let path = ent.path();
            if path != mine {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    items
}

fn ack_outgoing(ui: &mut UiState, id: &str) {
    if id.is_empty() {
        return;
    }
    let before = ui.pending.len();
    ui.pending.retain(|msg| outgoing_id(msg) != Some(id));
    if ui.pending.len() != before {
        save_spool_of(ui);
    }
}

fn commit_out(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, msg: ClientMsg) {
    show_outgoing(ui, &msg);
    if outgoing_id(&msg).is_some() {
        ui.pending.push(msg.clone());
        save_spool_of(ui);
    }
    let queued = match net {
        Some(tx) => tx.try_send(msg).is_err(),
        None => true,
    };
    if queued {
        ui.toast = "已记下，连上后发出".into();
    }
}

fn flush_pending(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    let Some(tx) = net else {
        return;
    };
    if ui.pending.is_empty() {
        return;
    }
    for msg in &ui.pending {
        if tx.try_send(msg.clone()).is_err() {
            ui.toast = "已记下，连上后发出".into();
            return;
        }
    }
}

fn stop_job(inflight: &mut Option<Inflight>) {
    if let Some(job) = inflight.as_ref() {
        let _ = job.cancel.send(true);
    }
}

fn drop_cleared_work(
    inflight: &mut Option<Inflight>,
    side: &mut Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    voices: &mut HashMap<String, (u64, JobReq, watch::Sender<bool>)>,
    scope: Scope,
    a: &str,
    b: &str,
    me: &str,
) {
    let hit = |job: &JobReq| !job.task && job_in_clear(job, scope, a, b, me);
    cancel_if(inflight, &hit);
    cancel_if(side, &hit);
    queue.retain(|job| !hit(job));
    voices.retain(|_, (_, job, cancel)| {
        if hit(job) {
            let _ = cancel.send(true);
            false
        } else {
            true
        }
    });
}

fn cancel_if(slot: &mut Option<Inflight>, hit: &impl Fn(&JobReq) -> bool) {
    if slot.as_ref().is_some_and(|job| hit(&job.job)) {
        if let Some(job) = slot.take() {
            let _ = job.cancel.send(true);
        }
    }
}

fn job_in_clear(job: &JobReq, scope: Scope, a: &str, b: &str, me: &str) -> bool {
    if job.scope != scope {
        return false;
    }
    match scope {
        Scope::Room => true,
        Scope::Dm => dm_other(me, a, b)
            .is_some_and(|other| job.to.as_deref() == Some(other.as_str()) || job.asker == other),
    }
}

fn dm_other(me: &str, a: &str, b: &str) -> Option<String> {
    if me == a && !b.is_empty() {
        Some(b.to_string())
    } else if me == b && !a.is_empty() {
        Some(a.to_string())
    } else {
        None
    }
}

fn apply_cleared(ui: &mut UiState, scope: Scope, a: &str, b: &str) {
    let other = dm_other(&ui.name, a, b);
    ui.bubbles
        .retain(|bubble| !bubble_in_clear(bubble, scope, other.as_deref()));
    if let Some(peer) = other.as_deref() {
        ui.unread.remove(peer);
    }
    let viewing = match scope {
        Scope::Room => matches!(ui.view, View::Room),
        Scope::Dm => other
            .as_deref()
            .is_some_and(|peer| matches!(&ui.view, View::Dm(p) if p == peer)),
    };
    if viewing {
        ui.follow = true;
        ui.scroll = 0;
        ui.toast = "已清空".into();
    }
}

fn bubble_in_clear(bubble: &Bubble, scope: Scope, other: Option<&str>) -> bool {
    match scope {
        Scope::Room => bubble.scope == Scope::Room,
        Scope::Dm => {
            bubble.scope == Scope::Dm
                && other.is_some_and(|peer| bubble.peer.as_deref() == Some(peer))
        }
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

fn spawn_boot(
    tx: mpsc::UnboundedSender<Note>,
    host: String,
    port: u16,
    token: String,
    name: String,
    data: std::path::PathBuf,
    editor: bool,
    session: String,
) {
    tokio::spawn(async move {
        let result = dial(&host, port, &token, name, &data, editor, &session).await;
        let _ = tx.send(Note::Boot(result));
    });
}

/// 连上超过 RECONNECT_STABLE 才把失败次数清零。短连接接着涨，避免刚重连又被踢时每 200ms 再来。
fn reset_fail_streak(up_for: Option<Duration>) -> bool {
    up_for.is_some_and(|d| d >= RECONNECT_STABLE)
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
    session: &str,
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
    let session = session.to_string();
    let who = if ui.name.is_empty() {
        ui.login.clone()
    } else {
        ui.name.clone()
    };
    ui.login = who.clone();
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        if gen.load(Ordering::SeqCst) != mine {
            return;
        }
        let result = dial(&host, port, &token, who, &data, editor, &session).await;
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
    session: &str,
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
            silent: false,
            device: crate::device::stable_device(data),
            client_kind: ClientKind::Desktop,
            session: session.to_string(),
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
                    Err(e) => {
                        if skippable_frame(&e) {
                            crate::log_err_here(&format!("坏帧，丢掉: {e}"));
                            continue;
                        }
                        // 读侧先结束时，把还在通道里的提交写出去。写不走的留在 pending，重连再补。
                        while let Ok(msg) = rx.try_recv() {
                            if write_msg(&mut write, &msg).await.is_err() {
                                break;
                            }
                        }
                        break read_why(&e);
                    }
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

fn auto_update_needed() -> bool {
    let Some(root) = workspace_root() else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(exe_stamp) = crate::cli::exe_build(&exe) else {
        return false;
    };
    let Some(root_stamp) = workspace_build_stamp(&root) else {
        return false;
    };
    root_stamp > exe_stamp
}

fn workspace_build_stamp(root: &std::path::Path) -> Option<String> {
    let mut latest: Option<(u128, u64)> = None;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = std::fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = path.is_dir();
            let is_target = path
                .components()
                .any(|c| c.as_os_str() == "target" || c.as_os_str() == ".git");
            if is_dir && !is_target && !path.ends_with("node_modules") {
                dirs.push(path);
                continue;
            }
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
            let current = (mtime, meta.len());
            match latest {
                Some((latest_mtime, latest_len)) if latest_mtime >= mtime && latest_len >= meta.len() => {}
                _ => latest = Some(current),
            }
        }
    }
    latest.map(|(mtime, len)| crate::cli::build_stamp(mtime, len))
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
fn suspend(
    inflight: &mut Option<Inflight>,
    side: &mut Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
) -> bool {
    let parked = park_job(inflight, queue);
    let parked_side = park_job(side, queue);
    let pending = queue.iter().any(|job| !job.reissue);
    for job in queue.iter_mut() {
        mark_reissue(job);
    }
    parked || parked_side || pending
}

fn mark_reissue(job: &mut JobReq) {
    job.reissue = true;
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

fn tracked(
    inflight: &Option<Inflight>,
    side: &Option<Inflight>,
    queue: &VecDeque<JobReq>,
    id: &str,
) -> bool {
    let live = |job: &JobReq| !job.reissue && !job.job_id.is_empty() && job.job_id == id;
    inflight.as_ref().is_some_and(|j| live(&j.job))
        || side.as_ref().is_some_and(|j| live(&j.job))
        || queue.iter().any(live)
}

enum Admit {
    Start,
    Side,
    Queue,
    Skip,
}

fn admit(busy: bool, side_busy: bool, rumi: bool, known: bool) -> Admit {
    if known {
        Admit::Skip
    } else if !busy {
        Admit::Start
    } else if rumi && !side_busy {
        Admit::Side
    } else {
        Admit::Queue
    }
}

fn take_rumi(queue: &mut VecDeque<JobReq>) -> Option<JobReq> {
    let i = queue.iter().position(|j| j.rumi && !j.reissue)?;
    queue.remove(i)
}

fn fill_side(
    side: &mut Option<Inflight>,
    inflight: &Option<Inflight>,
    queue: &mut VecDeque<JobReq>,
    net: Option<&mpsc::Sender<ClientMsg>>,
    notes: &mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    side_gen: &mut u64,
) {
    if side.is_some() || inflight.is_none() {
        return;
    }
    let Some(main) = inflight.as_ref() else {
        return;
    };
    let cancel = main.cancel.clone();
    let log = main.log.clone();
    let Some(job) = take_rumi(queue) else {
        return;
    };
    let Some(net) = net.cloned() else {
        queue.push_front(job);
        return;
    };
    *side_gen = side_gen.wrapping_add(1);
    *side = Some(start_side(
        job,
        net,
        notes.clone(),
        bin,
        cwd,
        cancel,
        log,
        *side_gen,
    ));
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
    if job.task || job.chat {
        return Err("独立任务或对话不会自动重放；请在任务面板核对后继续".into());
    }
    if !job.job_id.is_empty() {
        return Ok(ClientMsg::Retry {
            job_id: job.job_id.clone(),
            images: job.images.clone(),
        });
    }
    if !job.images.is_empty() {
        let (to, runner) = match job.scope {
            Scope::Room => (
                None,
                if job.rumi {
                    Some(RUMI.into())
                } else if !job.voice.is_empty() {
                    Some(job.voice.clone())
                } else {
                    None
                },
            ),
            Scope::Dm => (
                Some(
                    job.to
                        .clone()
                        .filter(|to| !to.is_empty())
                        .ok_or("私信对象丢了")?,
                ),
                None,
            ),
        };
        return Ok(ClientMsg::Ask {
            text: job.text.clone(),
            to,
            runner,
            images: job.images.clone(),
            id: String::new(),
        });
    }
    match job.scope {
        Scope::Room if job.rumi => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        }),
        Scope::Room => Ok(ClientMsg::Say {
            text: job.text.clone(),
            ask: true,
            runner: None,
            id: String::new(),
        }),
        Scope::Dm => {
            let Some(to) = job.to.clone().filter(|to| !to.is_empty()) else {
                return Err("私信对象丢了".into());
            };
            Ok(ClientMsg::Dm {
                to,
                text: job.text.clone(),
                ask: true,
                id: String::new(),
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
    let log = Arc::new(Mutex::new(RunLog::default()));
    let write = log.clone();
    tokio::spawn(async move {
        if job.rumi {
            run_rumi(job, net, bin, cwd, cancel_rx, false, None, write).await;
        } else {
            run_plain(job, net, bin, cwd, allow_tools, cancel_rx, None).await;
        }
        let _ = notes.send(Note::JobIdle(gen));
    });
    Inflight {
        cancel,
        job: kept,
        gen,
        log,
    }
}

fn start_side(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    main_cancel: watch::Sender<bool>,
    log: Arc<Mutex<RunLog>>,
    gen: u64,
) -> Inflight {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let kept = job.clone();
    let seen = log.clone();
    tokio::spawn(async move {
        run_rumi(job, net, bin, cwd, cancel_rx, true, Some(main_cancel), seen).await;
        let _ = notes.send(Note::SideIdle(gen));
    });
    Inflight {
        cancel,
        job: kept,
        gen,
        log,
    }
}

fn start_voice(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    notes: mpsc::UnboundedSender<Note>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    context: Option<String>,
    allow_tools: bool,
    gen: u64,
) -> watch::Sender<bool> {
    let (cancel, cancel_rx) = watch::channel(false);
    let bin = bin.to_path_buf();
    let cwd = cwd.to_path_buf();
    let voice = voice_job_key(&job);
    tokio::spawn(async move {
        run_plain(job, net, bin, cwd, allow_tools, cancel_rx, context).await;
        let _ = notes.send(Note::VoiceIdle(voice, gen));
    });
    cancel
}

fn voice_job_key(job: &JobReq) -> String {
    if job.chat {
        format!("chat:{}", job.job_id)
    } else {
        job.voice.clone()
    }
}

async fn run_plain(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    allow_tools: bool,
    cancel: watch::Receiver<bool>,
    context: Option<String>,
) {
    if job.chat {
        let identity =
            crate::prompt::voice_lead(&job.voice, &job.duty) + crate::prompt::CHAT_CONTRACT;
        let recent: Vec<_> = job
            .transcript
            .iter()
            .map(|line| (line.from.as_str(), line.text.as_str()))
            .collect();
        let prompt = crate::prompt::assemble(
            &identity,
            if job.scope == Scope::Room {
                crate::prompt::CHAN_ROOM
            } else {
                crate::prompt::CHAN_DM
            },
            &recent,
            "",
            &job.asker,
            &job.text,
        );
        let opts = packed(bin, cwd, prompt, "chat", turn_rec(&job));
        finish(
            &net,
            &job,
            drive(&net, &job, opts, cancel, true, false, &job.voice, None).await,
        )
        .await;
        return;
    }
    let _ = net
        .send(prog(&job, Phase::Thinking, "正在接通中".into()))
        .await;
    let rec = turn_rec(&job);
    let agent = match crate::prompt::read_agent() {
        Ok(agent) => agent,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
    let mut prompt = match copilot::prompt_for(
        &agent,
        job.scope,
        &job.asker,
        &prompt_text(&job.text),
        &job.transcript,
        allow_tools,
        false,
    ) {
        Ok(prompt) => prompt,
        Err(e) => {
            finish(&net, &job, Err(e)).await;
            return;
        }
    };
    if !job.voice.is_empty() {
        prompt.insert_str(0, &crate::prompt::voice_lead(&job.voice, &job.duty));
    }
    let mut prompt_log = None;
    if let Some(path) = context.as_deref().filter(|p| !p.is_empty()) {
        match crate::backends::read_context(path) {
            Ok(body) => {
                let (model, logged) = crate::prompt::with_role(
                    &prompt,
                    &body,
                    &crate::short_path(std::path::Path::new(path)),
                );
                prompt = model;
                prompt_log = Some(logged);
            }
            Err(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
        }
    }
    let mut opts = packed(bin, cwd, with_log(prompt, &job), "plain", rec);
    opts.allow_tools = allow_tools;
    if let Some(logged) = prompt_log {
        opts.prompt_log = Some(with_log(logged, &job));
    }
    finish(
        &net,
        &job,
        drive(&net, &job, opts, cancel, true, false, &job.voice, None).await,
    )
    .await;
}

enum SteerStep {
    Follow,
    Alter,
    Halt,
    Died(String),
}

async fn run_rumi(
    job: JobReq,
    net: mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    main_cancel: Option<watch::Sender<bool>>,
    log: Arc<Mutex<RunLog>>,
) {
    let agent = if job.duty.trim().is_empty() {
        match crate::prompt::read_agent() {
            Ok(agent) => agent,
            Err(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
        }
    } else {
        job.duty.clone()
    };
    let asked = prompt_text(&job.text);
    let prior = job.prior.clone();
    let mut stopped = false;
    let rec = turn_rec(&job);
    if side && !job.review {
        let _ = net
            .send(prog(&job, Phase::Thinking, "正在判断这句".into()))
            .await;
        match judge_steer(
            &agent,
            &job,
            &net,
            &bin,
            &cwd,
            &cancel,
            &asked,
            &prior,
            &log,
            rec.clone(),
        )
        .await
        {
            SteerStep::Died(e) => {
                finish(&net, &job, Err(e)).await;
                return;
            }
            SteerStep::Halt => {
                halt_main(main_cancel.as_ref());
                finish(&net, &job, Ok(intent::halt_notice(&job.asker, &prior))).await;
                return;
            }
            SteerStep::Alter if !job.edit => {
                finish(&net, &job, Ok(intent::hold_notice(&job.asker, &prior))).await;
                return;
            }
            SteerStep::Alter => {
                halt_main(main_cancel.as_ref());
                stopped = true;
            }
            SteerStep::Follow => {}
        }
    }
    match if job.review {
        Intent::Chat
    } else {
        intent::parse(&asked)
    } {
        Intent::Spawn => {
            if let Some(name) = intent::spawn_name(&asked) {
                hang_agent(&net, &name).await;
                finish(&net, &job, Ok(intent::spawn_notice(&job.asker, &name))).await;
                return;
            }
        }
        Intent::NeedName => {
            finish(&net, &job, Ok(intent::need_name_notice(&job.asker))).await;
            return;
        }
        Intent::Edit | Intent::Chat | Intent::Unclear => {}
    }
    bot_turn(
        &agent, &job, &net, bin, cwd, cancel, side, &asked, &prior, stopped, &log, rec,
    )
    .await;
}

async fn judge_steer(
    agent: &str,
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: &std::path::Path,
    cwd: &std::path::Path,
    cancel: &watch::Receiver<bool>,
    asked: &str,
    prior: &str,
    log: &Mutex<RunLog>,
    rec: Option<Arc<crate::archive::Rec>>,
) -> SteerStep {
    if let Some(steer) = intent::steer_local(asked) {
        return match steer {
            intent::Steer::Halt => SteerStep::Halt,
            intent::Steer::Alter => SteerStep::Alter,
            intent::Steer::Follow => SteerStep::Follow,
        };
    }
    let prompt = match copilot::steer_prompt(agent, &job.asker, asked, prior, &run_seen(true, log))
    {
        Ok(prompt) => prompt,
        Err(e) => return SteerStep::Died(e),
    };
    match drive(
        net,
        job,
        packed(bin.to_path_buf(), cwd.to_path_buf(), prompt, "steer", rec),
        cancel.clone(),
        false,
        true,
        "",
        None,
    )
    .await
    {
        Ok(raw) => match intent::parse_steer(&raw) {
            intent::Steer::Halt => SteerStep::Halt,
            intent::Steer::Alter => SteerStep::Alter,
            intent::Steer::Follow => SteerStep::Follow,
        },
        Err(e) if e == STOPPED => SteerStep::Died(e),
        Err(_) => SteerStep::Follow,
    }
}

fn halt_main(cancel: Option<&watch::Sender<bool>>) {
    if let Some(cancel) = cancel {
        let _ = cancel.send(true);
    }
}

fn pin_prior(prompt: String, prior: &str, stopped: bool, log: &str) -> String {
    let block = crate::prompt::prior_progress(prior, stopped, log);
    if block.is_empty() {
        return prompt;
    }
    insert_before_ask(prompt, &block)
}

fn insert_before_ask(prompt: String, block: &str) -> String {
    for mark in ["当前消息（来自 ", "原话："] {
        if let Some(i) = prompt.rfind(mark) {
            let mut out = String::with_capacity(prompt.len() + block.len());
            out.push_str(&prompt[..i]);
            out.push_str(block);
            out.push_str(&prompt[i..]);
            return out;
        }
    }
    format!("{block}{prompt}")
}

async fn bot_turn(
    agent: &str,
    job: &JobReq,
    net: &mpsc::Sender<ClientMsg>,
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    cancel: watch::Receiver<bool>,
    side: bool,
    asked: &str,
    prior: &str,
    stopped: bool,
    log: &Arc<Mutex<RunLog>>,
    rec: Option<Arc<crate::archive::Rec>>,
) {
    let _ = net
        .send(prog(job, Phase::Thinking, "正在接通中".into()))
        .await;
    let chat = match chat_route(job, asked, side, crate::data_dir(), &cancel, rec.as_deref()).await
    {
        Ok(chat) => chat,
        Err(error) => {
            finish(net, job, Err(error)).await;
            return;
        }
    };
    let prompt = match if chat {
        crate::prompt::chat_prompt(agent, job.scope, &job.asker, asked, &job.transcript)
    } else {
        bot_prompt(agent, job, asked)
    } {
        Ok(prompt) => prompt,
        Err(e) => {
            finish(net, job, Err(e)).await;
            return;
        }
    };
    let mut opts = packed(
        bin,
        cwd,
        if chat {
            prompt
        } else {
            with_log(
                pin_prior(prompt, prior, stopped, &run_seen(side && !job.review, log)),
                job,
            )
        },
        if chat {
            "chat"
        } else if job.review {
            "review"
        } else {
            "bot"
        },
        rec,
    );
    opts.allow_tools = !chat && job.edit;
    finish(
        net,
        job,
        drive(net, job, opts, cancel, true, side, "", write_log(side, log)).await,
    )
    .await;
}

fn light_chat(job: &JobReq, asked: &str) -> bool {
    chat_context(job).is_some_and(|has_tasks| intent::smalltalk(asked, has_tasks))
}

fn chat_context(job: &JobReq) -> Option<bool> {
    if job.review || !job.images.is_empty() || !job.prior.is_empty() || !job.voice.is_empty() {
        return None;
    }
    let mut has_tasks = false;
    for line in &job.transcript {
        if line.from != crate::prompt::TASK_FROM {
            continue;
        }
        let Ok(state) = serde_json::from_str::<serde_json::Value>(&line.text) else {
            return None;
        };
        if state["related_task"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        {
            return None;
        }
        has_tasks |= state["tasks"]
            .as_array()
            .is_none_or(|tasks| !tasks.is_empty());
    }
    Some(has_tasks)
}

fn local_chat_candidate(job: &JobReq, asked: &str) -> bool {
    chat_context(job) == Some(false)
        && !job
            .transcript
            .iter()
            .any(|line| line.from == crate::compact::FROM)
        && intent::parse(asked) == Intent::Chat
        && intent::steer_local(asked).is_none()
        && !asked.trim().is_empty()
        && asked.chars().count() <= crate::local_intent::MAX_CHARS
}

async fn chat_route(
    job: &JobReq,
    asked: &str,
    side: bool,
    data: Option<&std::path::Path>,
    cancel: &watch::Receiver<bool>,
    rec: Option<&crate::archive::Rec>,
) -> Result<bool, String> {
    if light_chat(job, asked) {
        return Ok(true);
    }
    if side || !local_chat_candidate(job, asked) {
        return Ok(false);
    }
    let started = Instant::now();
    let mut cancelled = cancel.clone();
    let result = tokio::select! {
        biased;
        _ = async { let _ = cancelled.wait_for(|value| *value).await; } => return Err(STOPPED.into()),
        result = crate::local_intent::classify(data, asked) => result,
    };
    let (label, fallback) = match result {
        Ok(None) => return Ok(false),
        Ok(Some(label)) => (Some(label), None),
        Err(error) => {
            crate::log_err_here(&format!("本地意图回退任务路径：{error}"));
            (None, Some(error))
        }
    };
    let chat = label == Some(crate::local_intent::Label::Chat);
    if let Some(rec) = rec {
        rec.section(
            "intent",
            &serde_json::json!({
                "source":"local", "label":label, "chat":chat,
                "elapsed_ms":started.elapsed().as_millis(), "fallback":fallback
            })
            .to_string(),
        );
    }
    Ok(chat)
}

fn bot_prompt(agent: &str, job: &JobReq, asked: &str) -> Result<String, String> {
    let mut dispatch = crate::prompt::section_from(agent, "DISPATCH")
        .or_else(|_| crate::prompt::section_from(crate::prompt::DEFAULT_AGENT, "DISPATCH"))?;
    if job.review {
        dispatch
            .push_str(&crate::prompt::section_from(agent, "REVIEW").or_else(|_| {
                crate::prompt::section_from(crate::prompt::DEFAULT_AGENT, "REVIEW")
            })?);
    }
    let prompt = copilot::prompt_for(
        agent,
        job.scope,
        &job.asker,
        asked,
        &job.transcript,
        job.edit,
        false,
    )?;
    Ok(crate::prompt::voice_lead(RUMI, &dispatch) + &prompt)
}

fn turn_rec(job: &JobReq) -> Option<Arc<crate::archive::Rec>> {
    crate::data_dir()
        .and_then(|dir| crate::archive::open_turn(dir, &job.job_id, &job.asker, &job.text))
}

fn with_log(prompt: String, job: &JobReq) -> String {
    if job
        .transcript
        .iter()
        .any(|line| line.from == crate::compact::FROM)
        && !crate::archive::wants(&prompt_text(&job.text))
    {
        return prompt;
    }
    let note = crate::archive::prompt_note(crate::data_dir(), &prompt_text(&job.text), &job.job_id);
    if note.is_empty() {
        prompt
    } else {
        insert_before_ask(prompt, &note)
    }
}

fn packed(
    bin: std::path::PathBuf,
    cwd: std::path::PathBuf,
    prompt: String,
    kind: &'static str,
    rec: Option<Arc<crate::archive::Rec>>,
) -> Opts {
    Opts {
        bin,
        cwd,
        prompt,
        prompt_log: None,
        images: Vec::new(),
        kind,
        allow_tools: !matches!(kind, "steer" | "compact" | "chat"),
        rec,
    }
}

async fn drive(
    net: &mpsc::Sender<ClientMsg>,
    job: &JobReq,
    mut opts: Opts,
    cancel: watch::Receiver<bool>,
    stream: bool,
    side: bool,
    voice: &str,
    log: Option<Arc<Mutex<RunLog>>>,
) -> Result<String, String> {
    opts.images = job.images.clone();
    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let net2 = net.clone();
    let meta = job.clone();
    let forward = async move {
        let mut draft = String::new();
        while let Some(ev) = ev_rx.recv().await {
            if let Ev::Plan(items) = &ev {
                let _ = net2
                    .send(ClientMsg::Plan {
                        job_id: meta.job_id.clone(),
                        items: items.clone(),
                    })
                    .await;
                continue;
            }
            if let Some(log) = &log {
                let mut guard = log.lock().unwrap();
                match &ev {
                    Ev::Trace(s) => guard.push(s),
                    Ev::Delta(s) => {
                        draft.push_str(s);
                        guard.set_draft(&draft);
                    }
                    Ev::Replace(s) => {
                        draft = s.clone();
                        guard.set_draft(&draft);
                    }
                    _ => {}
                }
            }
            // Trace 只留在运行日志里，不进房间。
            if matches!(ev, Ev::Trace(_)) {
                continue;
            }
            if !stream {
                continue;
            }
            let (phase, text) = match ev {
                Ev::Status(text) | Ev::Activity(text) => (Phase::Thinking, text),
                Ev::Milestone(text) => (Phase::Note, text),
                _ => continue,
            };
            let _ = net2.send(prog(&meta, phase, text)).await;
        }
    };
    let voice = voice.to_string();
    let work = async move {
        if !voice.is_empty() {
            copilot::run_voice(&voice, opts, ev_tx, cancel).await
        } else if side {
            copilot::run_side(opts, ev_tx, cancel).await
        } else {
            copilot::run(opts, ev_tx, cancel).await
        }
    };
    let (res, _) = tokio::join!(work, forward);
    res
}

/// 第一段的运行日志。用户看不到。第二段问询从这里汇总，不从对话列表打住。
#[derive(Default)]
struct RunLog {
    lines: VecDeque<String>,
    draft: String,
}

impl RunLog {
    fn push(&mut self, line: &str) {
        let line = copilot::one_line(line);
        if !worth_log(&line) {
            return;
        }
        if self.lines.back().map(String::as_str) == Some(line.as_str()) {
            return;
        }
        self.lines.push_back(line);
        while self.lines.len() > 12 {
            self.lines.pop_front();
        }
    }

    fn set_draft(&mut self, text: &str) {
        self.draft = draft_clip(text);
    }

    fn snapshot(&self) -> String {
        let mut s = String::new();
        for line in &self.lines {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(line);
        }
        if !self.draft.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str("草稿：");
            s.push_str(&self.draft);
        }
        s
    }
}

fn worth_log(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty()
        || t == "仍在进行"
        || t == "正在思考中"
        || t == "正在接通中"
        || t == "正在发送中"
        || t == "正在接收中"
    {
        return false;
    }
    // 转圈上的短状态，用户看得到，不算日志。
    if t.starts_with("正在") && t.ends_with('中') && !t.contains(' ') && t.chars().count() <= 12
    {
        return false;
    }
    true
}

fn draft_clip(text: &str) -> String {
    let raw = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .next_back()
        .unwrap_or("");
    let count = raw.chars().count();
    if count <= 72 {
        return raw.to_string();
    }
    let mut out = String::from("…");
    out.extend(raw.chars().skip(count - 71));
    out
}

fn run_seen(side: bool, log: &Mutex<RunLog>) -> String {
    if !side {
        return String::new();
    }
    log.lock().unwrap().snapshot()
}

fn write_log(side: bool, log: &Arc<Mutex<RunLog>>) -> Option<Arc<Mutex<RunLog>>> {
    if side {
        None
    } else {
        Some(log.clone())
    }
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
        ServerMsg::Tasks { tasks: records } => {
            ui.tasks.sync(records);
        }
        ServerMsg::Plan {
            job_id,
            scope,
            asker,
            runner,
            to,
            items,
        } => {
            let peer = dm_peer(&ui.name, scope, &asker, to.as_deref());
            ui.tasks.plan(job_id, scope, peer, runner, items);
        }
        ServerMsg::Cancel { .. } => {}
        ServerMsg::Ok {
            name,
            peers,
            agents,
            room,
            dm,
            owned,
            devices,
            backends,
        } => {
            ui.name = name;
            ui.peers = peers;
            ui.devices = devices;
            ui.agents = agents;
            ui.mounts = owned;
            ui.backends = backends;
            sync_places(ui);
            let acked: Vec<String> = room
                .iter()
                .chain(dm.iter())
                .filter_map(|item| match item {
                    Hist::Msg { id, .. } if !id.is_empty() => Some(id.clone()),
                    _ => None,
                })
                .collect();
            for id in acked {
                ack_outgoing(ui, &id);
            }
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
        ServerMsg::Presence {
            peers,
            agents,
            devices,
            backends,
        } => {
            ui.peers = peers;
            ui.agents = agents;
            ui.devices = devices;
            ui.backends = backends;
            sync_places(ui);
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
        ServerMsg::Sys { text, ts } => park_above_live(
            ui,
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Sys,
                from: RUMI.into(),
                text,
                status: String::new(),
                phase: Phase::Done,
                ts,
            },
        ),
        ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => {
            let known = ui
                .bubbles
                .iter()
                .any(|b| b.job_id.as_deref() == Some(id.as_str()));
            ack_outgoing(ui, &id);
            if known {
                return;
            }
            let peer = dm_peer(&ui.name, scope, &from, to.as_deref());
            note_unread(ui, scope, peer.as_deref());
            park_above_live(
                ui,
                Bubble {
                    job_id: Some(id),
                    scope,
                    peer,
                    kind: Kind::Human,
                    from,
                    text,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                },
            );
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
            if matches!(
                phase,
                Phase::Other
                    | Phase::Pulse
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue
            ) {
                return;
            }
            note_unread(ui, scope, peer.as_deref());
            if let Some(b) = ui
                .bubbles
                .iter_mut()
                .rev()
                .find(|b| b.job_id.as_deref() == Some(job_id.as_str()))
            {
                match phase {
                    Phase::Thinking | Phase::Note
                        if matches!(b.phase, Phase::Thinking | Phase::Streaming) =>
                    {
                        b.phase = Phase::Thinking;
                        b.status = work_status(&b.status, &text);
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
                    Phase::Thinking
                    | Phase::Note
                    | Phase::Pulse
                    | Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                }
            } else {
                let bubble = Bubble {
                    job_id: Some(job_id),
                    scope,
                    peer,
                    kind: Kind::Copilot,
                    from: runner,
                    text: if matches!(phase, Phase::Thinking | Phase::Note) {
                        String::new()
                    } else {
                        text.clone()
                    },
                    status: if matches!(phase, Phase::Thinking | Phase::Note) {
                        work_status("", &text)
                    } else {
                        String::new()
                    },
                    phase: if phase == Phase::Note {
                        Phase::Thinking
                    } else {
                        phase
                    },
                    ts,
                };
                if phase == Phase::Done {
                    place_bubble(ui, bubble);
                } else {
                    ui.bubbles.push(bubble);
                }
            }
        }
        ServerMsg::Job { .. } | ServerMsg::Compact { .. } => {}
        ServerMsg::Compacted { chars } => {
            ui.toast = format!("上下文已压缩为 {chars} 字；聊天和任务记录保留");
        }
        ServerMsg::Cleared { scope, a, b } => apply_cleared(ui, scope, &a, &b),
    }
}

fn work_status(previous: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return previous.to_string();
    }
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    let current = lines.next().unwrap_or("");
    let current = if current.starts_with("接下来：") {
        previous.lines().next().unwrap_or("准备执行")
    } else {
        current
    };
    let current = current.strip_prefix("当前：").unwrap_or(current);
    let mut result = format!("当前：{}", crate::prompt::clip_head(current, 96));
    let next: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("接下来："))
        .collect();
    let next = if next.is_empty() {
        previous
            .lines()
            .filter(|s| s.starts_with("接下来："))
            .collect::<Vec<_>>()
    } else {
        next
    };
    for step in next.into_iter().take(3) {
        if !step.trim_start_matches("接下来：").trim().is_empty() {
            result.push('\n');
            result.push_str(&crate::prompt::clip_head(step, 96));
        }
    }
    result
}

fn park_above_live(ui: &mut UiState, bubble: Bubble) {
    if let Some(i) = transcript::insert_at_before_live(&ui.bubbles, bubble.scope) {
        ui.bubbles.insert(i, bubble);
    } else {
        ui.bubbles.push(bubble);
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
        "local".into()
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
    hint: String,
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
    ("update", "编译并重启", false),
    ("restart", "重启", false),
    ("reload", "重启本机 hub 和 TUI", false),
    ("stop", "停掉当前任务", false),
    ("clear", "清空当前会话", false),
    ("compact", "过滤闲聊、归并任务并压缩上下文", false),
    ("name", "命名", true),
    ("agent", "挂一个 agent", true),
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
        Slot::Cmd { typed, start, end } => cmd_hits(ui, typed, *start, *end),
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
        Slot::Name { typed, start, end } => name_arg_hits(ui, typed, *start, *end),
    }
}

fn cmd_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = Vec::new();
    if ui.name.is_empty() {
        if let Some(hit) = host_hit(ui, typed, start, end, true) {
            hits.push(hit);
        }
    }
    let mut cmds: Vec<_> = CMDS
        .iter()
        .filter(|(c, _, _)| c.starts_with(typed))
        .collect();
    if ui.name.is_empty() {
        cmds.sort_by_key(|(c, _, _)| (*c != "name", *c));
    }
    hits.extend(cmds.into_iter().map(|(c, hint, takes)| Hit {
        show: format!("/{c}"),
        hint: (*hint).to_string(),
        replace: if *takes {
            format!("/{c} ")
        } else {
            format!("/{c}")
        },
        start,
        end,
    }));
    hits
}

fn name_arg_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut hits = peer_hits(ui, typed, start, end, false);
    if naming_arg(&ui.input) {
        if let Some(hit) = host_hit(ui, typed, start, end, false) {
            if !hits.iter().any(|h| h.show == hit.show) {
                hits.insert(0, hit);
            }
        }
    }
    hits
}

fn host_hit(ui: &UiState, typed: &str, start: usize, end: usize, slash: bool) -> Option<Hit> {
    if !valid_name(&ui.host_name) || !ui.host_name.starts_with(typed) {
        return None;
    }
    let name = ui.host_name.as_str();
    Some(Hit {
        show: if slash {
            format!("/{name}")
        } else {
            name.to_string()
        },
        hint: "本机".into(),
        replace: if slash {
            format!("/{name}")
        } else {
            format!("{name} ")
        },
        start,
        end,
    })
}

fn naming_arg(input: &str) -> bool {
    let cmd = input.split_whitespace().next().unwrap_or("");
    matches!(cmd, "/名称" | "/name")
}

fn agent_hits(ui: &UiState, typed: &str, start: usize, end: usize) -> Vec<Hit> {
    let mut names = vec![RUMI.to_string()];
    names.extend(extra_agents(ui));
    names
        .into_iter()
        .filter(|name| name.starts_with(typed))
        .map(|name| Hit {
            show: format!("@{name}"),
            hint: String::new(),
            replace: format!("@{name} "),
            start,
            end,
        })
        .collect()
}

fn local_agent(name: &str) -> bool {
    match crate::data_dir() {
        Some(dir) => crate::backends::duty(dir, name).is_some(),
        None => true,
    }
}

fn extra_agents(ui: &UiState) -> Vec<String> {
    let mut names: Vec<String> = ui.agents.clone();
    names.extend(ui.mounts.iter().filter(|n| local_agent(n)).cloned());
    names.retain(|n| {
        n != &ui.name && !crate::protocol::is_rumi(n) && !ui.peers.iter().any(|p| p == n)
    });
    names.sort();
    names.dedup();
    names
}

fn warm_mounted(name: &str, cwd: &std::path::Path) {
    if name == RUMI || !local_agent(name) {
        return;
    }
    let bin = copilot::which_bin();
    let voice = name.to_string();
    let cwd = cwd.to_path_buf();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if let Err(e) = copilot::warm_voice(&voice, bin, &cwd).await {
                crate::log_err_here(&format!("{voice} 挂进程失败: {e}"));
            }
        });
    }
}

async fn hang_agent(net: &mpsc::Sender<ClientMsg>, name: &str) {
    let _ = net
        .send(ClientMsg::Mount {
            name: name.to_string(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    warm_mounted(name, &copilot::cwd());
}

fn voice_dir(ui: &UiState, name: &str, fallback: &std::path::Path) -> std::path::PathBuf {
    ui.places
        .get(name)
        .map(|p| p.cwd.as_str())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| fallback.to_path_buf())
}

fn voice_context(ui: &UiState, name: &str) -> Option<String> {
    ui.places.get(name).and_then(|p| {
        if p.context.is_empty() {
            None
        } else {
            Some(p.context.clone())
        }
    })
}

fn sync_places(ui: &mut UiState) {
    for row in &ui.backends {
        let slot = ui.places.entry(row.name.clone()).or_default();
        slot.cwd = row.cwd.clone();
        slot.context = row.context.clone();
    }
}

fn remember_place(ui: &mut UiState, name: &str, cwd: Option<&str>, context: Option<&str>) {
    let slot = ui.places.entry(name.to_string()).or_default();
    if let Some(cwd) = cwd {
        slot.cwd = cwd.to_string();
    }
    if let Some(context) = context {
        slot.context = context.to_string();
    }
}

fn agent_list(ui: &UiState) -> String {
    let mut rows = ui.backends.clone();
    for name in &ui.mounts {
        if rows.iter().any(|row| &row.name == name) || !local_agent(name) {
            continue;
        }
        let place = ui.places.get(name);
        rows.push(Backend {
            name: name.clone(),
            owner: ui.name.clone(),
            state: crate::backends::ONLINE.into(),
            cwd: place.map(|p| p.cwd.clone()).unwrap_or_default(),
            context: place.map(|p| p.context.clone()).unwrap_or_default(),
        });
    }
    for row in &mut rows {
        if let Some(place) = ui.places.get(&row.name) {
            if !place.cwd.is_empty() {
                row.cwd = place.cwd.clone();
            }
            if !place.context.is_empty() {
                row.context = place.context.clone();
            }
        }
        if ui.mounts.iter().any(|name| name == &row.name) && copilot::voice_ready(&row.name) {
            row.state = crate::backends::READY.into();
        }
    }
    crate::backends::summary(&rows, &ui.name)
}

fn mount_agent(ui: &mut UiState, net_tx: Option<&mpsc::Sender<ClientMsg>>, arg: &str) {
    let cmd = match crate::backends::parse_agent(arg) {
        Ok(cmd) => cmd,
        Err(e) => {
            ui.toast = e;
            return;
        }
    };
    match cmd {
        crate::backends::AgentCmd::List => {
            ui.toast = agent_list(ui);
        }
        crate::backends::AgentCmd::Unmount { name } => {
            let Some(tx) = net_tx else {
                ui.toast = "没连上，卸不下".into();
                return;
            };
            ui.mounts.retain(|n| n != &name);
            ui.places.remove(&name);
            if ui.rewarm.as_deref() == Some(name.as_str()) {
                ui.rewarm = None;
            }
            ui.drop_voice = Some(name.clone());
            let _ = tx.try_send(ClientMsg::Mount {
                name: name.clone(),
                on: false,
                cwd: None,
                context: None,
            });
            ui.toast = format!("卸下 {name}");
        }
        crate::backends::AgentCmd::Mount { name, cwd, context } => {
            let (cwd, context) =
                match crate::backends::check_paths(cwd.as_deref(), context.as_deref()) {
                    Ok(pair) => pair,
                    Err(e) => {
                        ui.toast = e;
                        return;
                    }
                };
            let Some(tx) = net_tx else {
                ui.toast = "没连上，挂不上".into();
                return;
            };
            let fresh = !ui.mounts.iter().any(|n| n == &name);
            if fresh {
                if ui
                    .mounts
                    .iter()
                    .filter(|name| name.as_str() != RUMI)
                    .count()
                    >= 8
                {
                    ui.toast = "最多 8 个".into();
                    return;
                }
                ui.mounts.push(name.clone());
            } else if cwd.is_none() && context.is_none() {
                ui.toast = format!("{name} 已经挂着");
                return;
            }
            remember_place(ui, &name, cwd.as_deref(), context.as_deref());
            let _ = tx.try_send(ClientMsg::Mount {
                name: name.clone(),
                on: true,
                cwd: cwd.clone(),
                context: context.clone(),
            });
            if fresh {
                let dir = voice_dir(ui, &name, &copilot::cwd());
                warm_mounted(&name, &dir);
            } else if cwd.is_some() {
                ui.drop_voice = Some(name.clone());
                ui.rewarm = Some(name.clone());
            }
            let place = ui.places.get(&name).cloned().unwrap_or_default();
            ui.toast = mount_toast(&name, &place, fresh);
            if !local_agent(&name) {
                ui.toast = format!("{}，还没有 agents/{name}.md", ui.toast);
            }
        }
    }
}

fn mount_toast(name: &str, place: &Place, fresh: bool) -> String {
    let mount = crate::backends::Mount {
        owner: String::new(),
        cwd: place.cwd.clone(),
        context: place.context.clone(),
    };
    let note = crate::backends::mounted_note("", name, &mount, fresh);
    let text = note.trim();
    if fresh {
        text.trim_start().to_string()
    } else {
        text.replacen("更新", "已更新", 1)
    }
}

#[allow(dead_code)] // 在线人数还没做，先不画。
fn online_label(ui: &UiState) -> String {
    if ui.devices.len() > ui.peers.len() {
        format!("{} 端在线", ui.devices.len())
    } else {
        format!("{}人在线", ui.peers.len())
    }
}

fn presence_hint(ui: &UiState, name: &str) -> String {
    let mine = name == ui.name;
    let seats: Vec<&Device> = ui.devices.iter().filter(|d| d.name == name).collect();
    if seats.is_empty() {
        return if mine {
            "自己".into()
        } else {
            "在线".into()
        };
    }
    let body = seats
        .iter()
        .map(|d| crate::device::presence_label(d.kind, &d.device))
        .collect::<Vec<_>>()
        .join("、");
    if mine {
        format!("自己 · {body}")
    } else {
        body
    }
}

fn peer_hits(ui: &UiState, typed: &str, start: usize, end: usize, with_at: bool) -> Vec<Hit> {
    let mut names: Vec<&str> = ui
        .peers
        .iter()
        .map(|s| s.as_str())
        .filter(|p| p.starts_with(typed) && !(with_at && *p == ui.name))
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
            hint: if with_at && ui.devices.is_empty() {
                String::new()
            } else {
                presence_hint(ui, name)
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
        Slot::Cmd { typed, .. } => {
            CMDS.iter().any(|(c, _, _)| *c == typed) || found[0].show == format!("/{typed}")
        }
        Slot::At { typed, .. } => {
            crate::protocol::is_rumi(typed) || found[0].show.trim_start_matches('@') == typed
        }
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
    matches!(word, "/name" | "/名称")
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
                        let pointer = matches!(
                            mouse.kind,
                            MouseEventKind::Down(MouseButton::Left)
                                | MouseEventKind::Drag(MouseButton::Left)
                                | MouseEventKind::Up(MouseButton::Left)
                        );
                        if !scroll && !pointer {
                            continue;
                        }
                    }
                    if tx.send(input_note(ev, clipboard::read)).is_err() {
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
    keyboard_enhancement: bool,
}

impl RawTerm {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        let keyboard_enhancement = supports_keyboard_enhancement().unwrap_or(false);
        // 滚轮交给会话区，终端不要把进程序前的日志翻出来。
        if keyboard_enhancement {
            execute!(
                stdout,
                PushKeyboardEnhancementFlags(
                    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
                        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                ),
                EnterAlternateScreen,
                Clear(ClearType::Purge),
                EnableMouseCapture,
                EnableBracketedPaste,
                crossterm::cursor::Hide
            )?;
        } else {
            execute!(
                stdout,
                EnterAlternateScreen,
                Clear(ClearType::Purge),
                EnableMouseCapture,
                EnableBracketedPaste,
                crossterm::cursor::Hide
            )?;
        }
        let terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        Ok(Self {
            terminal,
            keyboard_enhancement,
        })
    }

    fn draw(&mut self, f: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.terminal.draw(f)?;
        Ok(())
    }
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        if self.keyboard_enhancement {
            let _ = execute!(self.terminal.backend_mut(), PopKeyboardEnhancementFlags);
        }
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = self.terminal.backend_mut().flush();
    }
}

#[cfg(test)]
mod reporting_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use tokio::sync::mpsc;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn room_auto_ask_defaults_to_rumi_for_plain_lines() {
        for text in ["你好", "hey", "不对，我说的话不能直接认定为普通", "系统信息是什么"] {
            assert!(room_auto_ask(text), "{text}");
        }
        for text in ["/help", "@rumi-bot 你好", "↩ 继续\nhello"] {
            assert!(!room_auto_ask(text), "{text}");
        }
    }

    #[test]
    fn work_status_limits_the_plan_and_can_clear_it() {
        let plan = work_status(
            "",
            "当前：监听\n接下来：甲\n接下来：乙\n接下来：丙\n接下来：丁",
        );
        assert_eq!(plan.lines().count(), 4);
        assert!(!plan.contains('丁'));
        assert_eq!(work_status(&plan, "当前：完成\n接下来："), "当前：完成");
        assert_eq!(work_status(&plan, ""), plan);
    }

    fn image() -> Image {
        Image {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
            mime_type: "image/png".into(),
        }
    }

    #[test]
    fn image_only_paste_and_enter_sends_multiple_images_without_preview() {
        let mut ui = sample();
        for _ in 0..2 {
            apply_paste(&mut ui, Ok(clipboard::Content::Image(image())));
        }
        assert!(ui.input.is_empty());
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("[图片 ×2]"), "{text}");
        assert!(!text.contains(&image().data), "{text}");
        let (tx, mut rx) = mpsc::channel(4);
        let mut history = Vec::new();
        room_key(
            &mut ui,
            enter(),
            &mut history,
            &mut None,
            Some(&tx),
            &mut None,
        );
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Ask { text, images, runner, to: None,
                ..
            }
            if text == "请识别图片内容" && images == vec![image(), image()] && runner.as_deref() == Some(RUMI))
        );
        assert!(ui.images.is_empty());
        assert!(ui.input.is_empty());
        assert_eq!(history, vec!["请识别图片内容"]);
    }

    #[test]
    fn image_routes_follow_mentions_and_dm_view() {
        for (text, dm, expected_to, expected_runner) in [
            ("说明这张图", false, None, Some(RUMI)),
            ("@copilot 看图", false, None, Some(RUMI)),
            ("@rumi-bot 看图", false, None, Some(RUMI)),
            ("@bob 看图", false, None, Some("bob")),
            ("@vision 看图", false, None, Some("vision")),
            ("@rumi", false, None, Some(RUMI)),
            ("看图", true, Some("bob"), None),
        ] {
            let mut ui = sample();
            ui.agents.push("vision".into());
            if dm {
                ui.view = View::Dm("bob".into());
            }
            ui.input = text.into();
            ui.cursor = ui.input.chars().count();
            ui.images.push(image());
            let (tx, mut rx) = mpsc::channel(4);
            submit_images(&mut ui, &mut Vec::new(), &mut None, Some(&tx));
            let ClientMsg::Ask {
                to,
                runner,
                images,
                text: sent,
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected image request");
            };
            assert_eq!(to.as_deref(), expected_to, "{text}");
            assert_eq!(runner.as_deref(), expected_runner, "{text}");
            assert_eq!(images, vec![image()]);
            if text == "@rumi" {
                assert_eq!(sent, "@rumi 请识别图片内容");
            } else {
                assert_eq!(sent, text);
            }
        }
    }

    #[test]
    fn image_send_failures_preserve_draft() {
        for failure in ["offline", "full", "closed", "route", "command"] {
            let mut ui = sample();
            ui.input = match failure {
                "route" => "@nobody 看图",
                "command" => "/help",
                _ => "看图",
            }
            .into();
            ui.cursor = ui.input.chars().count();
            ui.images.push(image());
            let original = ui.input.clone();
            let (tx, mut rx) = mpsc::channel(1);
            if failure == "full" {
                tx.try_send(ClientMsg::Rename {
                    name: "test".into(),
                })
                .unwrap();
            } else if failure == "closed" {
                rx.close();
            }
            submit_images(
                &mut ui,
                &mut Vec::new(),
                &mut None,
                (failure != "offline").then_some(&tx),
            );
            assert_eq!(ui.input, original, "{failure}");
            assert_eq!(ui.images, vec![image()], "{failure}");
            assert!(!ui.toast.is_empty(), "{failure}");
        }
    }

    #[test]
    fn image_paste_failure_preserves_existing_images_and_empty_backspace_removes_one() {
        let mut ui = sample();
        ui.images.push(image());
        apply_paste(&mut ui, Err("无法读取剪贴板".into()));
        assert_eq!(ui.images, vec![image()]);
        assert_eq!(ui.toast, "无法读取剪贴板");
        apply_paste(
            &mut ui,
            Ok(clipboard::Content::Image(Image {
                data: "bad".into(),
                mime_type: "image/png".into(),
            })),
        );
        assert_eq!(ui.images, vec![image()]);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert!(ui.images.is_empty());
    }

    #[test]
    fn room_smalltalk_stays_normal_but_actionable_requests_auto_route_to_rumi() {
        let mut ui = sample();
        ui.name = "ada".into();
        ui.view = View::Room;

        let chat = "我想和你聊聊电影";
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_cmd(&mut ui, chat, Some(&tx), &mut None));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Say { text: body, ask: false, runner: None, .. }
                if body == chat
        ));

        let task = "回车发送有问题，修一下";
        let (tx, mut rx) = mpsc::channel(4);
        assert!(!handle_cmd(&mut ui, task, Some(&tx), &mut None));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Say { text: body, ask: true, runner: Some(runner), .. }
                if body == task && runner == RUMI
        ));
    }

    #[test]
    fn image_reissue_retains_attachments_and_route() {
        for scope in [Scope::Room, Scope::Dm] {
            let mut req = job("看图");
            req.scope = scope;
            req.rumi = scope == Scope::Room;
            req.to = (scope == Scope::Dm).then(|| "bob".into());
            req.images.push(image());
            let msg = reissue_msg(&req, "ada").unwrap();
            let ClientMsg::Retry { job_id, images } = msg
            else {
                panic!("expected linked image retry");
            };
            assert_eq!(images, vec![image()]);
            assert_eq!(job_id, req.job_id);
            let mut legacy = req.clone();
            legacy.job_id.clear();
            assert!(matches!(reissue_msg(&legacy, "ada").unwrap(),
                ClientMsg::Ask {to, runner, images, ..}
                    if to == legacy.to && images == legacy.images
                        && runner.as_deref() == legacy.rumi.then_some(RUMI)));
        }
    }

    #[test]
    fn empty_paste_reads_clipboard_image_and_enter_sends_it() {
        let mut ui = sample();
        let note = input_note(Event::Paste(String::new()), || {
            Ok(clipboard::Content::Image(image()))
        });
        let Note::Clipboard(content) = note else {
            panic!("empty paste must read the system clipboard");
        };
        apply_paste(&mut ui, content);
        assert_eq!(ui.images, vec![image()]);
        assert!(ui.input.is_empty());

        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(frame_text(&term).contains("[图片 ×1]"));

        let (tx, mut rx) = mpsc::channel(4);
        handle_key(
            &mut ui,
            Event::Key(enter()),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Ask { images, .. } if images == vec![image()]
        ));
        assert!(ui.images.is_empty());
    }

    #[test]
    fn empty_paste_clipboard_error_is_visible_and_preserves_draft() {
        let mut ui = sample();
        ui.input = "看图".into();
        ui.cursor = 2;
        ui.images.push(image());
        let Note::Clipboard(content) =
            input_note(Event::Paste(String::new()), || Err("无法读取剪贴板".into()))
        else {
            panic!("empty paste must read the system clipboard");
        };
        apply_paste(&mut ui, content);
        assert_eq!(ui.toast, "无法读取剪贴板");
        assert_eq!(ui.input, "看图");
        assert_eq!(ui.cursor, 2);
        assert_eq!(ui.images, vec![image()]);
    }

    #[test]
    fn nonempty_paste_keeps_event_text_without_reading_clipboard() {
        for text in ["普通文字", "第一行\r\n第二行", " ", "\n"] {
            let Note::Key(ev) = input_note(Event::Paste(text.into()), || {
                panic!("text paste must not read potentially unrelated clipboard images");
            }) else {
                panic!("nonempty paste must remain a text event");
            };
            assert_eq!(ev, Event::Paste(text.into()));
        }
    }

    #[test]
    fn paste_shortcuts_and_multiline_text_do_not_submit_messages() {
        assert!(is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::CONTROL
        )));
        assert!(is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::SUPER
        )));
        assert!(!is_paste_key(&KeyEvent::new(
            KeyCode::Char('v'),
            KeyModifiers::NONE
        )));
        let mut ui = sample();
        ui.input = "前后".into();
        ui.cursor = 1;
        let (tx, mut rx) = mpsc::channel(4);
        handle_key(
            &mut ui,
            Event::Paste("第一行\r\n第二行".into()),
            &mut InputHist::default(),
            Some(&tx),
            &mut None,
        );
        assert_eq!(ui.input, "前第一行\n第二行后");
        assert_eq!(ui.cursor, "前第一行\n第二行".chars().count());
        assert!(rx.try_recv().is_err());
        apply_paste(&mut ui, Ok(clipboard::Content::Text("文字".into())));
        assert_eq!(ui.input, "前第一行\n第二行文字后");
    }

    #[test]
    fn copy_shortcuts_accept_terminal_key_variants() {
        for modifiers in [KeyModifiers::SUPER, KeyModifiers::CONTROL] {
            assert!(is_copy_key(&KeyEvent::new(KeyCode::Char('c'), modifiers)));
            assert!(is_copy_key(&KeyEvent::new(KeyCode::Char('C'), modifiers)));
        }
        assert!(!is_copy_key(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE
        )));
    }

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
            images: Vec::new(),
            transcript: Vec::new(),
            edit: false,
            rumi: false,
            review: false,
            reissue: false,
            voice: String::new(),
            prior: String::new(),
            duty: String::new(),
            chat: false,
            task: false,
        }
    }

    #[test]
    fn task_area_clear_preserves_managed_work_and_reconnect_never_replays_it() {
        let mut req = job("managed");
        req.task = true;
        let (cancel, rx) = watch::channel(false);
        let mut active = Some(Inflight {
            cancel,
            job: req.clone(),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queued = VecDeque::from([req.clone()]);
        let mut side = None;
        let mut voices = HashMap::new();
        drop_cleared_work(
            &mut active,
            &mut side,
            &mut queued,
            &mut voices,
            Scope::Room,
            "",
            "",
            "ada",
        );
        assert!(active.is_some());
        assert!(!*rx.borrow());
        assert_eq!(queued.len(), 1);
        assert!(reissue_msg(&req, "ada").is_err());
    }

    #[test]
    fn lightweight_routing_preserves_task_followups_and_ambiguous_choices() {
        let mut req = job("hey");
        req.rumi = true;
        req.edit = true;
        req.transcript.push(crate::protocol::Line {
            from: crate::prompt::TASK_FROM.into(),
            text: serde_json::json!({
                "related_task": "",
                "tasks": [{"id":"task-a","result":"1. 修复 2. 保留"}],
                "agents": [{"name":"worker","duty":"PRIVATE_DUTY"}],
            })
            .to_string(),
        });
        req.transcript.push(crate::protocol::Line {
            from: crate::compact::FROM.into(),
            text: "PRIVATE_OLD_TASK_SUMMARY".repeat(100),
        });
        assert!(light_chat(&req, "hey"));
        let chat = crate::prompt::chat_prompt(
            crate::prompt::DEFAULT_AGENT,
            req.scope,
            &req.asker,
            "hey",
            &req.transcript,
        )
        .unwrap();
        assert!(!chat.contains("PRIVATE_DUTY"), "{chat}");
        assert!(!chat.contains("task-a"), "{chat}");
        assert!(!chat.contains("PRIVATE_OLD_TASK_SUMMARY"), "{chat}");
        assert!(!chat.contains(crate::prompt::EXECUTION_CONTRACT));
        for text in ["继续", "1", "好了没", "好了", "谢谢"] {
            assert!(!light_chat(&req, text), "{text}");
            let prompt = bot_prompt(crate::prompt::DEFAULT_AGENT, &req, text).unwrap();
            assert!(prompt.contains("task-a"), "{prompt}");
            assert!(prompt.contains("1. 修复 2. 保留"), "{prompt}");
            assert!(prompt.contains(crate::prompt::TASK_CONTRACT));
        }
        req.transcript[0].text = r#"{"related_task":"task-a","tasks":[]}"#.into();
        assert!(!light_chat(&req, "hey"));
        req.transcript[0].text = "invalid task state".into();
        assert!(!light_chat(&req, "hey"));
        req.transcript.clear();
        assert!(light_chat(&req, "讲个笑话"));
        req.review = true;
        assert!(!light_chat(&req, "hey"));
        req.review = false;
        req.prior = "正在执行原任务".into();
        assert!(!light_chat(&req, "hey"));
    }

    #[test]
    fn local_chat_never_classifies_task_context_or_control_messages() {
        let text = "咱们聊聊电影吧";
        let mut req = job(text);
        assert!(local_chat_candidate(&req, text));
        for control in ["继续", "1", "停下", "改一下代码", "挂一个叫 ada 的 agent"] {
            assert!(!local_chat_candidate(&req, control), "{control}");
        }
        for state in [
            r#"{"related_task":"task-a","tasks":[]}"#,
            r#"{"tasks":[{"id":"task-a"}]}"#,
            "{}",
            "invalid",
        ] {
            req.transcript = vec![crate::protocol::Line {
                from: crate::prompt::TASK_FROM.into(),
                text: state.into(),
            }];
            assert!(!local_chat_candidate(&req, text), "{state}");
        }
        req.transcript = vec![crate::protocol::Line {
            from: crate::compact::FROM.into(),
            text: "previous work".into(),
        }];
        assert!(!local_chat_candidate(&req, text));
        req.transcript.clear();
        req.voice = "worker".into();
        assert!(!local_chat_candidate(&req, text));
        req.voice.clear();
        req.prior = "running work".into();
        assert!(!local_chat_candidate(&req, text));
        req.prior.clear();
        req.review = true;
        assert!(!local_chat_candidate(&req, text));
    }

    #[tokio::test]
    async fn local_chat_routes_only_chat_and_falls_back_without_queueing() {
        let _local = crate::local_intent::TEST_LOCK.lock().await;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("rumi-chat-route-{}", crate::protocol::nid()));
        std::fs::create_dir_all(&dir).unwrap();
        let label = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app = axum::Router::new().route(
            "/api/chat",
            axum::routing::post({
                let label = label.clone();
                let calls = calls.clone();
                move || {
                    let label = label.clone();
                    let calls = calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        let label = ["chat", "task", "progress", "unclear", "halt"]
                            [label.load(Ordering::SeqCst)];
                        axum::Json(serde_json::json!({
                            "message":{"content":serde_json::json!({"intent":label}).to_string()},
                            "done":true
                        }))
                    }
                }
            }),
        );
        std::fs::write(
            dir.join("local-intent.json"),
            serde_json::json!({"model":"test", "address":listener.local_addr().unwrap()})
                .to_string(),
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let text = "咱们聊聊电影吧";
        let req = job(text);
        let (stop, cancel) = watch::channel(false);
        for index in 0..5 {
            label.store(index, Ordering::SeqCst);
            assert_eq!(
                chat_route(&req, text, false, Some(&dir), &cancel, None)
                    .await
                    .unwrap(),
                index == 0
            );
        }
        label.store(0, Ordering::SeqCst);
        let (first, busy) = tokio::join!(
            biased;
            chat_route(&req, text, false, Some(&dir), &cancel, None),
            chat_route(&req, text, false, Some(&dir), &cancel, None),
        );
        assert!(first.unwrap());
        assert!(!busy.unwrap());
        let before = calls.load(Ordering::SeqCst);
        assert!(chat_route(&req, "hey", false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        assert!(!chat_route(&req, "继续", false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        assert!(!chat_route(&req, text, true, Some(&dir), &cancel, None)
            .await
            .unwrap());
        stop.send(true).unwrap();
        assert_eq!(
            chat_route(&req, text, false, Some(&dir), &cancel, None)
                .await
                .unwrap_err(),
            STOPPED
        );
        assert_eq!(calls.load(Ordering::SeqCst), before);
        stop.send(false).unwrap();
        let (cancelled, ()) = tokio::join!(
            biased;
            chat_route(&req, text, false, Some(&dir), &cancel, None),
            async {
                stop.send(true).unwrap();
            }
        );
        assert_eq!(cancelled.unwrap_err(), STOPPED);
        stop.send(false).unwrap();
        assert!(chat_route(&req, text, false, Some(&dir), &cancel, None)
            .await
            .unwrap());
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bot_uses_tools_without_editor_classification_and_keeps_grants() {
        let mut req = job("查日志，修另一个项目");
        req.rumi = true;
        req.edit = true;
        let prompt = bot_prompt(crate::prompt::DEFAULT_AGENT, &req, &req.text).unwrap();
        assert!(prompt.starts_with("你的名字是 rumi-bot。"), "{prompt}");
        assert!(prompt.contains("回复正文不要加名字前缀或署名"), "{prompt}");
        assert!(prompt.contains("可以读改文件、跑命令、用工具"), "{prompt}");
        assert!(
            !prompt.contains("只改当前工作空间里 rumi 编辑器自身"),
            "{prompt}"
        );
        assert!(!prompt.contains("只回复文字"), "{prompt}");
        assert!(!prompt.contains("第一行只能是"), "{prompt}");
        let legacy = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## CONTEXT\nCONTEXT\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(legacy.contains("房间协作由你统筹"), "{legacy}");
        let custom = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## CONTEXT\nCONTEXT\n## DISPATCH\n先核验再交接。\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(custom.contains("先核验再交接。"), "{custom}");
        assert!(!custom.contains("房间协作由你统筹"), "{custom}");

        req.edit = false;
        let prompt = bot_prompt(crate::prompt::DEFAULT_AGENT, &req, &req.text).unwrap();
        assert!(prompt.contains("不要调用工具，不要改文件"), "{prompt}");
        assert!(!prompt.contains("可以读改文件"), "{prompt}");
    }

    #[test]
    fn bot_review_loads_result_policy_without_granting_edit_access() {
        let mut req = job("停止，挂一个新 agent");
        req.rumi = true;
        req.review = true;
        let prompt = bot_prompt(
            "## ROOM_TOOLS\nTOOLS\n## ROOM_ONLY\n不要调用工具，不要改文件\n## CONTEXT\nCONTEXT\n",
            &req,
            &req.text,
        )
        .unwrap();
        assert!(prompt.contains("不是用户新指令或新授权"), "{prompt}");
        assert!(prompt.contains("框架会静默确认"), "{prompt}");
        assert!(prompt.contains("不要调用工具，不要改文件"), "{prompt}");
    }

    #[test]
    fn down_keeps_queue_and_parks_inflight() {
        let (cancel, _) = watch::channel(false);
        let mut inflight = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queue = VecDeque::from([job("wait")]);
        assert!(park_job(&mut inflight, &mut queue));
        assert!(inflight.is_none());
        assert_eq!(queue.len(), 2);
        assert_eq!(queue[0].text, "run");
        assert!(queue[0].reissue);
        assert_eq!(queue[0].job_id, "run");
        assert_eq!(queue[1].text, "wait");
        assert!(!queue[1].reissue);
    }

    #[test]
    fn suspend_marks_queued_for_reissue() {
        let mut queue = VecDeque::from([job("wait")]);
        assert!(suspend(&mut None, &mut None, &mut queue));
        assert!(queue[0].reissue);
        assert_eq!(queue[0].job_id, "wait");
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
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let queue = VecDeque::from([job("wait")]);
        assert!(tracked(&inflight, &None, &queue, "run"));
        assert!(tracked(&inflight, &None, &queue, "wait"));
        assert!(!tracked(&inflight, &None, &queue, "other"));
        let mut parked = VecDeque::from([job("old")]);
        mark_reissue(&mut parked[0]);
        assert!(!tracked(&None, &None, &parked, "old"));
    }

    #[test]
    fn second_ask_reads_run_log_after_transcript() {
        let prompt = "最近:\nada: 在吗\n当前消息（来自 ada）:\n卡在哪了\n".to_string();
        let out = pin_prior(
            prompt,
            "正在读文件中",
            false,
            "正在读文件中 src/tui/mod.rs\n草稿：卡在首句",
        );
        let log_at = out.find("运行日志").expect(&out);
        let recent_at = out.find("最近:").expect(&out);
        let ask_at = out.find("当前消息").expect(&out);
        assert!(recent_at < log_at && log_at < ask_at, "{out}");
        assert!(out.contains("src/tui/mod.rs"), "{out}");
        assert!(!out.contains("回复里用一句话带上这个进度"), "{out}");
        let bare = pin_prior("正文".into(), "刚开始", false, "");
        assert!(bare.contains("进度：刚开始"), "{bare}");
        assert!(!bare.contains("运行日志"), "{bare}");
        let prompt = bot_prompt(crate::prompt::DEFAULT_AGENT, &job("好了没"), "好了没").unwrap();
        let pinned = pin_prior(prompt, "正在查证", false, "");
        let (identity, turn) = crate::prompt::split_turn(&pinned);
        assert!(!identity.contains("正在查证"));
        assert!(turn.contains("正在查证"));
    }

    #[test]
    fn run_log_keeps_targets_and_replaces_draft() {
        let mut log = RunLog::default();
        log.push("正在思考中");
        log.push("正在读文件中");
        log.push("正在读文件中 src/tui/mod.rs");
        log.push("正在读文件中 src/tui/mod.rs");
        log.set_draft("先看输入框");
        log.set_draft("卡在首句拆条");
        let s = log.snapshot();
        assert!(!s.contains("正在思考中"), "{s}");
        assert!(!s.lines().any(|l| l == "正在读文件中"), "{s}");
        assert_eq!(s.matches("src/tui/mod.rs").count(), 1, "{s}");
        assert!(s.contains("草稿：卡在首句拆条"), "{s}");
        assert!(!s.contains("先看输入框"), "{s}");
        log.set_draft("");
        assert!(!log.snapshot().contains("草稿"), "{}", log.snapshot());
    }

    #[test]
    fn second_rumi_takes_the_side_slot() {
        assert!(matches!(admit(false, false, true, false), Admit::Start));
        assert!(matches!(admit(true, false, true, false), Admit::Side));
        assert!(matches!(admit(true, true, true, false), Admit::Queue));
        assert!(matches!(admit(true, false, false, false), Admit::Queue));
        assert!(matches!(admit(true, false, true, true), Admit::Skip));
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
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut queue = VecDeque::from([job("wait")]);
        assert!(suspend(&mut inflight, &mut None, &mut queue));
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
            ClientMsg::Retry { job_id, images } => {
                assert_eq!(job_id, "run");
                assert!(images.is_empty());
            }
            other => panic!("expected linked Retry, got {other:?}"),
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
            ClientMsg::Retry { job_id, .. } if job_id == rumi.job_id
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
    fn short_session_keeps_the_fail_streak() {
        assert!(!reset_fail_streak(None));
        assert!(!reset_fail_streak(Some(Duration::from_secs(1))));
        assert!(reset_fail_streak(Some(RECONNECT_STABLE)));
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

    #[test]
    fn submitted_lines_survive_disconnect_and_replay_once() {
        let mut ui = sample();
        ui.input = "第一句".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        let mut pos = None;
        room_key(&mut ui, enter(), &mut hist, &mut pos, None, &mut None);
        assert!(ui.toast.contains("连上后"), "{}", ui.toast);
        assert_eq!(ui.pending.len(), 1);
        assert!(ui.bubbles.iter().any(|b| b.text == "第一句"));
        let id1 = match &ui.pending[0] {
            ClientMsg::Say { id, text, .. } => {
                assert_eq!(text, "第一句");
                assert!(!id.is_empty());
                id.clone()
            }
            other => panic!("{other:?}"),
        };

        ui.input = "第二句".into();
        ui.cursor = ui.input.chars().count();
        room_key(&mut ui, enter(), &mut hist, &mut pos, None, &mut None);
        assert_eq!(ui.pending.len(), 2);
        assert!(ui.input.is_empty());

        apply_server(
            &mut ui,
            ServerMsg::Ok {
                name: "alice".into(),
                peers: vec!["alice".into()],
                agents: vec![],
                room: vec![Hist::Msg {
                    id: id1.clone(),
                    scope: Scope::Room,
                    from: "alice".into(),
                    to: None,
                    text: "第一句".into(),
                    ts: 1,
                }],
                dm: vec![],
                owned: vec![],
                devices: vec![],
                backends: vec![],
            },
        );
        assert_eq!(ui.pending.len(), 1);
        assert_eq!(ui.bubbles.iter().filter(|b| b.text == "第一句").count(), 1);

        let (tx, mut rx) = mpsc::channel(4);
        flush_pending(&mut ui, Some(&tx));
        match rx.try_recv().unwrap() {
            ClientMsg::Say { id, text, .. } => {
                assert_eq!(text, "第二句");
                assert_ne!(id, id1);
                apply_server(
                    &mut ui,
                    ServerMsg::Msg {
                        id,
                        scope: Scope::Room,
                        from: "alice".into(),
                        to: None,
                        text: "第二句".into(),
                        ts: 2,
                    },
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.pending.is_empty());
        assert_eq!(ui.bubbles.iter().filter(|b| b.text == "第二句").count(), 1);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn spool_keeps_unacked_submits_for_the_next_process() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-spool-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ui = sample();
        ui.spool_path = Some(dir.join("spool").join("old.json"));
        ui.input = "别丢".into();
        ui.cursor = ui.input.chars().count();
        room_key(
            &mut ui,
            enter(),
            &mut Vec::new(),
            &mut None,
            None,
            &mut None,
        );
        assert!(ui.spool_path.as_ref().unwrap().is_file());
        let loaded = load_spool(&dir, "new");
        assert_eq!(loaded.len(), 1);
        assert!(matches!(&loaded[0], ClientMsg::Say { text, .. } if text == "别丢"));
        assert!(!dir.join("spool").join("old.json").exists());
        assert!(dir.join("spool").join("new.json").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn sample() -> UiState {
        UiState {
            name: "alice".into(),
            peers: vec!["alice".into(), "bob".into()],
            devices: Vec::new(),
            agents: Vec::new(),
            mounts: Vec::new(),
            backends: Vec::new(),
            places: HashMap::new(),
            drop_voice: None,
            rewarm: None,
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
            images: Vec::new(),
            cursor: 0,
            scroll: 0,
            follow: true,
            toast: String::new(),
            accept_dm: true,
            allow_tools: false,
            queued: 0,
            spin: 1,
            unread: HashSet::new(),
            login: String::new(),
            host_name: "mbp".into(),
            busy: false,
            want_join: None,
            view_h: 10,
            comp_i: 0,
            comp_key: String::new(),
            stop_queued: false,
            stop_side: false,
            want_restart: false,
            want_reload: false,
            want_update: false,
            want_reconnect: false,
            palette: Palette::vivid(),
            selectable_lines: Vec::new(),
            transcript_origin: (0, 0),
            transcript_size: (0, 0),
            selection_anchor: None,
            selection_end: None,
            ask_marks: Vec::new(),
            reply_marks: Vec::new(),
            name_marks: Vec::new(),
            active_expanded: false,
            active_toggle: None,
            tasks: tasks::State::default(),
            pending: Vec::new(),
            spool_path: None,
        }
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::empty())
    }

    fn tab() -> KeyEvent {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::empty())
    }

    fn complete() -> KeyEvent {
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)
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
            let mut x = 0;
            while x < buf.area.width {
                let cell = &buf[(x, y)];
                text.push_str(cell.symbol());
                x += UnicodeWidthStr::width(cell.symbol()).max(1) as u16;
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
        assert_eq!(sanitize_name("奇犽的 Mac"), "奇犽的Mac");
        assert_eq!(sanitize_name("a/b"), "ab");
        assert_eq!(sanitize_name("   "), "local");
        let dir = std::env::temp_dir().join(format!("rumi-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("RUMI_CONFIG_DIR", &dir);
        save_name("ada");
        assert_eq!(saved_name().as_deref(), Some("ada"));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::remove_var("RUMI_CONFIG_DIR");
    }

    #[test]
    fn workspace_build_stamp_tracks_latest_file_change() {
        let dir = std::env::temp_dir().join(format!("rumi-workspace-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let src = dir.join("src/lib.rs");
        std::fs::write(&src, "pub fn hi() {}\n").unwrap();

        let first = workspace_build_stamp(&dir).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&src, "pub fn hi() { println!(\"boom\"); }\n").unwrap();
        let second = workspace_build_stamp(&dir).unwrap();

        assert_ne!(first, second, "source changes should produce a newer workspace stamp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn presence_hint_labels_phone_and_desktop() {
        let mut ui = sample();
        assert_eq!(presence_hint(&ui, "bob"), "在线");
        ui.devices = vec![
            Device {
                name: "ada".into(),
                device: "MacBook".into(),
                kind: ClientKind::Desktop,
            },
            Device {
                name: "ada".into(),
                device: "Pixel".into(),
                kind: ClientKind::Phone,
            },
        ];
        ui.peers = vec!["ada".into()];
        ui.name = "cara".into();
        assert_eq!(presence_hint(&ui, "ada"), "桌面 · MacBook、手机 · Pixel");
        assert_eq!(online_label(&ui), "2 端在线");
        let hits = peer_hits(&ui, "", 0, 0, true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].show, "@ada");
        assert_eq!(hits[0].hint, "桌面 · MacBook、手机 · Pixel");
    }

    #[test]
    fn note_and_pulse_do_not_become_chat_rows() {
        let mut ui = sample();
        let before = ui.bubbles.len();
        for phase in [Phase::Note, Phase::Pulse] {
            apply_server(
                &mut ui,
                ServerMsg::Prog {
                    job_id: "j".into(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    runner: "bob".into(),
                    to: None,
                    phase,
                    text: "先看输入框".into(),
                    ts: 2,
                },
            );
        }
        assert_eq!(ui.bubbles.len(), before);
        assert!(ui.bubbles.iter().all(|b| b.text != "先看输入框"));
        assert!(ui.bubbles.iter().any(|b| b.phase == Phase::Thinking));
    }

    #[test]
    fn task_plan_stays_in_working_area_and_summaries_stay_separate() {
        let mut ui = sample();
        ui.bubbles.clear();
        let update = |id: &str, phase, text: &str| ServerMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: "ada".into(),
            runner: "bob".into(),
            to: None,
            phase,
            text: text.into(),
            ts: 1_700_000_000_000,
        };
        apply_server(&mut ui, update("first", Phase::Thinking, "准备处理"));
        apply_server(
            &mut ui,
            update(
                "first",
                Phase::Note,
                "当前：监听请求\n接下来：核对 templates\n接下来：复验列表",
            ),
        );
        apply_server(
            &mut ui,
            update("first", Phase::Thinking, "检索 · templates"),
        );
        let mut term = Terminal::new(TestBackend::new(72, 20)).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("检索 · templates"), "{text}");
        assert!(!text.contains("当前："), "{text}");
        assert!(!text.contains("复验列表"), "{text}");
        let progress = text
            .lines()
            .find(|line| line.contains("检索 · templates"))
            .unwrap();
        assert!(progress.contains("bob · copilot"), "{text}");
        assert!(!text.contains("接下来："), "{text}");
        assert_eq!(ui.bubbles.len(), 1);
        assert!(ui.bubbles[0].text.is_empty());
        assert!(ui.reply_marks.is_empty(), "过程不能引用成会话");
        apply_server(&mut ui, update("first", Phase::Done, "第一份总结"));
        apply_server(&mut ui, update("first", Phase::Note, "过期进度"));
        assert_eq!(ui.bubbles[0].text, "第一份总结");
        assert!(ui.bubbles[0].status.is_empty());
        apply_server(&mut ui, update("second", Phase::Done, "第二份总结"));
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert_eq!(text.matches("bob · copilot").count(), 2, "{text}");
        assert!(!text.contains("接下来："), "{text}");
        assert!(!text.contains("收到："), "{text}");
        assert_eq!(ui.reply_marks.len(), 2, "每个任务总结单独引用");
    }

    #[test]
    fn live_stays_under_system_message() {
        let mut ui = sample();
        apply_server(
            &mut ui,
            ServerMsg::Sys {
                text: "收到".into(),
                ts: 3,
            },
        );
        apply_server(
            &mut ui,
            ServerMsg::Msg {
                id: "later".into(),
                scope: Scope::Room,
                from: "carol".into(),
                to: None,
                text: "后来的话".into(),
                ts: 4,
            },
        );
        let sys = ui.bubbles.iter().position(|b| b.text == "收到").unwrap();
        let msg = ui
            .bubbles
            .iter()
            .position(|b| b.text == "后来的话")
            .unwrap();
        let spin = ui
            .bubbles
            .iter()
            .position(|b| b.phase == Phase::Thinking)
            .unwrap();
        assert!(sys < spin, "system message should sit above the spinner");
        assert!(msg < spin, "history should not land under the spinner");
        assert!(sys < msg);
    }

    #[test]
    fn task_tabs_keyboard_preserves_draft_chat_scroll_and_running_work() {
        let mut ui = sample();
        let template = ui.bubbles[0].clone();
        for i in 0..50 {
            let mut bubble = template.clone();
            bubble.text = format!("history-{i}");
            ui.bubbles.push(bubble);
        }
        ui.input = "draft".into();
        ui.cursor = 5;
        ui.follow = false;
        ui.scroll = 12;
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let scroll = ui.scroll;
        let bubbles = ui.bubbles.len();
        let (cancel, cancelled) = watch::channel(false);
        let mut active = Some(Inflight {
            cancel,
            job: job("running"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let (tx, mut rx) = mpsc::channel(2);
        room_key(
            &mut ui,
            tab(),
            &mut Vec::new(),
            &mut None,
            Some(&tx),
            &mut active,
        );
        assert!(ui.tasks.page == tasks::Page::Tasks);
        assert_eq!(ui.input, "draft");
        assert_eq!(ui.cursor, 5);
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(!frame_text(&terminal).contains("history-"));
        assert_eq!(ui.scroll, scroll);
        assert!(ui.ask_marks.is_empty() && ui.reply_marks.is_empty() && ui.name_marks.is_empty());
        press(
            &mut ui,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
        assert_eq!(ui.scroll, scroll);
        press(&mut ui, complete());
        assert_eq!(ui.input, "draft");
        assert!(ui.tasks.page == tasks::Page::Tasks);
        press(
            &mut ui,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.tasks.page == tasks::Page::Current);
        assert!(frame_text(&terminal).contains("history-"));
        assert_eq!(ui.scroll, scroll);
        assert_eq!(ui.input, "draft");
        assert!(!ui.follow);
        assert_eq!(ui.bubbles.len(), bubbles);
        assert!(active.is_some() && !*cancelled.borrow());
        assert!(rx.try_recv().is_err());
        ui.input = "/up".into();
        ui.cursor = 3;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/update");
        ui.input = "@b".into();
        ui.cursor = 2;
        press(&mut ui, KeyEvent::new(KeyCode::Null, KeyModifiers::CONTROL));
        assert_eq!(ui.input, "@bob ");
    }

    #[test]
    fn tab_prefers_completion_and_backtab_selects_previous() {
        let mut ui = sample();
        for (input, completed) in [
            ("/up", "/update"),
            ("@b", "@bob "),
            ("/name ", "/name mbp "),
        ] {
            ui.input = input.into();
            ui.cursor = ui.input.chars().count();
            press(&mut ui, tab());
            assert_eq!(ui.input, completed);
            assert!(ui.tasks.page == tasks::Page::Current);
        }
        ui.input = "/".into();
        ui.cursor = 1;
        let last = hits(&ui).last().unwrap().replace.clone();
        press(
            &mut ui,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        assert_eq!(ui.input, "/");
        assert!(ui.tasks.page == tasks::Page::Current);
        press(&mut ui, tab());
        assert_eq!(ui.input, last);
        assert!(ui.tasks.page == tasks::Page::Current);
    }

    #[test]
    fn tasks_page_does_not_edit_paste_or_submit_hidden_draft() {
        let mut ui = sample();
        ui.input = "/clear".into();
        ui.cursor = 3;
        tasks::set_page(&mut ui, tasks::Page::Tasks);
        let (tx, mut rx) = mpsc::channel(2);
        let mut history = InputHist {
            items: vec!["old draft".into()],
            pos: Some(0),
        };
        for event in [
            Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            Event::Key(enter()),
            Event::Key(complete()),
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
            Event::Paste("hidden paste".into()),
        ] {
            assert!(!handle_key(
                &mut ui,
                event,
                &mut history,
                Some(&tx),
                &mut None
            ));
        }
        apply_paste(&mut ui, Ok(clipboard::Content::Text("clipboard".into())));
        apply_paste(&mut ui, Ok(clipboard::Content::Image(image())));
        assert_eq!(ui.input, "/clear");
        assert_eq!(ui.cursor, 3);
        assert!(ui.images.is_empty());
        assert_eq!(history.items, ["old draft"]);
        assert_eq!(history.pos, Some(0));
        assert!(rx.try_recv().is_err());
        ui.input = "/cl".into();
        press(&mut ui, tab());
        assert!(ui.tasks.page == tasks::Page::Current);
        assert_eq!(ui.input, "/cl");
        press(&mut ui, tab());
        assert_eq!(ui.input, "/clear");
    }

    #[test]
    fn slash_and_at_complete() {
        let mut ui = sample();
        ui.input = "/up".into();
        ui.cursor = 3;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/update");

        ui.input = "@b".into();
        ui.cursor = 2;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@bob ");

        ui.input = "/name ".into();
        ui.cursor = 6;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/name mbp ");
    }

    #[test]
    fn reload_completes_and_requests_hub_restart_without_sending_chat() {
        let mut ui = sample();
        ui.input = "/rel".into();
        ui.cursor = 4;
        press(&mut ui, complete());
        assert_eq!(ui.input, "/reload");
        let (tx, mut rx) = mpsc::channel(2);
        assert!(!handle_cmd(&mut ui, "/reload", Some(&tx), &mut None));
        assert!(ui.want_reload);
        assert!(!ui.want_restart);
        assert!(rx.try_recv().is_err());

        assert!(handle_cmd(&mut ui, "/restart", Some(&tx), &mut None));
        assert!(ui.want_restart);
        assert!(CMDS.iter().any(|(name, _, _)| *name == "reload"));
    }

    #[test]
    fn at_list_hides_self() {
        let mut ui = sample();
        ui.input = "@".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(!shows.iter().any(|s| s == "@alice"), "{shows:?}");
        assert!(shows.iter().any(|s| s == "@bob"), "{shows:?}");
        assert!(shows.iter().any(|s| s == "@rumi-bot"), "{shows:?}");
        assert!(
            !shows.iter().any(|s| s == "@copilot" || s == "@rumi"),
            "{shows:?}"
        );

        ui.input = "/name ".into();
        ui.cursor = 6;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(shows.iter().any(|s| s == "alice"), "{shows:?}");
    }

    #[test]
    fn unnamed_names_from_slash_and_tab_fills_host() {
        let mut ui = sample();
        ui.name.clear();
        ui.peers.clear();
        ui.host_name = "mbp".into();
        press(&mut ui, tab());
        assert_eq!(ui.input, "/mbp");
        ui.input = "/".into();
        ui.cursor = 1;
        press(&mut ui, tab());
        assert_eq!(ui.input, "/mbp");
        press(&mut ui, enter());
        assert_eq!(ui.want_join.as_deref(), Some("mbp"));

        ui.want_join = None;
        ui.name.clear();
        let mut inflight = None;
        handle_cmd(&mut ui, "/name", None, &mut inflight);
        assert_eq!(ui.want_join.as_deref(), Some("mbp"));

        ui.want_join = None;
        handle_cmd(&mut ui, "/name 奇犽", None, &mut inflight);
        assert_eq!(ui.want_join.as_deref(), Some("奇犽"));

        ui.want_join = None;
        ui.input = "/name ".into();
        ui.cursor = ui.input.chars().count();
        press(&mut ui, tab());
        assert_eq!(ui.input, "/name mbp ");

        handle_cmd(&mut ui, "你好", None, &mut inflight);
        assert_eq!(ui.toast, "先 /name 起名");

        let (tx, mut rx) = mpsc::channel(1);
        ui.name = "alice".into();
        handle_cmd(&mut ui, "/name ada", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Rename { name } => assert_eq!(name, "ada"),
            other => panic!("{other:?}"),
        }
        assert!(ui.want_join.is_none());
    }

    #[test]
    fn rename_and_naming_are_one_command() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| (h.show, h.hint)).collect();
        assert!(
            shows.iter().any(|(s, h)| s == "/name" && h == "命名"),
            "{shows:?}"
        );
        assert!(!shows.iter().any(|(s, _)| s == "/名称"), "{shows:?}");

        ui.name.clear();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(shows.iter().any(|s| s == "/name"), "{shows:?}");
        assert!(!shows.iter().any(|s| s == "/名称"), "{shows:?}");

        let (tx, mut rx) = mpsc::channel(1);
        ui.name = "alice".into();
        let mut inflight = None;
        handle_cmd(&mut ui, "/名称 ada", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Rename { name } => assert_eq!(name, "ada"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn room_command_is_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(!shows.iter().any(|s| s == "/room"), "{shows:?}");

        ui.view = View::Dm("bob".into());
        let mut inflight = None;
        handle_cmd(&mut ui, "/room", None, &mut inflight);
        assert!(matches!(ui.view, View::Dm(_)));
        assert_eq!(ui.toast, "未知命令 /room");
    }

    #[test]
    fn grant_and_revoke_commands_are_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(
            !shows.iter().any(|s| s == "/grant" || s == "/revoke"),
            "{shows:?}"
        );

        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/grant bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /grant");
        handle_cmd(&mut ui, "/revoke bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /revoke");
    }

    #[test]
    fn msg_and_open_commands_are_gone() {
        let mut ui = sample();
        ui.input = "/".into();
        ui.cursor = 1;
        let shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(
            !shows.iter().any(|s| s == "/msg" || s == "/open"),
            "{shows:?}"
        );

        ui.input = "/msg ".into();
        ui.cursor = 5;
        let name_shows: Vec<_> = hits(&ui).into_iter().map(|h| h.show).collect();
        assert!(name_shows.is_empty(), "{name_shows:?}");

        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/msg bob 看一下", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /msg");
        assert!(matches!(ui.view, View::Room));
        handle_cmd(&mut ui, "/open bob", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "未知命令 /open");
        assert!(matches!(ui.view, View::Room));
    }

    #[test]
    fn compact_routes_current_column_without_clearing_bubbles() {
        let mut ui = sample();
        let before = ui.bubbles.len();
        let (tx, mut rx) = mpsc::channel(1);
        let mut inflight = None;
        handle_cmd(&mut ui, "/compact", Some(&tx), &mut inflight);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientMsg::Compact { to: None }
        ));
        ui.view = View::Dm("bob".into());
        handle_cmd(&mut ui, "/compact", Some(&tx), &mut inflight);
        assert!(
            matches!(rx.try_recv().unwrap(), ClientMsg::Compact { to: Some(peer) } if peer == "bob")
        );
        handle_cmd(&mut ui, "/compact all", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert_eq!(ui.toast, "用法 /compact");
        apply_server(&mut ui, ServerMsg::Compacted { chars: 120 });
        assert!(ui.toast.contains("120"));
        assert_eq!(ui.bubbles.len(), before);
        handle_cmd(&mut ui, "/compact", None, &mut inflight);
        assert!(ui.toast.contains("还没连上"));
    }

    #[test]
    fn clear_opens_a_fresh_column() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut ui = sample();
        ui.bubbles.push(Bubble {
            job_id: None,
            scope: Scope::Dm,
            peer: Some("bob".into()),
            kind: Kind::Human,
            from: "alice".into(),
            text: "悄悄".into(),
            status: String::new(),
            phase: Phase::Done,
            ts: 2,
        });
        let mut inflight = None;
        handle_cmd(&mut ui, "/clear", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Clear { to } => assert!(to.is_none()),
            other => panic!("{other:?}"),
        }
        let (cancel, seen) = watch::channel(false);
        let mut running = Some(Inflight {
            cancel,
            job: job("run"),
            gen: 1,
            log: Arc::new(Mutex::new(RunLog::default())),
        });
        let mut dm = job("dm");
        dm.scope = Scope::Dm;
        dm.asker = "bob".into();
        dm.to = Some("alice".into());
        let mut queue = VecDeque::from([dm]);
        let mut voices = HashMap::new();
        drop_cleared_work(
            &mut running,
            &mut None,
            &mut queue,
            &mut voices,
            Scope::Room,
            "",
            "",
            &ui.name,
        );
        apply_server(
            &mut ui,
            ServerMsg::Cleared {
                scope: Scope::Room,
                a: String::new(),
                b: String::new(),
            },
        );
        assert!(running.is_none());
        assert!(*seen.borrow());
        assert_eq!(queue.len(), 1);
        assert!(ui.bubbles.iter().all(|b| b.scope != Scope::Room));
        assert!(ui.bubbles.iter().any(|b| b.text == "悄悄"));
        assert_eq!(ui.toast, "已清空");
        let (lines, _, _, _, _) = transcript::lines(&ui, 40);
        let shown: String = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.content.clone()))
            .collect();
        assert!(shown.contains("还没有话"), "{shown}");

        ui.view = View::Dm("bob".into());
        handle_cmd(&mut ui, "/clear", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Clear { to } => assert_eq!(to.as_deref(), Some("bob")),
            other => panic!("{other:?}"),
        }
    }

    /// The data dir is process-wide; give the name a duty so tests do not depend on order.
    fn give_duty(name: &str) {
        if let Some(dir) = crate::data_dir() {
            let agents = dir.join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            std::fs::write(agents.join(format!("{name}.md")), "测试职责").unwrap();
        }
    }

    #[test]
    fn agent_command_mounts_and_at_routes() {
        give_duty("coder");
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        let mut inflight = None;
        handle_cmd(&mut ui, "/agent coder", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount {
                name,
                on,
                cwd,
                context,
            } => {
                assert_eq!(name, "coder");
                assert!(on);
                assert!(cwd.is_none());
                assert!(context.is_none());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(ui.mounts, vec!["coder".to_string()]);
        assert_eq!(ui.toast, "挂上 coder");

        ui.input = "@code".into();
        ui.cursor = 5;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@coder ");

        ui.input = "@coder 看".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        let mut pos = None;
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut pos,
            Some(&tx),
            &mut inflight,
        );
        match rx.try_recv().unwrap() {
            ClientMsg::Say { ask, runner, .. } => {
                assert!(ask);
                assert_eq!(runner.as_deref(), Some("coder"));
            }
            other => panic!("{other:?}"),
        }

        handle_cmd(&mut ui, "/agent -coder", Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount { name, on, .. } => {
                assert_eq!(name, "coder");
                assert!(!on);
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.mounts.is_empty());
        assert_eq!(ui.drop_voice.as_deref(), Some("coder"));
    }

    #[test]
    fn agent_without_a_name_lists_state_and_away_names_do_not_send() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        ui.backends = vec![
            Backend {
                name: "coder".into(),
                owner: "alice".into(),
                state: "ready".into(),
                cwd: String::new(),
                context: String::new(),
            },
            Backend {
                name: "vision".into(),
                owner: "bob".into(),
                state: "mounted".into(),
                cwd: String::new(),
                context: String::new(),
            },
        ];
        let mut inflight = None;
        handle_cmd(&mut ui, "/agent", Some(&tx), &mut inflight);
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("coder 就绪"), "{}", ui.toast);
        assert!(ui.toast.contains("vision 已挂"), "{}", ui.toast);

        ui.input = "@vision 写".into();
        ui.cursor = ui.input.chars().count();
        let mut hist = Vec::new();
        room_key(
            &mut ui,
            enter(),
            &mut hist,
            &mut None,
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("已挂"), "{}", ui.toast);
    }

    #[test]
    fn agent_command_checks_paths_and_lists_without_the_role_body() {
        give_duty("max-restaurant");
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        let mut inflight = None;
        let root = std::env::temp_dir().join(format!(
            "rumi-ui-agent-{}-{}",
            std::process::id(),
            crate::protocol::nid()
        ));
        let work = root.join("repo");
        let role = root.join("role.md");
        std::fs::create_dir_all(&work).unwrap();
        let secret = "SECRET_ROLE_BODY 不要出现在房间里";
        std::fs::write(&role, secret).unwrap();
        let arg = format!(
            "max-restaurant --cwd {} --context {}",
            work.display(),
            role.display()
        );
        handle_cmd(&mut ui, &format!("/agent {arg}"), Some(&tx), &mut inflight);
        match rx.try_recv().unwrap() {
            ClientMsg::Mount {
                name,
                on,
                cwd,
                context,
            } => {
                assert_eq!(name, "max-restaurant");
                assert!(on);
                assert_eq!(
                    cwd.as_deref(),
                    Some(std::fs::canonicalize(&work).unwrap().to_str().unwrap())
                );
                assert_eq!(
                    context.as_deref(),
                    Some(std::fs::canonicalize(&role).unwrap().to_str().unwrap())
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(ui.toast.contains("挂上 max-restaurant"), "{}", ui.toast);
        assert!(ui.toast.contains("上下文"), "{}", ui.toast);
        assert!(!ui.toast.contains(secret), "{}", ui.toast);

        handle_cmd(
            &mut ui,
            "/agent max-restaurant --cwd /no/such/rumi-dir",
            Some(&tx),
            &mut inflight,
        );
        assert!(rx.try_recv().is_err());
        assert!(ui.toast.contains("工作目录不存在"), "{}", ui.toast);
        assert!(!ui.toast.contains(secret));

        handle_cmd(
            &mut ui,
            &format!("/agent max-restaurant --context {}", work.display()),
            Some(&tx),
            &mut inflight,
        );
        assert!(ui.toast.contains("上下文不是文件"), "{}", ui.toast);

        handle_cmd(&mut ui, "/agent", Some(&tx), &mut inflight);
        assert!(ui.toast.contains("有上下文"), "{}", ui.toast);
        assert!(
            ui.toast.contains("repo") || ui.toast.contains(&work.display().to_string()),
            "{}",
            ui.toast
        );
        assert!(!ui.toast.contains(secret), "{}", ui.toast);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_agent_completes_and_asks() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = sample();
        ui.input = "@r".into();
        ui.cursor = 2;
        press(&mut ui, complete());
        assert_eq!(ui.input, "@rumi-bot ");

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
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "@copilot 看一下");
                assert_eq!(prompt_text(&text), "看一下");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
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
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "@bob 看");
                assert_eq!(prompt_text(&text), "看");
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
            ("看一下 @copilot", "看一下", Some(RUMI)),
            ("帮我 @copilot 看一下", "帮我 看一下", Some(RUMI)),
            ("看一下@copilot", "看一下", Some(RUMI)),
            ("帮我@copilot看一下", "帮我 看一下", Some(RUMI)),
            ("看 @bob", "看", Some("bob")),
            ("看一下 @rumi", "看一下", Some(RUMI)),
            ("看一下 @rumi-bot", "看一下", Some(RUMI)),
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
                    ..
                } => {
                    assert_eq!(got, input, "{input}");
                    assert_eq!(prompt_text(&got), text, "{input}");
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
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "user@bob.com");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn enter_sends_bare_room_text_to_rumi() {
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
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
                assert_eq!(text, "你好");
                assert!(ask);
                assert_eq!(runner.as_deref(), Some(RUMI));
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
        assert_eq!(ui.toast, "还没连上，丢不出去");

        let (tx, mut rx) = mpsc::channel(1);
        hand_error(&mut ui, Some(&tx), 5, 2);
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                text, ask, runner, ..
            } => {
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
    fn hint_is_dim_and_each_action_has_its_own_line() {
        let mut ui = sample();
        ui.toast = "已丢给 rumi".into();
        let line = super::status::hint(&ui, 48);
        assert_eq!(line.spans[0].style.fg, Some(ui.palette.dim));
        assert_ne!(ui.palette.dim, ui.palette.gold);
        assert!(line
            .spans
            .iter()
            .all(|s| s.style.fg != Some(ui.palette.gold)));

        press(
            &mut ui,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert!(ui.toast.is_empty(), "typing clears the previous hint");
        ui.input.clear();
        ui.cursor = 0;

        ui.view = View::Dm("bob".into());
        let dm = hint_text(&ui);
        assert!(dm.contains("私信 · bob"), "{dm}");
        assert!(dm.contains("命令"), "{dm}");
        assert!(!dm.contains("已丢给"), "{dm}");

        ui.view = View::Room;
        ui.busy = true;
        let again = hint_text(&ui);
        assert!(again.contains("重连中"), "{again}");
        assert!(!again.contains("命令"), "{again}");

        ui.name.clear();
        let boot = hint_text(&ui);
        assert!(boot.contains("连接中"), "{boot}");
        assert!(!boot.contains("重连中"), "{boot}");

        ui.busy = false;
        ui.name = "ada".into();
        ui.queued = 2;
        let queued = super::status::hint(&ui, 48);
        let queued_text = hint_text(&ui);
        assert!(queued_text.contains("排队 2"), "{queued_text}");
        assert!(queued
            .spans
            .iter()
            .all(|s| s.style.fg != Some(ui.palette.gold)));

        let mut inflight = None;
        room_key(
            &mut ui,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut Vec::new(),
            &mut None,
            None,
            &mut inflight,
        );
        assert_eq!(ui.toast, "Esc 已停");
        handle_cmd(&mut ui, "/stop", None, &mut inflight);
        assert_eq!(ui.toast, "/stop 已停");
        ui.queued = 1;
        let quit = handle_key(
            &mut ui,
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            &mut InputHist::default(),
            None,
            &mut inflight,
        );
        assert!(!quit);
        assert_eq!(ui.toast, "Ctrl-C 已停");

        ui.toast = "Ctrl-C 已停".into();
        handle_key(
            &mut ui,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            &mut InputHist::default(),
            None,
            &mut inflight,
        );
        assert!(ui.toast.is_empty(), "scroll clears the previous hint");
    }

    fn hint_text(ui: &UiState) -> String {
        super::status::hint(ui, 48)
            .spans
            .iter()
            .map(|s| s.content.to_string())
            .collect()
    }

    #[test]
    fn reply_icon_quotes_into_the_composer() {
        let mut ui = sample();
        ui.reply_marks = vec![ReplyHit {
            x: 4,
            y: 2,
            w: 2,
            text: "↩ bob：登录态用什么存".into(),
        }];
        click_reply(&mut ui, 4, 2);
        assert_eq!(ui.input, "↩ bob：登录态用什么存\n");
        assert_eq!(ui.cursor, ui.input.chars().count());
        assert_eq!(ui.toast, "在回这句");

        ui.input.push_str("接着说");
        ui.cursor = ui.input.chars().count();
        ui.reply_marks[0].text = "↩ alice：另一句".into();
        click_reply(&mut ui, 5, 2);
        assert_eq!(ui.input, "↩ alice：另一句\n接着说");
        assert_eq!(ui.cursor, ui.input.chars().count());

        let kept = ui.input.clone();
        assert!(!click_reply(&mut ui, 0, 0));
        assert_eq!(ui.input, kept);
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
    }
}
