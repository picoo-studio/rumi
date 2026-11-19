//! 会话事件循环：键盘、网络、任务完成都是 Note。主循环不 sync 等 Copilot。
//! Job：hub 调度三槽后台池，独立前台槽只回答和派发，不中断后台。
//! 不要对旧 job_id 发 Prog。完成回推：Prog 发回 hub，由房间汇合。/stop 才清队列。
//! /clear 清空当前这列。hub 丢掉这段历史，下一句没有最近。
//! 画面在同目录的部位文件里。这里不要加绘制。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Stdout, Write};
use std::path::PathBuf;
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
use ratatui::Terminal;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::agent::copilot;
#[cfg(test)]
use crate::agent::copilot::Ev;
use crate::cli::ensure_hub;
use crate::client::execution::*;
use crate::client::identity::*;
use crate::client::mention::*;
use crate::client::run_log::*;
use crate::client::theme::{self, Palette};
use crate::protocol::{
    valid_name, validate_images, Backend, ClientKind, ClientMsg, Device, Hist, Image, Phase, Scope,
    ServerMsg, RUMI, STOPPED,
};
use crate::wire::{read_msg, skippable_frame, write_msg};

mod activity;
mod attachments;
mod clipboard;
mod composer;
mod frame;
mod paint;
mod progress;
mod status;
mod suggest;
mod task_view;
mod tasks;
mod term_links;
mod transcript;

use frame::draw;

const WHEEL: usize = 3;
const RECONNECT_MAX: u32 = 6;
const RECONNECT_STABLE: Duration = Duration::from_secs(8);

mod agents;
mod commands;
mod completion;
mod cron;
mod input;
mod jobs_queue;
mod jobs_run;
mod mentions;
mod net_apply;
mod reconnect;
mod state;
mod terminal;

pub use super::ClientOpts;
use agents::*;
use commands as base_commands;
use commands::{hand_error, restore_pending_send};
use completion::*;
use input::*;
use jobs_queue::*;
use jobs_run::*;
use mentions::*;
use net_apply::*;
use reconnect::*;
use state::*;
use terminal::*;

pub async fn run_client(opts: ClientOpts) -> io::Result<bool> {
    let started = std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|meta| meta.modified())?;
    let _runtime =
        crate::device_state::Registration::new(&opts.data, "tui").map_err(io::Error::other)?;
    let mut _device_reporter = None;
    crate::agent::tools::devices::configure(&opts.host, opts.port, &opts.token);
    let mut term = RawTerm::enter()?;
    let (tx, mut rx) = mpsc::unbounded_channel::<Note>();
    let release_tx = tx.clone();
    crate::release::spawn_check(opts.data.clone(), move |text| {
        let _ = release_tx.send(Note::ReleaseCheck(text));
    });
    let _keys = spawn_keys(tx.clone());
    let host_name = machine_name();
    let login = if let Some(name) = opts.name.clone() {
        name
    } else {
        saved_name().unwrap_or_default()
    };
    let mut ui = UiState {
        name: String::new(),
        session: format!("tui-{}-{}", std::process::id(), crate::protocol::nid()),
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
        task_pool: None,
        input: String::new(),
        images: Vec::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        pending_send: VecDeque::new(),
        accept_dm: opts.accept_dm,
        allow_tools: opts.allow_tools,
        queued: 0,
        spin: 0,
        unread: HashSet::new(),
        login,
        host_name,
        linked_device_count: crate::client::device::linked_device_count(&opts.data),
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
        tasks: tasks::State::default(),
        term_links: term_links::State::default(),
        progress: progress::State::default(),
    };
    let mut net_tx: Option<mpsc::Sender<ClientMsg>> = None;
    let (link_tx, mut link_rx) = mpsc::channel(8);
    let link_bridge = match crate::client::term_uri::Bridge::start(link_tx) {
        Ok(bridge) => {
            ui.term_links.source = Some(bridge.source().into());
            Some(bridge)
        }
        Err(error) => {
            crate::log_err(&opts.data, &format!("外部终端链接入口不可用: {error}"));
            ui.toast = "外部链接入口不可用；可用应用内单击与键盘".into();
            None
        }
    };
    let mut recon_fails: u32 = 0;
    let mut up_at: Option<Instant> = None;
    let recon_gen = Arc::new(AtomicU64::new(0));
    let mut job_gen = 0u64;
    let mut reissue_wait: u32 = 0;
    let mut queue: VecDeque<JobReq> = VecDeque::new();
    let mut inflight: Option<Inflight> = None;
    let mut backgrounds: HashMap<String, Inflight> = HashMap::new();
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
    input_hist.one_shot.track_releases = term.iterm_key_releases;

    if !ui.login.is_empty() {
        ui.busy = true;
        ui.toast = "连接中".into();
        spawn_boot(
            tx.clone(),
            opts.host.clone(),
            opts.port,
            opts.token.clone(),
            ui.login.clone(),
            ui.session.clone(),
            opts.data.clone(),
            opts.edit,
        );
    }

    let mut version_check = tokio::time::interval(Duration::from_secs(3));
    let mut version_notified = false;
    let mut reload_pending = None;
    let mut update_running = false;
    loop {
        let idle = inflight.is_none()
            && side.is_none()
            && backgrounds.is_empty()
            && queue.is_empty()
            && voices.is_empty()
            && !update_running
            && !ui.busy
            && ui.input.is_empty();
        if reload_pending.is_some_and(|at| tokio::time::Instant::now() >= at) && idle {
            ui.want_restart = true;
            break;
        }
        term.draw(&mut ui)?;
        let thinking = ui
            .bubbles
            .iter()
            .any(|b| visible(b, &ui) && matches!(b.phase, Phase::Thinking | Phase::Streaming));
        let confirmation_wait = term_links::confirmation_wait(&ui);
        let note = tokio::select! {
            biased;
            note = rx.recv() => note,
            _ = version_check.tick() => {
                if !version_notified && crate::update::path_binary()
                    .is_some_and(|binary| crate::update::newer_binary(&binary, started))
                {
                    version_notified = true;
                    ui.toast = "已有新版本，/reload 生效".into();
                    reload_pending = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                }
                continue;
            }
            request = link_rx.recv(), if link_bridge.is_some() && !link_rx.is_closed() => {
                request.map(Note::TermOpen)
            }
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
            _ = tokio::time::sleep(Duration::from_secs(1)), if progress::enabled(&ui) => {
                continue;
            }
            _ = tokio::time::sleep(confirmation_wait.unwrap_or_default()), if confirmation_wait.is_some() => {
                continue;
            }
        };
        ui.spin = ui.spin.wrapping_add(1);
        let Some(note) = note else { break };
        match note {
            Note::TermOpen(request) => {
                term_links::handle_external_request(&mut ui, net_tx.as_ref(), request);
            }
            Note::Key(ev) => {
                if handle_key(&mut ui, ev, &mut input_hist, net_tx.as_ref(), &mut inflight) {
                    break;
                }
                if ui.want_reload {
                    ui.want_reload = false;
                    match crate::update::reload(
                        &opts.data,
                        &opts.host,
                        opts.port,
                        &opts.token,
                        started,
                    ) {
                        Ok((summary, reload_tui)) => {
                            ui.toast = summary;
                            if reload_tui {
                                reload_pending = Some(tokio::time::Instant::now());
                            }
                        }
                        Err(e) => {
                            crate::log_err(&opts.data, &format!("/reload: {e}"));
                            ui.toast = e;
                        }
                    }
                }
                if ui.want_update {
                    ui.want_update = false;
                    if update_running {
                        ui.toast = "更新仍在执行".into();
                        continue;
                    }
                    update_running = true;
                    ui.toast = "在编译".into();
                    let notes = tx.clone();
                    let data = opts.data.clone();
                    tokio::spawn(async move {
                        let result =
                            tokio::task::spawn_blocking(move || crate::update::run_at(&data))
                                .await
                                .map_err(|e| format!("更新任务失败：{e}"))
                                .and_then(|result| result);
                        let _ = notes.send(Note::Update(result));
                    });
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
                    for (_, job) in backgrounds.drain() {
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
                            ui.session.clone(),
                            opts.data.clone(),
                            opts.edit,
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
                                ui.session.clone(),
                                opts.data.clone(),
                                opts.edit,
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
                        _device_reporter = Some(crate::device_state::report(
                            opts.data.clone(),
                            cwd.clone(),
                            sx.clone(),
                        ));
                        net_tx = Some(sx);
                        let notes = tx.clone();
                        tokio::spawn(net_loop(read, write, sr, notes));
                        retain_replayable(&mut queue, &ui.name);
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
                        pump_backgrounds(
                            &inflight,
                            &mut backgrounds,
                            &mut queue,
                            net_tx.as_ref(),
                            &tx,
                            CopilotLoc {
                                bin: &bin,
                                cwd: &cwd,
                            },
                            &mut job_gen,
                        );
                        ui.queued = queue.len();
                        note_pump(&mut ui, &pump, again, true);
                        if let Some(note) = crate::cli::take_hub_note() {
                            ui.toast = note;
                        }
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
                            );
                        }
                    }
                }
            }
            Note::Clipboard(content) => apply_paste(&mut ui, content),
            Note::Srv(msg) => {
                if let ServerMsg::McpConfig {
                    config: Some(config),
                } = &msg
                {
                    if let Err(error) = crate::client::device::save_mcp_config(&opts.data, config) {
                        ui.toast = error;
                    }
                } else if let ServerMsg::Compact { id, prompt } = msg {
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
                } else if let ServerMsg::DeviceUpdate { sha } = msg {
                    if opts.port != 18787 {
                        if let Some(net) = net_tx.clone() {
                            let data = opts.data.clone();
                            let cwd = cwd.clone();
                            tokio::spawn(async move {
                                let _ = apply_freshness_update(net, data, cwd, sha).await;
                            });
                        }
                    }
                } else if matches!(msg, ServerMsg::Job { .. }) {
                    let req = JobReq::from_server(msg, &ui.name).expect("job frame");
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
                    } else if !req.foreground {
                        if tracked(&inflight, &side, &backgrounds, &queue, &req.job_id) {
                            continue;
                        }
                        if background_count(&inflight, &backgrounds)
                            < crate::protocol::BACKGROUND_SLOTS
                        {
                            if let Some(net) = net_tx.clone() {
                                reissue_wait = reissue_wait.saturating_sub(1);
                                job_gen = job_gen.wrapping_add(1);
                                let id = req.job_id.clone();
                                let running =
                                    start_job(req, net, tx.clone(), &bin, &cwd, true, job_gen);
                                backgrounds.insert(id, running);
                            }
                        } else {
                            queue.push_back(req);
                            ui.queued = queue.len();
                        }
                    } else {
                        match admit(
                            inflight.is_some(),
                            side.is_some(),
                            req.foreground,
                            tracked(&inflight, &side, &backgrounds, &queue, &req.job_id),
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
                                    let log = inflight
                                        .as_ref()
                                        .map(|main| main.log.clone())
                                        .unwrap_or_default();
                                    reissue_wait = reissue_wait.saturating_sub(1);
                                    side_gen = side_gen.wrapping_add(1);
                                    side = Some(start_side(
                                        req,
                                        net,
                                        tx.clone(),
                                        &bin,
                                        &cwd,
                                        log,
                                        side_gen,
                                    ));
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
                        if let Some(job) = backgrounds.get(job_id) {
                            let _ = job.cancel.send(true);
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
                            &mut backgrounds,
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
                        if let Some(net) = &net_tx {
                            let snapshot = crate::client::device::local_update_snapshot();
                            let _ = net.try_send(ClientMsg::DeviceStatus {
                                sha: snapshot.sha,
                                update_state: snapshot.update_state,
                                update_error: snapshot.update_error,
                                deployment: Some(
                                    crate::device_state::collect_async(
                                        opts.data.clone(),
                                        cwd.clone(),
                                    )
                                    .await
                                    .map_err(io::Error::other)?,
                                ),
                            });
                            if net.try_send(ClientMsg::Tasks).is_err() {
                                ui.toast = "任务列表请求没发出去".into();
                            }
                            let _ = net.try_send(ClientMsg::Crons);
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
                ui.task_pool = None;
                commands::restore_pending_sends(&mut ui);
                let had_voices = !voices.is_empty();
                if suspend(&mut inflight, &mut side, &mut backgrounds, &mut queue) || had_voices {
                    reissue_wait = 0;
                }
                for (_, (_, mut job, cancel)) in voices.drain() {
                    let _ = cancel.send(true);
                    mark_reissue(&mut job);
                    queue.push_back(job);
                }
                retain_replayable(&mut queue, &ui.name);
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
                    schedule_reconnect(&mut ui, &mut recon_fails, &recon_gen, &tx, &opts, &why);
                }
            }
            Note::ReleaseCheck(text) => {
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
            Note::Update(result) => {
                update_running = false;
                apply_update_result(&mut ui, result);
            }
            Note::JobIdle(gen) => {
                let bg_id = backgrounds
                    .iter()
                    .find_map(|(id, job)| (job.gen == gen).then(|| id.clone()));
                let inflight_done = inflight.as_ref().is_some_and(|job| job.gen == gen);
                let stale = !inflight_done && bg_id.is_none();
                if inflight.as_ref().is_some_and(|j| j.gen == gen) {
                    inflight = None;
                }
                if let Some(id) = bg_id {
                    backgrounds.remove(&id);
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
                pump_backgrounds(
                    &inflight,
                    &mut backgrounds,
                    &mut queue,
                    net_tx.as_ref(),
                    &tx,
                    CopilotLoc {
                        bin: &bin,
                        cwd: &cwd,
                    },
                    &mut job_gen,
                );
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
                pump_backgrounds(
                    &inflight,
                    &mut backgrounds,
                    &mut queue,
                    net_tx.as_ref(),
                    &tx,
                    CopilotLoc {
                        bin: &bin,
                        cwd: &cwd,
                    },
                    &mut job_gen,
                );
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

const AIDE_PREVIEW_HEADER: &str = "【/aide 草稿预览｜未提交】";
const AIDE_CONFIRM: &str = "/aide confirm";
const AIDE_CANCEL: &str = "/aide cancel";
const AIDE_RUNNER: &str = "max-bridge";

pub(super) fn handle_cmd(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    if let Some(exit) = handle_aide_cmd(ui, text, net_tx) {
        return exit;
    }
    if auto_submit_aide_for_declared_agent(ui, text, net_tx) {
        return false;
    }
    base_commands::handle_cmd(ui, text, net_tx, inflight)
}

fn handle_aide_cmd(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
) -> Option<bool> {
    let Some(rest) = text
        .strip_prefix("/aide")
        .filter(|_| !attachments::starts_with_image(text))
    else {
        return None;
    };
    let raw = rest.trim();
    if raw.is_empty() {
        ui.toast =
            "用法 /aide 一句话需求描述（生成草稿）；/aide confirm 提交；/aide cancel 取消".into();
        return Some(false);
    }
    if raw == "cancel" {
        if drop_latest_aide_preview(ui) {
            ui.toast = "已取消 /aide 草稿".into();
        } else {
            ui.toast = "没有待确认的 /aide 草稿".into();
        }
        return Some(false);
    }
    if raw == "confirm" {
        let Some(card) = latest_aide_preview_card(ui) else {
            ui.toast = "没有待确认的 /aide 草稿".into();
            return Some(false);
        };
        let msg = ClientMsg::Task {
            text: card,
            runner: AIDE_RUNNER.into(),
            to: None,
            priority: crate::jobs::task::AUTO_PRIORITY,
            resources: Vec::new(),
            depends_on: Vec::new(),
        };
        return Some(
            match net_tx
                .ok_or("没有发出去，请检查连接")
                .and_then(|tx| tx.try_send(msg).map_err(|_| "没有发出去，请检查连接"))
            {
                Ok(()) => {
                    drop_latest_aide_preview(ui);
                    ui.toast = "已提交 /aide AIDE 卡任务请求".into();
                    false
                }
                Err(message) => {
                    ui.toast = message.into();
                    ui.input = AIDE_CONFIRM.into();
                    ui.cursor = ui.input.chars().count();
                    false
                }
            },
        );
    }
    let card = crate::client::send::infer_aide_card_from_brief(raw);
    let preview = crate::client::send::format_aide_card(raw, &card);
    ui.bubbles.push(Bubble {
        job_id: None,
        scope: Scope::Room,
        peer: None,
        kind: Kind::Sys,
        from: RUMI.into(),
        text: format!(
            "{AIDE_PREVIEW_HEADER}\n{preview}\n\n确认：{AIDE_CONFIRM}\n取消：{AIDE_CANCEL}"
        ),
        status: String::new(),
        phase: Phase::Done,
        ts: crate::protocol::now_ms(),
    });
    ui.follow = true;
    ui.scroll = 0;
    ui.toast = "已生成 /aide 草稿，输入 /aide confirm 提交".into();
    Some(false)
}

fn auto_submit_aide_for_declared_agent(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
) -> bool {
    if text.starts_with('/') {
        return false;
    }
    let Some(AgentRoute::Peer(runner)) = agent_route(ui, text) else {
        return false;
    };
    if !runner_declares_aide(&runner) {
        return false;
    }
    let Some(brief) = aide_mention_body(text) else {
        return false;
    };
    let card = crate::client::send::infer_aide_card_from_brief(brief);
    let msg = ClientMsg::Task {
        text: crate::client::send::format_aide_card(brief, &card),
        runner,
        to: None,
        priority: crate::jobs::task::AUTO_PRIORITY,
        resources: Vec::new(),
        depends_on: Vec::new(),
    };
    match net_tx
        .ok_or("没有发出去，请检查连接")
        .and_then(|tx| tx.try_send(msg).map_err(|_| "没有发出去，请检查连接"))
    {
        Ok(()) => {
            ui.toast = "目标 agent 声明 AIDE 能力：已自动套用 AIDE 卡模板并提交任务".into();
            true
        }
        Err(message) => {
            ui.toast = message.into();
            base_commands::restore_draft(ui, text);
            true
        }
    }
}

fn aide_mention_body(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('@')?;
    let (_, body) = rest.split_once(char::is_whitespace)?;
    let body = body.trim();
    (!body.is_empty()).then_some(body)
}

fn runner_declares_aide(runner: &str) -> bool {
    let Some(dir) = crate::data_dir() else {
        return false;
    };
    let agent = crate::protocol::device_agent_parts(runner)
        .map(|(_, _, agent)| agent)
        .unwrap_or_else(|| runner.to_string());
    let Some(duty) = crate::agent::backends::duty(dir, &agent) else {
        return false;
    };
    crate::agent::prompt::declares_aide_capability(&duty)
}

fn latest_aide_preview_card(ui: &UiState) -> Option<String> {
    let marker = format!("{AIDE_PREVIEW_HEADER}\n");
    ui.bubbles.iter().rev().find_map(|bubble| {
        let rest = bubble.text.strip_prefix(&marker)?;
        let (card, _) = rest.split_once("\n\n确认：")?;
        Some(card.to_string())
    })
}

fn apply_update_result(ui: &mut UiState, result: Result<String, String>) {
    match result {
        Ok(summary) => ui.toast = summary,
        Err(e) => ui.toast = e,
    }
}

async fn apply_freshness_update(
    net: mpsc::Sender<ClientMsg>,
    data: PathBuf,
    cwd: PathBuf,
    target: String,
) -> Result<(), String> {
    let local = crate::client::device::local_update_snapshot();
    net.send(ClientMsg::DeviceStatus {
        sha: local.sha,
        update_state: "updating".into(),
        update_error: String::new(),
        deployment: None,
    })
    .await
    .map_err(|e| e.to_string())?;
    let (updated, state) = tokio::task::spawn_blocking(move || {
        let mut result = crate::update::run_target(&data, &cwd, Some(&target));
        let state = crate::client::device::primary_repo(&cwd)
            .and_then(|repo| crate::update::update_snapshot(&repo));
        if result.is_ok() {
            if let Err(error) = &state {
                result = Err(error.clone());
            }
        }
        (result, state)
    })
    .await
    .map_err(|e| e.to_string())?;
    net.send(ClientMsg::DeviceStatus {
        sha: crate::client::device::local_update_snapshot().sha,
        update_state: match &updated {
            Ok(_) => state
                .as_ref()
                .map(|state| state.state.as_str())
                .ok()
                .filter(|state| !state.is_empty())
                .unwrap_or("waiting"),
            Err(error) if error.starts_with("ci_red") => "ci_red",
            Err(error) if error.starts_with("ci_pending") => "ci_pending",
            Err(error) if error.starts_with("activation_pending") => "activation_pending",
            Err(_) => "failed",
        }
        .into(),
        update_error: updated.as_ref().err().cloned().unwrap_or_default(),
        deployment: None,
    })
    .await
    .map_err(|e| e.to_string())?;
    updated.map(|_| ())
}

fn drop_latest_aide_preview(ui: &mut UiState) -> bool {
    let marker = format!("{AIDE_PREVIEW_HEADER}\n");
    let Some(index) = ui
        .bubbles
        .iter()
        .rposition(|bubble| bubble.text.starts_with(&marker))
    else {
        return false;
    };
    ui.bubbles.remove(index);
    true
}

#[cfg(test)]
mod reporting_tests;
#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod aide_tests {
    use super::*;
    use crate::client::tui::tests::sample;

    fn isolated_routing_test(name: &str) -> bool {
        super::tests::isolated_routing_test(name)
    }

    #[test]
    fn aide_command_previews_and_confirms_task() {
        let mut ui = sample();
        let (tx, mut rx) = mpsc::channel(2);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "/aide 核对 src/client/tui/mod.rs 并输出结论",
            Some(&tx),
            &mut inflight
        ));
        assert!(rx.try_recv().is_err());
        assert!(ui
            .bubbles
            .last()
            .is_some_and(|bubble| bubble.text.contains(AIDE_PREVIEW_HEADER)));
        assert!(!handle_cmd(&mut ui, AIDE_CONFIRM, Some(&tx), &mut inflight));
        let ClientMsg::Task { text, runner, .. } = rx.try_recv().unwrap() else {
            panic!("must send task");
        };
        assert_eq!(runner, AIDE_RUNNER);
        assert!(text.contains("【AIDE卡】"));
        assert!(text.contains("目标："));
        assert!(text.contains("AIDE 项目/需求："));
        assert!(text.contains("产出形式："));
    }

    #[test]
    fn at_agent_with_aide_capability_auto_templates_task() {
        if !isolated_routing_test("at_agent_with_aide_capability_auto_templates_task") {
            return;
        }
        let data = crate::test_util::scratch();
        crate::set_data(data.clone());
        std::fs::create_dir_all(data.join("agents")).unwrap();
        std::fs::write(
            data.join("agents/max-bridge.md"),
            "## 角色\n执行\n## 能力\n- AIDE\n",
        )
        .unwrap();
        let mut ui = sample();
        ui.agents.push("max-bridge".into());
        let (tx, mut rx) = mpsc::channel(2);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "@max-bridge 核对 src/client/send.rs 并给出结论",
            Some(&tx),
            &mut inflight
        ));
        let ClientMsg::Task { text, runner, .. } = rx.try_recv().unwrap() else {
            panic!("must send task");
        };
        assert_eq!(runner, "max-bridge");
        assert!(text.contains("【AIDE卡】"));
        assert!(text.contains("src/client/send.rs"));
    }

    #[test]
    fn at_agent_without_aide_capability_keeps_chat_flow() {
        if !isolated_routing_test("at_agent_without_aide_capability_keeps_chat_flow") {
            return;
        }
        let data = crate::test_util::scratch();
        crate::set_data(data.clone());
        std::fs::create_dir_all(data.join("agents")).unwrap();
        std::fs::write(data.join("agents/max-bridge.md"), "## 角色\n执行\n").unwrap();
        let mut ui = sample();
        ui.agents.push("max-bridge".into());
        let (tx, mut rx) = mpsc::channel(2);
        let mut inflight = None;
        assert!(!handle_cmd(
            &mut ui,
            "@max-bridge 只是问个进度",
            Some(&tx),
            &mut inflight
        ));
        match rx.try_recv().unwrap() {
            ClientMsg::Say {
                runner, text, ask, ..
            } => {
                assert_eq!(runner.as_deref(), Some("max-bridge"));
                assert_eq!(text, "@max-bridge 只是问个进度");
                assert!(ask);
            }
            other => panic!("{other:?}"),
        }
    }

    #[cfg(test)]
    mod update_note_tests {
        use super::*;
        use crate::client::tui::tests::sample;

        #[test]
        fn update_success_does_not_request_restart() {
            let mut ui = sample();
            apply_update_result(&mut ui, Ok("HEAD=fiction runner=无需 hub=延后".into()));
            assert!(!ui.want_restart);
            assert!(ui.toast.contains("HEAD=fiction"));
            assert!(ui.toast.contains("hub=延后"));
        }

        #[test]
        fn update_failure_keeps_error_text_without_restart() {
            let mut ui = sample();
            apply_update_result(&mut ui, Err("编译失败".into()));
            assert!(!ui.want_restart);
            assert_eq!(ui.toast, "编译失败");
        }
    }
}
