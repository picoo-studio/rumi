//! 会话事件循环：键盘、网络、任务完成都是 Note。主循环不 sync 等 LLM。
//! Job：hub 调度三槽后台池，独立前台槽只回答和派发，不中断后台。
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
use ratatui::Terminal;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::agent::llm;
use crate::cli::ensure_hub;
use crate::client::execution::*;
use crate::client::identity::*;
use crate::client::mention::*;
use crate::client::run_log::*;
use crate::client::theme::{self, Palette};
use rumi_core::protocol::{
    valid_name, validate_images, Backend, ClientKind, ClientMsg, Device, Hist, Image, Phase, Scope,
    ServerMsg, RUMI, STOPPED,
};
use rumi_core::wire::{read_msg, skippable_frame, write_msg};

mod activity;
mod attachments;
mod clipboard;
mod composer;
mod detail;
mod dictionary;
mod frame;
mod markdown;
mod notes;
mod paint;
mod progress;
mod rumination;
mod rumination_material;
mod status;
mod suggest;
mod task_followup;
mod task_view;
mod tasks;
mod term_links;
mod transcript;

use frame::draw;

const WHEEL: usize = 3;
pub(super) const DETAIL_BOTTOM_PAD: usize = 5;
const RECONNECT_MAX: u32 = 6;
const RECONNECT_STABLE: Duration = Duration::from_secs(8);

mod agents;
mod commands;
mod completion;
mod cron;
mod hub;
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
use hub::*;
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
    let _jobs_cache = crate::ledger::TuiJobsCache::open(opts.data.clone()).await?;
    let mut _device_reporter = None;
    crate::agent::tools::task::configure(&opts.host, opts.port, &opts.token);
    crate::agent::tools::note::configure(&opts.host, opts.port, &opts.token);
    let mut term = RawTerm::enter()?;
    let (tx, mut rx) = mpsc::unbounded_channel::<Note>();
    let _keys = spawn_keys(tx.clone());
    let host_name = machine_name();
    let login = if let Some(name) = opts.name.clone() {
        name
    } else {
        saved_name().unwrap_or_default()
    };
    // 本机执行位上限只在这里读一次盘：改了 execution-nodes.json 要 /reload 才生效。
    let limits = crate::limits::LocalLimits::load(&opts.data);
    if let Some(error) = limits.error() {
        crate::log_err(&opts.data, &format!("{error}；本机不再起后台任务"));
    }
    let mut ui = UiState {
        name: String::new(),
        session: format!("tui-{}-{}", std::process::id(), rumi_core::protocol::nid()),
        peers: Vec::new(),
        devices: Vec::new(),
        agents: Vec::new(),
        backends: Vec::new(),
        bubbles: Vec::new(),
        task_pool: None,
        input: String::new(),
        images: Vec::new(),
        cursor: 0,
        scroll: 0,
        follow: true,
        toast: String::new(),
        conn_error: None,
        pending_send: VecDeque::new(),
        accept_dm: opts.accept_dm,
        allow_tools: opts.allow_tools,
        queued: 0,
        queued_items: Vec::new(),
        spin: 0,
        login,
        host_name,
        linked_device_count: crate::client::device::linked_device_count(&opts.data),
        limits,
        busy: false,
        want_join: None,
        view_h: 1,
        comp_i: 0,
        comp_key: String::new(),
        stop_queued: false,
        stop_side: false,
        exit_confirm: None,
        want_restart: false,
        want_reload: false,
        want_update: false,
        want_reconnect: false,
        hub_chain: Vec::new(),
        hub_explicit: opts.host_explicit,
        hub_switch: None,
        hub_peek: Default::default(),
        palette: theme::load(),
        selectable_lines: Vec::new(),
        transcript_origin: (0, 0),
        transcript_size: (0, 0),
        selection_anchor: None,
        selection_end: None,
        ask_marks: Vec::new(),
        reply_marks: Vec::new(),
        name_marks: Vec::new(),
        notice_marks: Vec::new(),
        link_marks: Vec::new(),
        notice_open: Default::default(),
        notice_focus: None,
        dictionary: dictionary::Dictionary::default(),
        note_links: note_inline_links(),
        tasks: tasks::State::default(),
        term_links: term_links::State::default(),
        progress: progress::State::default(),
        rumination: rumination::State::default(),
        transcript_cache: transcript::Cache::default(),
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
    // `/hub` 已登记、正在连的切换：连上才清旧状态并换链，连不上留在原 hub。
    let mut hub_switch: Option<HubSwitch> = None;
    let mut queue: VecDeque<JobReq> = VecDeque::new();
    let mut inflight: Option<Inflight> = None;
    let mut backgrounds: HashMap<String, Inflight> = HashMap::new();
    let mut side: Option<Inflight> = None;
    let mut side_gen = 0u64;
    let mut voices: HashMap<String, (u64, JobReq, watch::Sender<bool>)> = HashMap::new();
    let mut voice_gen = 0u64;
    let bin = llm::which_bin();
    let cwd = llm::cwd();
    let warm_bin = bin.clone();
    tokio::spawn(async move {
        let _ = llm::warm(warm_bin, true).await;
    });
    let mut input_hist = InputHist::default();
    input_hist.items = load_persisted_history(&opts.data);
    let mut input_hist_saved_len = input_hist.items.len();
    input_hist.one_shot.track_releases = term.iterm_key_releases;
    // L2 候选链：主地址在链首，其后是 prefer-hub.json 的 fallback（老文件没有就是一条）。
    // 链本身可变：`/hub` 切过之后按新目标重算，重连从新链首重跑。
    ui.hub_chain =
        crate::client::device::hub_candidates(&opts.data, &opts.host, opts.port, &opts.token);

    if !ui.login.is_empty() {
        ui.busy = true;
        ui.toast = "连接中".into();
        spawn_boot(
            tx.clone(),
            ui.hub_chain.clone(),
            ui.login.clone(),
            ui.session.clone(),
            opts.data.clone(),
            opts.edit,
        );
    }

    let mut version_check = tokio::time::interval(Duration::from_secs(3));
    // 心跳 30s 一次：本地还攥着的 job（排队的、在跑的、语音的）都要上报，
    // 否则 hub 的 180s 租约到了就按失联杀回去排队。
    let mut job_heartbeat = tokio::time::interval(Duration::from_secs(30));
    // cron 卡排队到线就跳过：定时任务下一轮自己再来，堆着只会让每一轮都迟到。
    let mut cron_queue_check = tokio::time::interval(Duration::from_secs(5));
    let mut version_notified = false;
    let mut reload_pending = None;
    let mut update_running = false;
    // 一帧最密 16ms：note 再密也只画一帧。
    // 键盘与滚轮也走这个闸门：一次滚轮手势是几十个事件，逐条全屏重绘会让长列表
    // 一滚就吃满一个核（实测滚 400 张卡时每帧 12ms，事件一密就 100%）。
    let mut dirty = true;
    let mut drawn_at: Option<Instant> = None;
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
        // 后台并发上限：配置快照 + 内存查表，不读盘；改了配置要 /reload。
        let background_limit = ui.limits.background(&ui.name);
        // 交互 lane 排队时逐条列出条目，不只给一个计数。
        ui.queued_items = queue
            .iter()
            .map(|job| crate::agent::llm::one_line(&job.text))
            .collect();
        ui.queued = queue.len();
        if ui.tasks.page == tasks::Page::Tasks
            && ui
                .tasks
                .notes
                .update_day((rumi_core::protocol::now_ms() / 1000) as i64)
        {
            dirty = true;
        }
        if dirty && frame_due(drawn_at) {
            term.draw(&mut ui)?;
            dirty = false;
            drawn_at = Some(Instant::now());
        }
        if ui.tasks.page == tasks::Page::Tasks || ui.rumination.open {
            let fetch_content = tasks::notes_detail_visible(&ui);
            notes::request_visible(&mut ui.tasks.notes, fetch_content, &tx);
            rumination::request_notes(&mut ui.rumination, ui.tasks.notes.remote, &tx);
        }
        let thinking = ui.rumination.animating()
            || ui
                .bubbles
                .iter()
                .any(|b| visible(b) && matches!(b.phase, Phase::Thinking | Phase::Streaming));
        // 两个到点就重绘的 deadline 取最近的一个：term_links 的待确认回复、
        // 空闲 Ctrl-C 的待确认退出。
        let confirmation_wait = [
            term_links::confirmation_wait(&ui),
            exit_confirm_wait(&ui),
            // 卡没在跑时攒着的追问：静默窗口到点就带上输入重启，连发只拉一次。
            task_followup::restart_wait(&ui),
        ]
        .into_iter()
        .flatten()
        .min();
        let note = tokio::select! {
            biased;
            note = rx.recv() => note,
            _ = tokio::time::sleep(frame_wait(drawn_at)), if dirty => {
                continue;
            }
            _ = job_heartbeat.tick() => {
                if let Some(net) = &net_tx {
                    for job_id in held_job_ids(
                        &inflight,
                        &side,
                        &backgrounds,
                        &queue,
                        &voices,
                    ) {
                        let _ = net.try_send(ClientMsg::TaskEvent {
                            job_id,
                            action: JOB_HEARTBEAT_ACTION.into(),
                            target: String::new(),
                            result: String::new(),
                        });
                    }
                }
                continue;
            }
            _ = cron_queue_check.tick() => {
                let skipped = skip_stale_cron(
                    &mut queue,
                    net_tx.as_ref(),
                    rumi_core::protocol::now_ms(),
                    rumi_core::protocol::CRON_QUEUE_GRACE_MS,
                );
                if skipped > 0 {
                    ui.queued = queue.len();
                    ui.toast = format!("{skipped} 张 cron 卡排队超时，已跳过");
                    dirty = true;
                }
                continue;
            }
            _ = version_check.tick() => {
                dirty |= ui.rumination.tick();
                if !version_notified && crate::update::path_binary()
                    .is_some_and(|binary| crate::update::newer_binary(&binary, started))
                {
                    version_notified = true;
                    ui.toast = "已有新版本，/reload 生效".into();
                    dirty = true;
                }
                continue;
            }
            request = link_rx.recv(), if link_bridge.is_some() && !link_rx.is_closed() => {
                request.map(Note::TermOpen)
            }
            _ = tokio::time::sleep(Duration::from_millis(80)), if thinking => {
                ui.spin = ui.spin.wrapping_add(1);
                dirty = true;
                continue;
            }
            _ = tokio::time::sleep(Duration::from_secs(1)), if progress::enabled(&ui) => {
                dirty = true;
                continue;
            }
            _ = tokio::time::sleep(confirmation_wait.unwrap_or_default()), if confirmation_wait.is_some() => {
                expire_exit_confirm(&mut ui);
                task_followup::flush_restart(&mut ui, net_tx.as_ref());
                dirty = true;
                continue;
            }
        };
        ui.spin = ui.spin.wrapping_add(1);
        let Some(note) = note else { break };
        dirty = true;
        match note {
            Note::TermOpen(request) => {
                term_links::handle_external_request(&mut ui, net_tx.as_ref(), request);
            }
            Note::Key(ev) => {
                if handle_key(&mut ui, ev, &mut input_hist, net_tx.as_ref(), &mut inflight) {
                    break;
                }
                if input_hist.items.len() != input_hist_saved_len {
                    save_persisted_history(&opts.data, &input_hist.items);
                    input_hist_saved_len = input_hist.items.len();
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
                            ui.hub_chain.clone(),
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
                                ui.hub_chain.clone(),
                                who,
                                ui.session.clone(),
                                opts.data.clone(),
                                opts.edit,
                            );
                        }
                    }
                }
                // `/hub <host[:port]>`：只登记目标，真连在主循环。
                // 旧连接此刻不断，连上才切；连不上就在原 hub 上把原因说清。
                if let Some(target) = ui.hub_switch.take() {
                    let who = if ui.name.is_empty() {
                        ui.login.clone()
                    } else {
                        ui.name.clone()
                    };
                    if who.is_empty() {
                        ui.toast = "先起名，再切 hub".into();
                    } else {
                        let chain = crate::client::device::hub_candidates(
                            &opts.data,
                            &target.host,
                            target.port,
                            &target.token,
                        );
                        recon_fails = 0;
                        recon_gen.fetch_add(1, Ordering::SeqCst);
                        ui.login = who.clone();
                        ui.busy = true;
                        ui.toast = format!("正在切到 {}", target.label());
                        hub_switch = Some(HubSwitch {
                            chain: chain.clone(),
                        });
                        spawn_boot(
                            tx.clone(),
                            chain,
                            who,
                            ui.session.clone(),
                            opts.data.clone(),
                            opts.edit,
                        );
                    }
                }
            }
            Note::Boot(result) => {
                ui.busy = false;
                let switching = hub_switch.take();
                if let (Some(switch), Err(e)) = (&switching, &result) {
                    // 切换失败：不碰现有连接、不排重连、不写 prefer-hub.json。
                    crate::log_err(&opts.data, &format!("切换 hub 失败: {e}"));
                    ui.toast = format!(
                        "切不到 {}：{e} · 仍连 {}",
                        switch.label(),
                        ui.hub_chain
                            .first()
                            .map_or_else(String::new, |known| known.label())
                    );
                }
                match result {
                    Ok((read, write)) => {
                        let switch_toast = match switching {
                            Some(switch) => {
                                // 断了旧连接（旧 net_loop 见 sender 关上即退出）、清了旧缓存，
                                // 才换成新链；写回也在连上之后。
                                drop(net_tx.take());
                                clear_cache(&mut ui);
                                ui.hub_chain = switch.chain;
                                Some(after_switch(&opts.data, &ui.hub_chain, ui.hub_explicit))
                            }
                            None => None,
                        };
                        let again = recon_fails > 0;
                        ui.conn_error = None;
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
                        ui.tasks.notes.set_remote(true);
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
                            background_limit,
                        );
                        ui.queued = queue.len();
                        note_pump(&mut ui, &pump, again, true);
                        if let Some(note) = switch_toast {
                            ui.toast = note;
                        } else if let Some(note) = crate::cli::take_hub_note() {
                            ui.toast = note;
                        }
                    }
                    Err(e) => {
                        // 常驻记下原因：任务页、定时页此刻只能靠 hub 推数据，
                        // 空列表必须能说出为什么，不只靠一句几秒后消失的 toast。
                        crate::log_err(&opts.data, &format!("连接 hub 失败: {e}"));
                        if switching.is_none() {
                            ui.conn_error = Some(e.clone());
                            if ui.name.is_empty() {
                                ui.toast = e;
                            } else {
                                let why = format!("重连失败: {e}");
                                let chain = ui.hub_chain.clone();
                                schedule_reconnect(
                                    &mut ui,
                                    &mut recon_fails,
                                    &recon_gen,
                                    &tx,
                                    &opts,
                                    &chain,
                                    &why,
                                );
                            }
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
                    if let Err(error) =
                        crate::client::device::import_mcp_config_if_missing(&opts.data, config)
                    {
                        ui.toast = error;
                    }
                } else if let ServerMsg::DeviceUpdate { .. } = msg {
                } else if matches!(msg, ServerMsg::Job { .. }) {
                    let req = JobReq::from_server(msg, &ui.name).expect("job frame");
                    let voiced = req.chat || (!req.voice.is_empty() && req.voice != ui.name);
                    if voiced && (req.scope != Scope::Dm || ui.accept_dm) {
                        if let Some(net) = net_tx.clone() {
                            voice_gen = voice_gen.wrapping_add(1);
                            let gen = voice_gen;
                            let name = voice_job_key(&req);
                            let kept = req.clone();
                            let cancel = start_voice(req, net, tx.clone(), &bin, &cwd, true, gen);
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
                        if background_room(
                            background_count(&inflight, &backgrounds),
                            background_limit,
                        ) {
                            if let Some(net) = net_tx.clone() {
                                reissue_wait = reissue_wait.saturating_sub(1);
                                job_gen = job_gen.wrapping_add(1);
                                let id = req.job_id.clone();
                                let running =
                                    start_job(req, net, tx.clone(), &bin, &cwd, true, job_gen);
                                backgrounds.insert(id, running);
                            }
                        } else {
                            enqueue(&mut queue, req);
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
                                enqueue(&mut queue, req);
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
                    if let ServerMsg::Followup {
                        ref job_id,
                        ref id,
                        ref text,
                    } = msg
                    {
                        let held = absorb_followup(
                            &inflight,
                            &side,
                            &backgrounds,
                            &queue,
                            job_id,
                            id,
                            text,
                        );
                        if !held {
                            crate::log_err(
                                &opts.data,
                                &format!("追问没落在本进程任何槽位，已丢弃：job {job_id}"),
                            );
                        }
                    }
                    if let ServerMsg::PlanRejected {
                        ref job_id,
                        ref reason,
                    } = msg
                    {
                        if tracked(&inflight, &side, &backgrounds, &queue, job_id) {
                            crate::agent::plan_notice::push(job_id, reason);
                        }
                    }
                    if let ServerMsg::Cancel { ref job_id } = msg {
                        if let Some(job) = cancel_queued(&mut queue, job_id) {
                            ui.queued = queue.len();
                            match &net_tx {
                                Some(net) => {
                                    if let Err(error) =
                                        net.send(prog(&job, Phase::Error, STOPPED.into())).await
                                    {
                                        ui.toast = format!("排队停止结果发送失败: {error}");
                                    }
                                }
                                None => ui.toast = "未连接，排队停止结果未发送".into(),
                            }
                        }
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
                    base_commands::send_pending_stop(&mut ui, net_tx.as_ref());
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
                            // 最近删除单独取一次：有软删卡时分类行才会多出这一档。
                            let _ = net.try_send(ClientMsg::DeletedTasks);
                        }
                    }
                }
            }
            Note::Down(why) => {
                ui.task_pool = None;
                ui.tasks.notes.set_remote(false);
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
                    details: None,
                    status: String::new(),
                    phase: Phase::Done,
                    ts: rumi_core::protocol::now_ms(),
                    tag: String::new(),
                    task_id: String::new(),
                });
                ui.toast = format!("{shown} · {path}");
                net_tx = None;
                ui.rumination.disconnected();
                if !ui.want_restart {
                    let up_for = up_at.take().map(|t| t.elapsed());
                    if reset_fail_streak(up_for) {
                        recon_fails = 0;
                    }
                    let why = ui.toast.clone();
                    let chain = ui.hub_chain.clone();
                    schedule_reconnect(
                        &mut ui,
                        &mut recon_fails,
                        &recon_gen,
                        &tx,
                        &opts,
                        &chain,
                        &why,
                    );
                }
            }
            Note::Notes(loaded) => {
                notes::apply_loaded(&mut ui.tasks.notes, loaded);
                rumination::refresh(&mut ui);
            }
            Note::RuminationNotes(id, result) => ui.rumination.apply_notes(&id, result),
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
                    background_limit,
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
                    background_limit,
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

/// 一帧最密间隔：note 再密也合并到 60fps。
const FRAME_MIN: Duration = Duration::from_millis(16);

/// 该画了没有：从没画过，或距上一帧已满 [`FRAME_MIN`]。
fn frame_due(drawn_at: Option<Instant>) -> bool {
    drawn_at.map_or(true, |at| at.elapsed() >= FRAME_MIN)
}

/// 下一帧还要等多久；第一次画就是 0。
fn frame_wait(drawn_at: Option<Instant>) -> Duration {
    drawn_at
        .map(|at| FRAME_MIN.saturating_sub(at.elapsed()))
        .unwrap_or_default()
}

fn handle_cmd(
    ui: &mut UiState,
    text: &str,
    net_tx: Option<&mpsc::Sender<ClientMsg>>,
    inflight: &mut Option<Inflight>,
) -> bool {
    base_commands::handle_cmd(ui, text, net_tx, inflight)
}

fn apply_update_result(ui: &mut UiState, result: Result<String, String>) {
    match result {
        Ok(summary) => ui.toast = summary,
        Err(e) => ui.toast = e,
    }
}
