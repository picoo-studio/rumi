//! 会话事件循环：读帧、改房间、回推，不等人把 LLM 跑完。
//! Job：对话独占一槽；后台共享三槽，按优先级非抢占调度，冲突工作持久排队。
//! 客户端重连后重新 Say，等新 Job 再跑。旧 id 的 Prog 无效。
//! 完成回推：Done / Error 经 Outbox 进房间或私信。Thinking 只是转圈上的实时状态。
//! 执行结果由 Hub 收口；验收、续派或阻塞仍记录在 `log/jobs`。
//! Note / Pulse 不进房间，也不进历史。Streaming / Replace 不扇出。终稿前不画正文。
//! 慢客户端：WouldBlock / TimedOut / Interrupted 有限重试；BrokenPipe / ConnectionReset 才断。
//! 坏帧丢掉，不断线。未知阶段也一样。
//! 队列满只丢旧进度，Sys / Msg / 终态必留，不因此踢人。
//! 整表任务快照排在对话与进度之后写出：只留最新一份，内容没变就不重发。

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex, Notify};
use tokio::task::JoinHandle;

use rumi_core::protocol::{
    nid, now_ms, valid_name, valid_source, validate_images, ClientKind, ClientMsg,
    Device, Hist, Image, Line, Phase, Scope, ServerMsg, RUMI, STOPPED,
};
use rumi_core::wire::{frame_of, read_msg, skippable_frame, write_frame};

mod runner_seats;

pub(crate) const TASK_FROM: &str = "[rumi task state]";

const HISTORY: usize = 80;
const PROG_KEEP: usize = 4;
const OUT_SOFT: usize = 48;
const WRITE_TRIES: u32 = 3;
/// Remote sessions must not stay silent for ~30s; that matched the old
/// presence interval and middleboxes closed the socket.
const SESSION_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(10);

/// 一条投给在跑 job 的追问。
/// 任务线按 `task_id` 续跑；对话线（`chat`）按 `runner`/`scope`/`to` 重开一次对话。
#[derive(Clone, Debug)]
pub(super) struct PendingFollowup {
    id: String,
    task_id: String,
    who: String,
    text: String,
    chat: bool,
    runner: String,
    scope: Scope,
    to: Option<String>,
}

pub(super) struct Inner {
    token: String,
    clients: HashMap<String, Outbox>,
    /// Session keys that must not appear in peers or enter/leave.
    silent: HashSet<String>,
    /// Present for every non-silent socket, keyed like `clients`.
    seats: HashMap<String, Seat>,
    seat_gen: u64,
    device_probes: HashMap<String, devices::Probe>,
    local_device: Option<(String, rumi_core::protocol::DeploymentState)>,
    freshness_sent: HashSet<(String, String)>,
    draining_runners: HashSet<String>,
    toolless_seats: HashMap<String, u64>,
    agents: HashSet<String>,
    editor: Option<String>,
    editors: HashSet<String>,
    room: VecDeque<Hist>,
    dms: HashMap<String, VecDeque<Hist>>,
    chat_epoch: String,
    chat_receipts: HashMap<String, (std::time::Instant, Option<Hist>)>,
    pending_room_mentions: HashMap<String, String>,
    pending_executor_actions: HashMap<String, dispatch::mention::PendingAction>,
    contexts: HashMap<String, Context>,
    legacy_review_receipts: LegacyReviewReceipts,
    jobs: HashMap<String, Job>,
    scheduling: bool,
    task_publication_pending: std::cell::Cell<bool>,
    task_subscribers: HashSet<String>,
    packed_task_subscribers: HashSet<String>,
    cron_subscribers: HashSet<String>,
    turn_chunk_seq: HashMap<String, u64>,
    local_job_tx: mpsc::UnboundedSender<LocalJobEvent>,
    local_job_cancels: HashMap<String, watch::Sender<bool>>,
    /// 已投给在跑 job、尚未确认插入的追问，按 job id 归属。
    followups: HashMap<String, Vec<PendingFollowup>>,
    /// 已让位的对话 job → 接管写入权的任务卡。同一轮只让位一次。
    data: PathBuf,
    /// 测试用的仓库定位提示；生产为 None，按 cwd/可执行文件解析。
    worktree_repo: Option<PathBuf>,
    seq: u64,
    /// 本机的机器名（`RUMI_MACHINE`、电脑名、hostname），定时任务按它判定归属。
    machine: Vec<String>,
    /// 最近一次数据清理时间（ms）。
    last_prune_ms: i64,
    /// 到点但没法拉起的定时任务：id → due，本进程内下个 tick 再试，不记 skipped。
    cron_deferred: HashMap<String, i64>,
    /// 正在等 Rig typed prompt 抽取结论的定时运行 run_id；期间 cron_refresh 不按「执行已中断」收口。
    cron_settling: HashSet<String>,
}

/// 同端口复用 HTTP 派发口的配置：`--http-port == --port` 时由 `spawn_http` 装入，
/// accept 路径据此把以 HTTP 方法开头的连接交给现有 axum 路由。
#[derive(Clone)]
struct HttpReuse {
    token: String,
    allow_ips: HashSet<IpAddr>,
    /// 没配白名单时为 true：同端口复用的监听地址是 hub 自己的（默认 0.0.0.0），
    /// 只放行本机回环来源。
    local_only: bool,
}

pub struct Hub {
    pub addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
    _notify: crate::notify::Service,
    http_reuse: Arc<StdMutex<Option<HttpReuse>>>,
}

impl Hub {
    pub async fn shutdown(mut self) {
        crate::device_rpc::clear_hub_dispatch();
        crate::agent::tools::task::clear_hub_dispatch();
        crate::agent::tools::note::clear_hub_dispatch();
        crate::agent::tools::cron::clear_hub_dispatch();
        let _ = self.shutdown.send(true);
        self.task.abort();
        self._notify.shutdown().await;
    }

    /// `--http-port` > 0 时提供派发，0 不启动。独立端口：无白名单时仅绑 127.0.0.1，
    /// 有白名单时按端口监听并做来源 IP 校验。等于 `--port` 时不开新监听，直接在 hub
    /// 自己的 accept 路径上分流（见 `accept_conn`）；无白名单时只放行本机回环来源。
    pub(crate) fn spawn_http(&self, port: u16, token: String, allow_ips: Vec<String>) {
        if port == 0 {
            return;
        }
        if port == self.addr.port() {
            match crate::client::http::parse_allow_ips(&allow_ips) {
                Ok(allow_ips) => {
                    let local_only = allow_ips.is_empty();
                    match self.http_reuse.lock() {
                        Ok(mut slot) => {
                            *slot = Some(HttpReuse {
                                token,
                                allow_ips,
                                local_only,
                            });
                        }
                        Err(_) => crate::log_err_here("http: 同端口开关状态损坏"),
                    }
                }
                Err(e) => crate::log_err_here(&format!("http: {e}")),
            }
            return;
        }
        let addr = if allow_ips.is_empty() {
            SocketAddr::from(([127, 0, 0, 1], port))
        } else {
            SocketAddr::from(([0, 0, 0, 0], port))
        };
        let hub = self.addr;
        tokio::spawn(async move {
            if let Err(e) = crate::client::http::serve(addr, token, hub, allow_ips).await {
                crate::log_err_here(&format!("http: {e}"));
            }
        });
    }
}

fn spawn_session_keepalive(inner: &Arc<Mutex<Inner>>) {
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SESSION_KEEPALIVE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tick.tick().await;
            let Some(hub) = weak.upgrade() else {
                break;
            };
            let mut hub = hub.lock().await;
            let names: Vec<String> = hub.clients.keys().cloned().collect();
            for name in names {
                hub.send_to(&name, &ServerMsg::DevicePing { id: nid() });
            }
        }
    });
}

pub async fn start_hub(
    host: &str,
    port: u16,
    token: String,
    data: PathBuf,
) -> std::io::Result<Hub> {
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let ((mut room, dms, contexts, legacy_review_receipts), replay) =
        history::load_for_startup(&data)?;
    if room.is_empty() && std::fs::metadata(data.join("hist.json")).map_or(true, |m| m.len() == 0) {
        room.extend(crate::agent::archive::read_room_chat_tail(&data, HISTORY));
    }
    crate::executor::sync_duties(&data);
    let (task_notice_tx, mut task_notice_rx) = mpsc::unbounded_channel();
    let notify = crate::notify::start(data.clone(), Some(task_notice_tx))?;
    let editors = load_editors(&data);
    let jobs = scheduler::load_queue(&data)?;
    let (local_job_tx, mut local_job_rx) = mpsc::unbounded_channel();
    let seq = jobs
        .values()
        .map(|job| job.seq)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    // 事件目录按类型分家：启动即搬迁存量旧平铺文件；读路径仍兼容旧位置。
    let moved = prune::migrate_event_layout(&data);
    if moved > 0 {
        let _ = crate::log_err(&data, &format!("事件目录已按类型分家：搬迁 {moved} 个文件"));
    }
    let last_prune_ms = prune::last_run_ms(&data);
    let inner = Arc::new(Mutex::new(Inner {
        chat_epoch: crate::agent::llm::session_id(),
        chat_receipts: HashMap::new(),
        pending_room_mentions: HashMap::new(),
        pending_executor_actions: HashMap::new(),
        token,
        clients: HashMap::new(),
        silent: HashSet::new(),
        seats: HashMap::new(),
        seat_gen: 0,
        device_probes: HashMap::new(),
        local_device: None,
        freshness_sent: HashSet::new(),
        draining_runners: HashSet::new(),
        toolless_seats: HashMap::new(),
        agents: HashSet::new(),
        editor: None,
        editors,
        room,
        dms,
        contexts,
        legacy_review_receipts,
        jobs,
        scheduling: false,
        task_publication_pending: std::cell::Cell::new(false),
        task_subscribers: HashSet::new(),
        packed_task_subscribers: HashSet::new(),
        cron_subscribers: HashSet::new(),
        turn_chunk_seq: HashMap::new(),
        local_job_tx,
        local_job_cancels: HashMap::new(),
        followups: HashMap::new(),
        data,
        worktree_repo: None,
        seq,
        machine: cron::machine_names(),
        last_prune_ms,
        cron_deferred: HashMap::new(),
        cron_settling: HashSet::new(),
    }));
    {
        let mut state = inner.lock().await;
        crate::ledger::enable_with_history(&state.data, Some(replay));
        state.reconcile_running_task_liveness(None, now_ms());
        state.run_data_prune(now_ms() as i64);
        // 总量上限不等每日清理：启动即回收，超上限的存量目录立刻回落。
        let cap_reclaimed = prune::enforce_log_total_cap(&state.data, now_ms());
        if cap_reclaimed > 0 {
            let _ = crate::log_err(
                &state.data,
                &format!("日志总量上限回收：{cap_reclaimed} 个文件"),
            );
        }
    }

    tokio::spawn(cron::run_ticks(Arc::downgrade(&inner)));
    spawn_session_keepalive(&inner);
    if crate::device_state::is_registered_hub(&inner.lock().await.data)
        .map_err(std::io::Error::other)?
    {
        let data = inner.lock().await.data.clone();
        let cwd = std::env::current_dir()?;
        let device = crate::client::device::stable_device(&data);
        let state = crate::device_state::collect_async(data.clone(), cwd.clone())
            .await
            .map_err(std::io::Error::other)?;
        inner.lock().await.local_device = Some((device.clone(), state));
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let Some(hub) = weak.upgrade() else {
                    break;
                };
                match crate::device_state::collect_async(data.clone(), cwd.clone()).await {
                    Ok(state) => {
                        let mut hub = hub.lock().await;
                        hub.local_device = Some((device.clone(), state));
                        let presence = hub.presence();
                        hub.fanout(&presence, None);
                    }
                    Err(error) => {
                        crate::log_err(&data, &error);
                    }
                }
            }
        });
    }
    let (shutdown, mut flag) = watch::channel(false);
    let hub = inner.clone();
    let http_reuse: Arc<StdMutex<Option<HttpReuse>>> = Arc::new(StdMutex::new(None));
    let accept_http = Arc::clone(&http_reuse);
    let accept_addr = addr;
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = flag.changed() => {
                    if *flag.borrow() {
                        break;
                    }
                }
                event = local_job_rx.recv() => {
                    if let Some(event) = event {
                        let mut hub = hub.lock().await;
                        hub.on_local_job_event(event);
                    }
                }
                Some(notice) = task_notice_rx.recv() => {
                    hub.lock().await.send_task_notice(notice);
                }
                accepted = listener.accept() => {
                    let Ok((sock, peer)) = accepted else { break };
                    let hub = hub.clone();
                    let http = Arc::clone(&accept_http);
                    tokio::spawn(accept_conn(sock, peer, hub, http, accept_addr));
                }
            }
        }
    });
    // 先开始接登录，再在阻塞线程做一次暂停任务投影，避免占满当前线程导致登录超时。
    let data = inner.lock().await.data.clone();
    tokio::task::spawn_blocking(move || {
        jobs::project_paused_task_jobs(&data);
    })
    .await
    .map_err(std::io::Error::other)?;
    {
        let local = Arc::clone(&inner);
        crate::device_rpc::install_hub_dispatch(Arc::new(
            move |action, target, text, from| {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    if let Ok(mut hub) = local.try_lock() {
                        return hub.devices_tool_local(action, target, text, from);
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err("本机 Hub 正忙，设备工具稍后重试".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            },
        ));
    }
    {
        let local = Arc::clone(&inner);
        crate::agent::tools::task::install_hub_dispatch(Arc::new(move |request| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if let Ok(mut hub) = local.try_lock() {
                    return hub.task_tool_local(request);
                }
                if std::time::Instant::now() >= deadline {
                    return Err("本机 Hub 正忙，任务工具稍后重试".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }));
    }
    {
        let local = Arc::clone(&inner);
        crate::agent::tools::note::install_hub_dispatch(Arc::new(move |request| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if let Ok(mut hub) = local.try_lock() {
                    return hub.note_tool_local(request);
                }
                if std::time::Instant::now() >= deadline {
                    return Err("本机 Hub 正忙，笔记工具稍后重试".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }));
    }
    {
        let local = Arc::clone(&inner);
        crate::agent::tools::cron::install_hub_dispatch(Arc::new(move |request| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if let Ok(mut hub) = local.try_lock() {
                    return hub.cron_tool_local(request);
                }
                if std::time::Instant::now() >= deadline {
                    return Err("本机 Hub 正忙，定时工具稍后重试".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }));
    }
    Ok(Hub {
        addr,
        shutdown,
        task,
        _notify: notify,
        http_reuse,
    })
}

/// accept 后分流：同端口开了 HTTP 派发且首段像 HTTP 请求就交给现有 axum 路由，
/// 其余照旧进帧协议的 `handle`（窥探不消费字节）。
async fn accept_conn(
    sock: TcpStream,
    peer: SocketAddr,
    hub: Arc<Mutex<Inner>>,
    http_reuse: Arc<StdMutex<Option<HttpReuse>>>,
    hub_addr: SocketAddr,
) {
    let reuse = http_reuse.lock().ok().and_then(|slot| slot.clone());
    if let Some(reuse) = reuse {
        if crate::client::http::looks_like_http(&sock).await {
            rumi_core::tcp::tune_socket(&sock);
            if let Err(e) = crate::client::http::serve_connection(
                sock,
                peer,
                reuse.token,
                hub_addr,
                reuse.allow_ips,
                reuse.local_only,
            )
            .await
            {
                crate::log_err_here(&format!("http: {e}"));
            }
            return;
        }
    }
    handle(sock, hub).await;
}

async fn handle(sock: TcpStream, hub: Arc<Mutex<Inner>>) {
    rumi_core::tcp::tune_socket(&sock);
    let (mut read, mut write) = sock.into_split();
    let out = Outbox::new();
    let writer = out.clone();
    let (dead_tx, mut dead_rx) = watch::channel(String::new());
    tokio::spawn(async move {
        if let Err(why) = writer.drain(&mut write).await {
            let _ = dead_tx.send(why);
        }
    });

    let mut seat: Option<(String, u64)> = None;
    let mut drop_why: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            msg = read_msg::<ClientMsg>(&mut read) => {
                match msg {
                    Ok(m) => {
                        let mut h = hub.lock().await;
                        if seat.is_none() {
                            match h.join(&out, m) {
                                Ok(joined) => {
                                    seat = Some(joined);
                                }
                                Err(message) => {
                                    let _ = deliver(&out, &ServerMsg::Err { message });
                                    break;
                                }
                            }
                            continue;
                        }
                        let (who, gen) = seat.clone().unwrap_or_default();
                        let Some(who) = h.current_seat_key(&who, gen) else {
                            break;
                        };
                        let probe = matches!(&m, ClientMsg::Devices {
                            action: rumi_core::protocol::DeviceAction::Ping, ..
                        });
                        let next = h.on_client(&who, m);
                        seat = Some((next, gen));
                        if probe {
                            let hub = Arc::downgrade(&hub);
                            tokio::spawn(async move {
                                tokio::time::sleep(devices::PROBE_WAIT).await;
                                if let Some(hub) = hub.upgrade() {
                                    hub.lock().await.expire_device_probes();
                                }
                            });
                        }
                    }
                    Err(e) => {
                        if skippable_frame(&e) {
                            crate::log_err_here(&format!("坏帧，丢掉: {e}"));
                            continue;
                        }
                        if e.kind() != std::io::ErrorKind::UnexpectedEof {
                            drop_why = Some(e.to_string());
                        }
                        break;
                    }
                }
            }
            changed = dead_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let why = dead_rx.borrow().clone();
                if !why.is_empty() {
                    drop_why = Some(why);
                    break;
                }
            }
        }
    }
    if let Some((name, gen)) = seat {
        hub.lock().await.leave(&name, gen, drop_why.as_deref());
    }
    out.close();
}

mod clear;
mod cron;
mod devices;
mod dispatch;
mod external_executor;
mod execution_report;
mod editors;
mod history;
mod jobs;
mod join;
mod link_mcp;
mod outbox;
mod presence;
mod prune;
mod room_result;
mod scheduler;
mod session_route;
pub(crate) use session_route::{retired_command, RETIRED_COMMAND};
mod task_pool;
mod task_publication;
mod types;
mod util;

use editors::*;
use history::*;
use outbox::*;
use types::*;
use util::*;
