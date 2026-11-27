//! 会话事件循环：读帧、改房间、回推，不等人把 LLM 跑完。
//! Job：对话独占一槽；后台共享三槽，按优先级非抢占调度，冲突工作持久排队。
//! 客户端重连后重新 Say，等新 Job 再跑。旧 id 的 Prog 无效。
//! 完成回推：Done / Error 经 Outbox 进房间或私信。Thinking 只是转圈上的实时状态。
//! 终态之后看闭环（`job_loop`）：验收、再开一棒、交给别的 agent，或卡住等人。还是这一份 `log/jobs`。
//! Note / Pulse 不进房间，也不进历史。Streaming / Replace 不扇出。终稿前不画正文。
//! 慢客户端：WouldBlock / TimedOut / Interrupted 有限重试；BrokenPipe / ConnectionReset 才断。
//! 坏帧丢掉，不断线。未知阶段也一样。
//! 队列满只丢旧进度，Sys / Msg / 终态必留，不因此踢人。

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex, Notify};
use tokio::task::JoinHandle;

use rumi_core::protocol::{
    dispatch_notice, nid, now_ms, valid_name, valid_source, validate_images, ClientKind, ClientMsg,
    Device, Hist, Image, Line, Phase, Scope, ServerMsg, RUMI, STOPPED,
};
use rumi_core::wire::{frame_of, read_msg, skippable_frame, write_frame};

mod runner_seats;

const HISTORY: usize = 80;
const PROG_KEEP: usize = 4;
const OUT_SOFT: usize = 48;
const WRITE_TRIES: u32 = 3;
/// Remote sessions must not stay silent for ~30s; that matched the old
/// presence interval and middleboxes closed the socket.
const SESSION_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(10);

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
    /// Mounted agent name -> owner and optional place. Not a peer. Kept across disconnect.
    mounts: HashMap<String, crate::agent::backends::Mount>,
    /// Runtime registrations preserve which physical device owns each local mount.
    device_mounts: HashMap<(String, String, String), crate::agent::backends::Mount>,
    /// Mounted names whose copilot process has answered. Not persisted.
    ready: HashSet<String>,
    editor: Option<String>,
    editors: HashSet<String>,
    room: VecDeque<Hist>,
    dms: HashMap<String, VecDeque<Hist>>,
    contexts: HashMap<String, crate::agent::compact::Context>,
    compacting: HashMap<String, CompactPending>,
    reviews: HashMap<String, ReviewEvent>,
    jobs: HashMap<String, Job>,
    /// Per-login LLM MCP config. Never included in chat, task, or progress records.
    mcp_configs: HashMap<String, String>,
    scheduling: bool,
    task_subscribers: HashSet<String>,
    cron_subscribers: HashSet<String>,
    turn_chunk_seq: HashMap<String, u64>,
    main_repo_guards: HashMap<String, jobs::MainRepoGuard>,
    local_job_tx: mpsc::UnboundedSender<LocalJobEvent>,
    local_job_cancels: HashMap<String, watch::Sender<bool>>,
    aide_poll_tasks: HashMap<String, (String, JoinHandle<()>)>,
    pending_tool_auth: HashMap<String, PendingToolAuth>,
    data: PathBuf,
    seq: u64,
    route_epoch: u64,
    /// 本机的机器名（`RUMI_MACHINE`、电脑名、hostname），定时任务按它判定归属。
    machine: Vec<String>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for (_, handle) in self.aide_poll_tasks.values() {
            handle.abort();
        }
    }
}

pub struct Hub {
    pub addr: SocketAddr,
    #[cfg(test)]
    inner: Arc<Mutex<Inner>>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
    _notify: crate::notify::Service,
}

impl Hub {
    pub async fn shutdown(mut self) {
        crate::agent::tools::devices::clear_hub_dispatch();
        crate::agent::tools::task::clear_hub_dispatch();
        let _ = self.shutdown.send(true);
        self.task.abort();
        self._notify.shutdown().await;
    }

    /// `--http-port` > 0 时提供派发。无白名单时仅 127.0.0.1；有白名单时按端口监听并做来源 IP 校验。0 不启动。
    pub(crate) fn spawn_http(&self, port: u16, token: String, allow_ips: Vec<String>) {
        if port == 0 {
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

fn mcp_configs_path(data: &Path) -> PathBuf {
    data.join("mcp-configs.json")
}

fn load_mcp_configs(data: &Path) -> HashMap<String, String> {
    let Ok(bytes) = std::fs::read(mcp_configs_path(data)) else {
        return HashMap::new();
    };
    let Ok(values) = serde_json::from_slice::<HashMap<String, String>>(&bytes) else {
        return HashMap::new();
    };
    values
        .into_iter()
        .filter(|(name, config)| rumi_core::protocol::valid_name(name) && config.len() <= 1024 * 1024)
        .collect()
}

pub(super) fn save_mcp_configs(
    data: &Path,
    configs: &HashMap<String, String>,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(configs).map_err(|e| format!("序列化 MCP 配置失败: {e}"))?;
    std::fs::create_dir_all(data).map_err(|e| format!("创建 MCP 配置目录失败: {e}"))?;
    let path = mcp_configs_path(data);
    let tmp = data.join("mcp-configs.json.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入 MCP 配置失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("设置 MCP 配置权限失败: {e}"))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存 MCP 配置失败: {e}")
    })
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
    crate::agent::prompt::init_agent(&data)?;
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let notify = crate::notify::start(data.clone())?;
    let (room, dms, contexts, reviews) = load_disk(&data);
    let editors = load_editors(&data);
    let mounts = load_mounts(&data);
    let jobs = scheduler::load_queue(&data)?;
    let mcp_configs = load_mcp_configs(&data);
    let (local_job_tx, mut local_job_rx) = mpsc::unbounded_channel();
    let seq = jobs
        .values()
        .map(|job| job.seq)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let inner = Arc::new(Mutex::new(Inner {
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
        mounts,
        device_mounts: HashMap::new(),
        ready: HashSet::new(),
        editor: None,
        editors,
        room,
        dms,
        contexts,
        compacting: HashMap::new(),
        reviews,
        jobs,
        mcp_configs,
        scheduling: false,
        task_subscribers: HashSet::new(),
        cron_subscribers: HashSet::new(),
        turn_chunk_seq: HashMap::new(),
        main_repo_guards: HashMap::new(),
        local_job_tx,
        local_job_cancels: HashMap::new(),
        aide_poll_tasks: HashMap::new(),
        pending_tool_auth: HashMap::new(),
        data,
        seq,
        route_epoch: 0,
        machine: cron::machine_names(),
    }));
    {
        let mut state = inner.lock().await;
        crate::jobs::enable_cache(&state.data);
        state.settle_answered_confirmations();
        crate::jobs::task::reconcile(&state.data)?;
        state.reconcile_running_task_liveness(None, now_ms());
    }

    tokio::spawn(cron::run_ticks(Arc::downgrade(&inner)));
    spawn_session_keepalive(&inner);
    if crate::device_state::processes(&inner.lock().await.data)
        .map_err(std::io::Error::other)?
        .iter()
        .any(|process| process.pid == std::process::id() && process.role == "hub")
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
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else { break };
                    let hub = hub.clone();
                    tokio::spawn(handle(sock, hub));
                }
            }
        }
    });
    // 先开始接登录，再在阻塞线程做一次暂停任务投影，避免占满当前线程导致登录超时。
    let data = inner.lock().await.data.clone();
    tokio::task::spawn_blocking(move || jobs::project_paused_task_jobs(&data))
        .await
        .map_err(std::io::Error::other)?;
    {
        let local = Arc::clone(&inner);
        crate::agent::tools::devices::install_hub_dispatch(Arc::new(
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
    Ok(Hub {
        addr,
        #[cfg(test)]
        inner: inner.clone(),
        shutdown,
        task,
        _notify: notify,
    })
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
                    Ok(mut m) => {
                        let mut h = hub.lock().await;
                        if seat.is_none() {
                            match h.join(&out, m) {
                                Ok(joined) => {
                                    seat = Some(joined);
                                    h.deliver_reviews();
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
                        if let Some(request) = h.agent_route_request(&who, &m) {
                            drop(h);
                            let result = crate::agent::local_intent::route(
                                &request.data, &request.text, &request.agents,
                            ).await;
                            h = hub.lock().await;
                            if h.route_epoch != request.epoch
                                || !h.seats.get(&who).is_some_and(|seat| seat.gen == gen)
                            {
                                continue;
                            }
                            match result {
                                Ok(Some(crate::agent::local_intent::Destination::Agent(target))) => {
                                    if h.agent_route_request(&who, &m).as_ref() == Some(&request) {
                                        if let ClientMsg::Say { runner, .. } = &mut m {
                                            *runner = Some(target);
                                        }
                                    } else {
                                        crate::log_err(&h.data, "本地 agent 候选或任务状态已变化，交回 rumi");
                                    }
                                }
                                Err(error) => {
                                    crate::log_err(&h.data, &format!("本地 agent 分派回退 rumi：{error}"));
                                }
                                Ok(_) => {}
                            }
                        }
                        let probe = matches!(&m, ClientMsg::Devices {
                            action: rumi_core::protocol::DeviceAction::Ping, ..
                        });
                        let next = h.on_client(&who, m);
                        h.deliver_reviews();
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
mod history;
mod jobs;
mod join;
mod link_mcp;
mod mount;
mod outbox;
mod presence;
mod scheduler;
mod task_pool;
mod types;
mod util;

#[cfg(test)]
mod tests;

use history::*;
use mount::*;
use outbox::*;
use types::*;
use util::*;
