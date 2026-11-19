//! Headless transport for the shared execution engine; never starts a hub.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::execution::{finish, job_in_clear, run_plain, run_rumi, JobReq};
use super::run_log::RunLog;
use super::ClientOpts;
use crate::agent::{backends, copilot};
use crate::protocol::{ClientKind, ClientMsg, Scope, ServerMsg, RUMI};
use crate::wire::{read_msg, skippable_frame};

pub(crate) const SESSION: &str = "headless-runner";
const TURN_CHUNK_ACTION: &str = "turn_chunk";
const JOB_HEARTBEAT_ACTION: &str = "job_heartbeat";
const TURN_CHUNK_BYTES: usize = 8192;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
type UpdateFn = fn(&Path, &Path, &str) -> Result<String, String>;

fn shared_update(data: &Path, cwd: &Path, sha: &str) -> Result<String, String> {
    crate::update::run_target(data, cwd, Some(sha))
}

async fn write_msg(
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    msg: &ClientMsg,
) -> io::Result<()> {
    timeout(CONNECT_TIMEOUT, crate::wire::write_msg(write, msg))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hub 写入超时"))?
}

fn instance_lock(data: &Path) -> Result<std::fs::File, Box<dyn std::error::Error>> {
    std::fs::create_dir_all(data)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("runner.lock"))?;
    lock.try_lock()
        .map_err(|e| format!("已有 runner，或无法取得 runner.lock：{e}"))?;
    Ok(lock)
}

fn place_error_for_device(error: String, device: &str) -> String {
    format!("{error}（执行设备：{device}）")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TurnChunkDisk {
    seq: u64,
    source: String,
    done: bool,
    chunk: String,
}

fn turn_chunk_dir(data: &Path) -> PathBuf {
    data.join("log/t/relay")
}

fn turn_chunk_file(data: &Path, job_id: &str) -> PathBuf {
    turn_chunk_dir(data).join(format!("{job_id}.jsonl"))
}

fn split_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let mut end = (start + max_bytes).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = text[start..]
                .char_indices()
                .nth(1)
                .map(|(i, _)| start + i)
                .unwrap_or(text.len());
        }
        out.push(&text[start..end]);
        start = end;
    }
    out
}

fn append_turn_chunk(data: &Path, job_id: &str, item: &TurnChunkDisk) -> Result<(), String> {
    let path = turn_chunk_file(data, job_id);
    std::fs::create_dir_all(turn_chunk_dir(data))
        .map_err(|error| format!("创建全文缓冲目录失败：{error}"))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("写入全文缓冲失败：{error}"))?;
    serde_json::to_writer(&mut file, item).map_err(|error| format!("写入全文缓冲失败：{error}"))?;
    use std::io::Write;
    file.write_all(b"\n")
        .map_err(|error| format!("写入全文缓冲失败：{error}"))
}

fn read_turn_chunks(data: &Path, job_id: &str) -> Vec<TurnChunkDisk> {
    let path = turn_chunk_file(data, job_id);
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Vec::new(),
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<TurnChunkDisk>(line).ok())
        .collect()
}

pub(crate) fn login(opts: &ClientOpts) -> Result<String, String> {
    let name = opts
        .name
        .clone()
        .or_else(super::identity::saved_name)
        .ok_or("runner 需要 --name，或先在 TUI 保存登录名")?;
    if !crate::protocol::valid_name(&name) || crate::protocol::is_rumi(&name) {
        return Err("runner 登录名无效".into());
    }
    Ok(name)
}

pub(crate) async fn run(mut opts: ClientOpts) -> Result<(), Box<dyn std::error::Error>> {
    let name = login(&opts)?;
    opts.name = Some(name);
    let lock = instance_lock(&opts.data)?;
    let _runtime = crate::device_state::Registration::new(&opts.data, "runner")?;
    crate::agent::tools::devices::configure(&opts.host, opts.port, &opts.token);
    let bin = copilot::which_bin();
    let cwd = copilot::cwd();
    let (stop, mut stopped) = watch::channel(false);
    let signals = tokio::spawn(async move {
        let result = wait_stop().await;
        let _ = stop.send(true);
        result
    });
    reconnect(&mut opts, &bin, &cwd, &mut stopped).await;
    signals.await??;
    drop(lock);
    Ok(())
}

fn reconnect_delay(failures: u32) -> Duration {
    Duration::from_millis(200u64 << failures.saturating_sub(1).min(5))
}

pub(super) async fn reconnect(
    opts: &mut ClientOpts,
    bin: &Path,
    cwd: &Path,
    stopped: &mut watch::Receiver<bool>,
) {
    let mut failures = 0u32;
    while !*stopped.borrow() {
        let mut connected_at = None;
        let result =
            connection_once(opts, bin, cwd, stopped, &mut connected_at, shared_update).await;
        if *stopped.borrow() {
            break;
        }
        let error = result.err().unwrap_or_else(|| "连接已结束".into());
        crate::log_err(&opts.data, &format!("runner: {error}"));
        eprintln!("rumi runner: {error}");
        if connected_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(8)) {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let wait = reconnect_delay(failures);
        tokio::select! {
            _ = stopped.changed() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

async fn wait_stop() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

struct Running {
    jobs: HashMap<String, (watch::Sender<bool>, JobReq)>,
    tasks: JoinSet<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        for (cancel, _) in self.jobs.values() {
            let _ = cancel.send(true);
        }
    }
}

fn task_id_from_context_state(job: &JobReq) -> Option<String> {
    crate::repo_policy::task_id_from_state(job.context_state.as_deref())
}

fn should_isolate_repo_edit_task(job: &JobReq) -> bool {
    job.rumi
        && job.edit
        && !job.chat
        && !job.review
        && (crate::repo_policy::is_repository_card(&job.text)
            || crate::repo_policy::is_repository_card_state(job.context_state.as_deref())
            || matches!(
                crate::agent::intent::parse(&job.text),
                crate::agent::intent::Intent::Edit
            ))
}

fn prepare_repo_task_dir(job: &JobReq, base_dir: &Path) -> Result<PathBuf, String> {
    let task_id = task_id_from_context_state(job)
        .ok_or("主仓目录守卫拒绝执行：缺少任务 id，无法生成独立 worktree".to_string())?;
    crate::repo_policy::prepare_task_worktree(base_dir, &task_id)
}

impl Running {
    fn new() -> Self {
        Self {
            jobs: HashMap::new(),
            tasks: JoinSet::new(),
        }
    }

    fn start(
        &mut self,
        job: JobReq,
        net: mpsc::Sender<ClientMsg>,
        data: &Path,
        source_device: &str,
        bin: &Path,
        cwd: &Path,
        context: Option<String>,
        seat_can_edit: bool,
        allow_tools: bool,
    ) {
        if self.jobs.contains_key(&job.job_id) {
            return;
        }
        let (cancel, rx) = watch::channel(false);
        self.jobs.insert(job.job_id.clone(), (cancel, job.clone()));
        let bin = bin.to_path_buf();
        let cwd = cwd.to_path_buf();
        let data = data.to_path_buf();
        let source = source_device.to_string();
        self.tasks.spawn(async move {
            let id = job.job_id.clone();
            let (relay_tx, mut relay_rx) = mpsc::unbounded_channel::<String>();
            let net_for_chunk = net.clone();
            let id_for_chunk = id.clone();
            let data_for_chunk = data.clone();
            let source_for_chunk = source.clone();
            let chunk_task = tokio::spawn(async move {
                let mut seq = 0u64;
                for item in read_turn_chunks(&data_for_chunk, &id_for_chunk) {
                    seq = seq.max(item.seq);
                    let target = serde_json::json!({
                        "seq": item.seq,
                        "source": item.source,
                        "done": item.done
                    })
                    .to_string();
                    if net_for_chunk
                        .send(ClientMsg::TaskEvent {
                            job_id: id_for_chunk.clone(),
                            action: TURN_CHUNK_ACTION.into(),
                            target,
                            result: item.chunk,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                while let Some(raw) = relay_rx.recv().await {
                    for part in split_chunks(&raw, TURN_CHUNK_BYTES) {
                        seq = seq.saturating_add(1);
                        let item = TurnChunkDisk {
                            seq,
                            source: source_for_chunk.clone(),
                            done: false,
                            chunk: part.to_string(),
                        };
                        if let Err(error) = append_turn_chunk(&data_for_chunk, &id_for_chunk, &item)
                        {
                            crate::log_err(
                                &data_for_chunk,
                                &format!("runner 全文缓冲失败：{error}"),
                            );
                            continue;
                        }
                        let target = serde_json::json!({
                            "seq": item.seq,
                            "source": item.source,
                            "done": item.done
                        })
                        .to_string();
                        if net_for_chunk
                            .send(ClientMsg::TaskEvent {
                                job_id: id_for_chunk.clone(),
                                action: TURN_CHUNK_ACTION.into(),
                                target,
                                result: item.chunk,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                seq = seq.saturating_add(1);
                let done = TurnChunkDisk {
                    seq,
                    source: source_for_chunk.clone(),
                    done: true,
                    chunk: String::new(),
                };
                if append_turn_chunk(&data_for_chunk, &id_for_chunk, &done).is_ok() {
                    let target = serde_json::json!({
                        "seq": done.seq,
                        "source": done.source,
                        "done": done.done
                    })
                    .to_string();
                    let _ = net_for_chunk
                        .send(ClientMsg::TaskEvent {
                            job_id: id_for_chunk.clone(),
                            action: TURN_CHUNK_ACTION.into(),
                            target,
                            result: done.chunk,
                        })
                        .await;
                }
            });
            if job.rumi {
                let side = job.foreground;
                run_rumi(
                    job,
                    net,
                    bin,
                    cwd,
                    rx,
                    side,
                    seat_can_edit,
                    allow_tools,
                    Arc::new(Mutex::new(RunLog::default())),
                    Some(relay_tx),
                )
                .await;
            } else {
                run_plain(job, net, bin, cwd, allow_tools, rx, context, Some(relay_tx)).await;
            }
            let _ = chunk_task.await;
            id
        });
    }
}

pub(crate) async fn connection(
    opts: &mut ClientOpts,
    bin: &Path,
    cwd: &Path,
    stopped: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    connection_once(opts, bin, cwd, stopped, &mut None, shared_update).await
}

async fn connection_once(
    opts: &mut ClientOpts,
    bin: &Path,
    cwd: &Path,
    stopped: &mut watch::Receiver<bool>,
    connected_at: &mut Option<std::time::Instant>,
    updater: UpdateFn,
) -> Result<(), String> {
    let mut name = login(opts)?;
    let sock = tokio::select! {
        _ = stopped.changed() => return Ok(()),
        result = timeout(CONNECT_TIMEOUT, TcpStream::connect((opts.host.as_str(), opts.port))) =>
            result.map_err(|_| "连接 hub 超时".to_string())?.map_err(|e| e.to_string())?,
    };
    crate::wire::tune_socket(&sock);
    let (mut read, mut write) = sock.into_split();
    let device = super::device::stable_device(&opts.data);
    write_msg(
        &mut write,
        &ClientMsg::Join {
            name: name.clone(),
            token: opts.token.clone(),
            agent: true,
            editor: opts.edit,
            silent: false,
            device: device.clone(),
            client_kind: ClientKind::Desktop,
            session: SESSION.into(),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let config = crate::client::device::prepare_mcp_config(&opts.data)?;
    write_msg(&mut write, &ClientMsg::McpConfig { config })
        .await
        .map_err(|e| e.to_string())?;
    let hello = tokio::select! {
        _ = stopped.changed() => return Ok(()),
        result = timeout(CONNECT_TIMEOUT, read_msg::<ServerMsg>(&mut read)) =>
            result.map_err(|_| "hub 登录超时".to_string())?.map_err(|e| e.to_string())?,
    };
    let ServerMsg::Ok { backends: rows, .. } = hello else {
        return Err(match hello {
            ServerMsg::Err { message } => message,
            _ => "hub 未确认登录".into(),
        });
    };
    *connected_at = Some(std::time::Instant::now());
    let snapshot = super::device::local_update_snapshot();
    write_msg(
        &mut write,
        &ClientMsg::DeviceStatus {
            sha: snapshot.sha,
            update_state: snapshot.update_state,
            update_error: snapshot.update_error,
            deployment: Some(
                crate::device_state::collect_async(opts.data.clone(), cwd.to_path_buf()).await?,
            ),
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut mounts: HashMap<_, _> = backends::load(&opts.data)
        .into_iter()
        .filter(|(agent, mount)| agent.as_str() != RUMI && mount.owner == name)
        .collect();
    let mut sync_rows = Vec::new();
    let mut changed = false;
    for (agent, mount) in mounts.iter_mut() {
        if backends::duty(&opts.data, agent).is_none() {
            return Err(format!("本机缺少 agents/{agent}.md 职责正文"));
        }
        let (cwd, context) = backends::check_paths(
            (!mount.cwd.is_empty()).then_some(mount.cwd.as_str()),
            (!mount.context.is_empty()).then_some(mount.context.as_str()),
        )?;
        let cwd = cwd.map(|value| crate::client::device::normalize_home_path(&value));
        if mount.cwd != cwd.clone().unwrap_or_default() {
            mount.cwd = cwd.clone().unwrap_or_default();
            changed = true;
        }
        if mount.context != context.clone().unwrap_or_default() {
            mount.context = context.clone().unwrap_or_default();
            changed = true;
        }
        sync_rows.push((agent.clone(), cwd, context));
    }
    if changed {
        backends::save(&opts.data, &mounts);
    }
    for (agent, cwd, context) in sync_rows {
        write_msg(
            &mut write,
            &ClientMsg::Mount {
                name: agent,
                on: true,
                cwd,
                context,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    let mut places: HashMap<String, (String, String)> = rows
        .into_iter()
        .map(|row| (row.name, (row.cwd, row.context)))
        .collect();
    let local_agents: HashSet<_> = mounts.keys().cloned().collect();
    places.extend(
        mounts
            .into_iter()
            .map(|(agent, mount)| (agent, (mount.cwd, mount.context))),
    );
    let mut local_targets: HashMap<_, _> = local_agents
        .iter()
        .map(|agent| {
            (
                crate::protocol::device_agent_target(&name, &device, agent),
                agent.clone(),
            )
        })
        .collect();
    let (net, mut outgoing) = mpsc::channel(64);
    let _reporter = crate::device_state::report(opts.data.clone(), cwd.to_path_buf(), net.clone());
    let mut running = Running::new();
    let mut pulses = copilot::subscribe_voices();
    let mut activation_tick = tokio::time::interval(Duration::from_secs(1));
    let _drain_receipt = crate::update::DrainReceipt::new(&opts.data)?;
    let mut drain_request = None;
    let mut drain_acknowledged = false;
    let mut drain_recorded = false;
    let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(30));
    heartbeat_tick.tick().await;
    let mut updates = JoinSet::new();
    let mut probe = None;
    let probe_deadline = tokio::time::sleep(CONNECT_TIMEOUT);
    tokio::pin!(probe_deadline);
    let result = 'connection: loop {
        let incoming = read_msg::<ServerMsg>(&mut read);
        tokio::pin!(incoming);
        loop {
            tokio::select! {
                biased;
                _ = stopped.changed() => break 'connection Ok(()),
                _ = &mut probe_deadline, if probe.is_some() =>
                    break 'connection Err("hub 保活超时".into()),
                msg = outgoing.recv() => {
                    if let Some(msg) = msg {
                        if let Err(error) = write_msg(&mut write, &msg).await {
                            break 'connection Err(error.to_string());
                        }
                    }
                }
                done = running.tasks.join_next(), if !running.tasks.is_empty() => {
                    match done {
                        Some(Ok(id)) => { running.jobs.remove(&id); },
                        Some(Err(error)) => break 'connection Err(format!("执行任务退出：{error}")),
                        None => {},
                    }
                }
                changed = pulses.changed() => {
                    if changed.is_ok() {
                        let pulse = pulses.borrow().clone();
                        if local_agents.contains(&pulse.name) {
                            if let Err(error) = write_msg(&mut write, &ClientMsg::Ready {
                                name: pulse.name, on: pulse.ready,
                            }).await {
                                break 'connection Err(error.to_string());
                            }
                        }
                    }
                }
                _ = activation_tick.tick(), if opts.port != 18787 => {
                    let pending = crate::update::activation_pending(&opts.data)?;
                    if pending && drain_request.is_none() {
                        let id = crate::protocol::nid();
                        write_msg(&mut write, &ClientMsg::RunnerDrain { id: id.clone() })
                            .await.map_err(|error| error.to_string())?;
                        drain_request = Some(id);
                    }
                    let idle = running.jobs.is_empty() && running.tasks.is_empty()
                        && updates.is_empty() && outgoing.is_empty();
                    if drain_acknowledged && idle {
                        if !pending {
                            break 'connection Err("延后启用结束，恢复接单".into());
                        }
                        if !drain_recorded {
                            crate::update::write_drain_receipt(&opts.data)?;
                            drain_recorded = true;
                        }
                    }
                }
                done = updates.join_next(), if !updates.is_empty() => {
                    match done {
                        Some(Ok(Ok(()))) => {},
                        Some(Ok(Err(error))) => {
                            crate::log_err(&opts.data, &format!("runner 更新检查失败：{error}"));
                        }
                        Some(Err(error)) => {
                            crate::log_err(&opts.data, &format!("runner 更新检查退出：{error}"));
                        }
                        None => {},
                    }
                }
                _ = heartbeat_tick.tick() => {
                    let id = crate::protocol::nid();
                    if let Err(error) = write_msg(&mut write, &ClientMsg::Devices {
                        id: id.clone(),
                        action: crate::protocol::DeviceAction::List,
                        target: String::new(),
                        text: String::new(),
                        from: String::new(),
                    }).await {
                        break 'connection Err(error.to_string());
                    }
                    probe = Some(id);
                    probe_deadline.as_mut().reset(tokio::time::Instant::now() + CONNECT_TIMEOUT);
                    let jobs: Vec<String> = running.jobs.keys().cloned().collect();
                    for job_id in jobs {
                        if let Err(error) = write_msg(&mut write, &ClientMsg::TaskEvent {
                            job_id,
                            action: JOB_HEARTBEAT_ACTION.into(),
                            target: String::new(),
                            result: String::new(),
                        }).await {
                            break 'connection Err(error.to_string());
                        }
                    }
                }
                msg = &mut incoming => {
                    let msg = match msg {
                        Ok(msg) => msg,
                        Err(error) if skippable_frame(&error) => {
                            crate::log_err(&opts.data, &format!("runner 丢弃坏帧：{error}"));
                            continue 'connection;
                        }
                        Err(error) => break 'connection Err(error.to_string()),
                    };
                    match msg {
                        ServerMsg::DeviceUpdate { sha } => {
                            if opts.port != 18787 && updates.is_empty() {
                                let data = opts.data.clone();
                                let cwd = cwd.to_path_buf();
                                let net = net.clone();
                                updates.spawn(async move { update_status(data, cwd, net, sha, updater).await });
                            }
                        }
                        ServerMsg::RunnerDrainAck { id }
                            if drain_request.as_deref() == Some(id.as_str()) => {
                            drain_acknowledged = true;
                        }
                        ServerMsg::DeviceReply { id, result, error }
                            if probe.as_deref() == Some(id.as_str()) => {
                            if let Some(error) = error {
                                break 'connection Err(format!("hub 保活失败：{error}"));
                            }
                            if result.is_none() {
                                break 'connection Err("hub 保活响应缺少结果".into());
                            }
                            probe = None;
                        }
                        ServerMsg::Name { name: renamed } => {
                            if !crate::protocol::valid_name(&renamed)
                                || crate::protocol::is_rumi(&renamed)
                            {
                                break 'connection Err("hub 返回了无效 runner 登录名".into());
                            }
                            let old = std::mem::replace(&mut name, renamed);
                            opts.name = Some(name.clone());
                            let mut saved = backends::load(&opts.data);
                            let mut changed = false;
                            for mount in saved.values_mut() {
                                if mount.owner == old {
                                    mount.owner = name.clone();
                                    changed = true;
                                }
                            }
                            if changed {
                                backends::save(&opts.data, &saved);
                            }
                            local_targets = local_agents
                                .iter()
                                .map(|agent| (
                                    crate::protocol::device_agent_target(&name, &device, agent),
                                    agent.clone(),
                                ))
                                .collect();
                        }
                        ServerMsg::McpConfig { config: Some(config) } => {
                            if let Err(error) =
                                crate::client::device::save_mcp_config(&opts.data, &config)
                            {
                                crate::log_err(&opts.data, &format!("runner MCP 配置保存失败: {error}"));
                            }
                        }
                        ServerMsg::Job { .. } => {
                            let job = JobReq::from_server(msg, &name).expect("job frame");
                            if job.scope == Scope::Dm && !opts.accept_dm {
                                finish(&net, &job, Err("未接受私信任务".into())).await;
                            } else {
                                if let Err(error) = crate::client::device::apply_mcp_config(
                                    &opts.data,
                                    job.mcp_config.as_deref(),
                                ) {
                                    finish(&net, &job, Err(error)).await;
                                    continue 'connection;
                                }
                                let place = places.get(&job.voice);
                                let mut dir =
                                    match place.map(|p| p.0.as_str()).filter(|p| !p.is_empty()) {
                                    Some(raw) => match backends::resolve_place_dir(raw) {
                                        Ok(dir) => dir,
                                        Err(error) => {
                                            finish(&net, &job, Err(place_error_for_device(error, &device)))
                                            .await;
                                            continue 'connection;
                                        }
                                    },
                                    None => cwd.to_path_buf(),
                                };
                                if should_isolate_repo_edit_task(&job) {
                                    match prepare_repo_task_dir(&job, &dir) {
                                        Ok(task_dir) => dir = task_dir,
                                        Err(error) => {
                                            finish(&net, &job, Err(error)).await;
                                            continue 'connection;
                                        }
                                    }
                                }
                                let context = place.map(|p| p.1.clone()).filter(|p| !p.is_empty());
                                running.start(
                                    job,
                                    net.clone(),
                                    &opts.data,
                                    &device,
                                    bin,
                                    &dir,
                                    context,
                                    opts.edit,
                                    opts.allow_tools,
                                );
                            }
                        }
                        ServerMsg::Cancel { job_id } => {
                            if let Some((cancel, _)) = running.jobs.get(&job_id) { let _ = cancel.send(true); }
                        }
                        ServerMsg::Cleared { scope, a, b } => {
                            for (cancel, job) in running.jobs.values() {
                                if !job.task && job_in_clear(job, scope, &a, &b, &name) {
                                    let _ = cancel.send(true);
                                }
                            }
                        }
                        ServerMsg::Presence { backends, .. } => {
                            for row in backends {
                                if let Some(agent) = local_targets.get(&row.name) {
                                    places.insert(agent.clone(), (row.cwd, row.context));
                                } else if !local_agents.contains(&row.name) {
                                    places.insert(row.name, (row.cwd, row.context));
                                }
                            }
                        }
                        ServerMsg::DevicePing { id } => {
                            if let Err(error) = write_msg(&mut write, &ClientMsg::DevicePong { id }).await {
                                break 'connection Err(error.to_string());
                            }
                        }
                        ServerMsg::Compact { id, prompt } => {
                            let net = net.clone();
                            let bin = bin.to_path_buf();
                            let cwd = cwd.to_path_buf();
                            running.tasks.spawn(async move {
                                let (summary, error) = match copilot::compact(bin, cwd, prompt).await {
                                    Ok(summary) => (summary, String::new()),
                                    Err(error) => (String::new(), error),
                                };
                                let _ = net.send(ClientMsg::CompactResult { id, summary, error }).await;
                                String::new()
                            });
                        }
                        ServerMsg::Err { message } => {
                            crate::log_err(&opts.data, &format!("runner hub: {message}"));
                            eprintln!("rumi runner: {message}");
                        }
                        _ => {},
                    }
                    continue 'connection;
                }
            }
        }
    };
    for (cancel, _) in running.jobs.values() {
        let _ = cancel.send(true);
    }
    // Closing transport fences old job ids before their local cancellation completes.
    drop(write);
    drop(outgoing);
    let _ = timeout(Duration::from_secs(5), async {
        while running.tasks.join_next().await.is_some() {}
    })
    .await;
    result
}

async fn update_status(
    data: PathBuf,
    cwd: PathBuf,
    net: mpsc::Sender<ClientMsg>,
    target: String,
    updater: UpdateFn,
) -> Result<(), String> {
    let local = super::device::local_update_snapshot();
    net.send(ClientMsg::DeviceStatus {
        sha: local.sha,
        update_state: "updating".into(),
        update_error: String::new(),
        deployment: None,
    })
    .await
    .map_err(|e| e.to_string())?;
    let (updated, state) = tokio::task::spawn_blocking(move || {
        let mut result = updater(&data, &cwd, &target);
        let state = super::device::primary_repo(&cwd)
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
        sha: super::device::local_update_snapshot().sha,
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

pub(crate) fn service(kind: &str, opts: &ClientOpts) -> Result<String, Box<dyn std::error::Error>> {
    let name = login(opts)?;
    let exe = std::env::current_exe()?;
    let home = std::env::var_os("HOME").ok_or("服务样例需要 HOME")?;
    let cwd = std::env::current_dir()?;
    let data = std::path::absolute(&opts.data)?;
    let mut args = vec![
        exe.display().to_string(),
        "runner".into(),
        "--name".into(),
        name,
        "--data".into(),
        data.display().to_string(),
    ];
    if !opts.edit {
        args.push("--chat".into());
    }
    if !opts.accept_dm {
        args.push("--no-accept-dm".into());
    }
    match kind {
        "launchd" => {
            let xml = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&apos;")
            };
            let arguments = args
                .iter()
                .map(|arg| format!("<string>{}</string>", xml(arg)))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n\
                <key>Label</key><string>org.rumi.runner</string>\n\
                <key>ProgramArguments</key><array>{arguments}</array>\n\
                <key>WorkingDirectory</key><string>{}</string>\n\
                <key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string>\
                <key>PATH</key><string>{}</string></dict>\n\
                <key>RunAtLoad</key><true/>\n</dict></plist>\n",
                xml(&cwd.display().to_string()),
                xml(&PathBuf::from(home).display().to_string()),
                xml(&std::env::var("PATH")?)
            ))
        }
        "systemd" => {
            let quote = |s: &str| {
                format!(
                    "\"{}\"",
                    s.replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace('%', "%%")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                )
            };
            Ok(format!(
                "[Unit]\nDescription=Rumi headless runner\n\n[Service]\n\
                Type=simple\nExecStart={}\nWorkingDirectory={}\nEnvironment={}\n\
                Restart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n",
                args.iter()
                    .map(|arg| quote(arg).replace('$', "$$"))
                    .collect::<Vec<_>>()
                    .join(" "),
                quote(&cwd.display().to_string()),
                quote(&format!("PATH={}", std::env::var("PATH")?))
            ))
        }
        _ => Err("runner --service 只支持 launchd 或 systemd".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_service_templates_resolve_and_escape_paths_without_credentials() {
        let data = crate::test_util::scratch();
        let opts = ClientOpts {
            host: "fiction-hub.example.invalid".into(),
            port: 19876,
            token: "fiction-token-not-a-credential".into(),
            name: Some("fiction-owner".into()),
            data: data.join("fiction & space % $path"),
            edit: false,
            accept_dm: false,
            allow_tools: true,
        };
        let launchd = service("launchd", &opts).unwrap();
        let systemd = service("systemd", &opts).unwrap();
        assert!(launchd.contains("<key>RunAtLoad</key><true/>"));
        assert!(!launchd.contains("KeepAlive"));
        assert!(launchd.contains(&std::env::current_exe().unwrap().display().to_string()));
        assert!(launchd.contains("fiction &amp; space % $path"));
        assert!(systemd.contains("fiction & space %% $$path"));
        for config in [launchd, systemd] {
            assert!(config.contains("--chat") && config.contains("--no-accept-dm"));
            assert!(!config.contains(&opts.token));
            assert!(!config.contains(&opts.host));
        }
        assert!(service("fiction-unsupported", &opts).is_err());
        std::fs::remove_dir_all(data).unwrap();
    }

    fn options(data: &Path, port: u16) -> ClientOpts {
        ClientOpts {
            host: std::net::Ipv4Addr::LOCALHOST.to_string(),
            port,
            token: String::new(),
            name: Some("fiction-runner-owner".into()),
            data: data.to_path_buf(),
            edit: true,
            accept_dm: true,
            allow_tools: true,
        }
    }

    #[tokio::test]
    async fn runner_same_data_duplicate_start_is_rejected_and_lock_releases() {
        let data = crate::test_util::scratch();
        let first = instance_lock(&data).unwrap();
        let error = run(options(&data, 0)).await.unwrap_err().to_string();
        assert!(error.contains("已有 runner"), "{error}");
        drop(first);
        let next = instance_lock(&data).unwrap();
        assert!(instance_lock(&data).is_err());
        drop(next);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn runner_reconnect_backoff_is_exponential_and_capped() {
        assert_eq!(
            (1..=8).map(reconnect_delay).collect::<Vec<_>>(),
            [200, 400, 800, 1600, 3200, 6400, 6400, 6400].map(Duration::from_millis)
        );
        assert_eq!(reconnect_delay(u32::MAX), Duration::from_millis(6400));
    }

    #[test]
    fn task_id_from_context_state_reads_json_id() {
        let mut job = JobReq {
            job_id: "fiction-job".into(),
            runner: "rumi".into(),
            scope: Scope::Room,
            asker: "owner".into(),
            to: None,
            text: "请改代码".into(),
            mcp_config: None,
            images: Vec::new(),
            transcript: Vec::new(),
            edit: true,
            rumi: true,
            review: false,
            reissue: false,
            voice: String::new(),
            prior: String::new(),
            duty: String::new(),
            chat: false,
            task: true,
            foreground: false,
            context_state: Some(r#"{"id":"fiction-task"}"#.into()),
        };
        assert_eq!(
            task_id_from_context_state(&job).as_deref(),
            Some("fiction-task")
        );
        job.context_state = Some("{}".into());
        assert!(task_id_from_context_state(&job).is_none());
    }

    #[test]
    fn should_isolate_repo_edit_task_when_state_marks_repository_card() {
        let job = JobReq {
            job_id: "fiction-job".into(),
            runner: "rumi".into(),
            scope: Scope::Room,
            asker: "owner".into(),
            to: None,
            text: "续跑任务 [fiction-task]".into(),
            mcp_config: None,
            images: Vec::new(),
            transcript: Vec::new(),
            edit: true,
            rumi: true,
            review: false,
            reissue: false,
            voice: String::new(),
            prior: String::new(),
            duty: String::new(),
            chat: false,
            task: false,
            foreground: false,
            context_state: Some(r#"{"id":"fiction-task","goal":"【修复卡】修复问题"}"#.into()),
        };
        assert!(should_isolate_repo_edit_task(&job));
    }

    #[test]
    fn task_worktree_path_uses_task_id_and_repo_name() {
        let path =
            crate::repo_policy::task_worktree_path(Path::new("/tmp/fiction-repo"), "fiction-task")
                .unwrap();
        assert_eq!(path, Path::new("/tmp/fiction-repo-worktrees/fiction-task"));
        assert_eq!(
            crate::repo_policy::task_branch("fiction-task"),
            "task/fiction-task"
        );
    }

    #[test]
    fn place_error_for_device_includes_device_label() {
        let msg = place_error_for_device("工作目录不存在：~/repo".into(), "SMC20502");
        assert_eq!(msg, "工作目录不存在：~/repo（执行设备：SMC20502）");
    }

    async fn accept_join(listener: &tokio::net::TcpListener) -> TcpStream {
        let (mut socket, _) = timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("runner did not reconnect")
            .unwrap();
        let msg = read_msg::<ClientMsg>(&mut socket).await.unwrap();
        assert!(matches!(msg, ClientMsg::Join {
            name, device, session, editor: true, ..
        } if name == "fiction-runner-owner"
            && device == "fiction-runner-device" && session == SESSION));
        assert!(matches!(
            read_msg::<ClientMsg>(&mut socket).await.unwrap(),
            ClientMsg::McpConfig { .. }
        ));
        socket
    }

    fn hello() -> ServerMsg {
        ServerMsg::Ok {
            name: "fiction-runner-owner".into(),
            active_jobs: None,
            peers: Vec::new(),
            agents: Vec::new(),
            room: Vec::new(),
            dm: Vec::new(),
            owned: Vec::new(),
            devices: Vec::new(),
            backends: Vec::new(),
        }
    }

    #[tokio::test]
    async fn runner_reconnects_after_refusal_early_eof_and_login_timeout() {
        use tokio::io::AsyncWriteExt;

        let data = crate::test_util::scratch();
        std::fs::write(data.join("device"), "fiction-runner-device").unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut opts = options(&data, addr.port());
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process = tokio::spawn(async move {
            reconnect(&mut opts, Path::new("/fiction/unused"), &cwd, &mut stopped).await;
        });
        timeout(Duration::from_secs(2), async {
            while !data.join("error.log").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("initial connection refusal was not logged");
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let mut first = accept_join(&listener).await;
        first.write_all(&[1, 0]).await.unwrap();
        drop(first);
        let stalled = accept_join(&listener).await;
        let (mut recovered, _) =
            timeout(CONNECT_TIMEOUT + Duration::from_secs(3), listener.accept())
                .await
                .expect("login timeout did not trigger reconnect")
                .unwrap();
        let join = read_msg::<ClientMsg>(&mut recovered).await.unwrap();
        assert!(matches!(join, ClientMsg::Join { name, device, session, .. }
            if name == "fiction-runner-owner" && device == "fiction-runner-device" && session == SESSION));
        read_msg::<ClientMsg>(&mut recovered).await.unwrap();
        crate::wire::write_msg(&mut recovered, &hello())
            .await
            .unwrap();
        assert!(matches!(
            read_msg::<ClientMsg>(&mut recovered).await.unwrap(),
            ClientMsg::DeviceStatus { .. }
        ));
        crate::wire::write_msg(
            &mut recovered,
            &ServerMsg::DevicePing {
                id: "fiction-recovered".into(),
            },
        )
        .await
        .unwrap();
        let pong = timeout(
            Duration::from_secs(2),
            read_msg::<ClientMsg>(&mut recovered),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(pong, ClientMsg::DevicePong { id } if id == "fiction-recovered"));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), process)
            .await
            .unwrap()
            .unwrap();
        let log = std::fs::read_to_string(data.join("error.log")).unwrap();
        assert!(log.contains("early eof"), "{log}");
        assert!(log.contains("hub 登录超时"), "{log}");
        drop(stalled);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn runner_freshness_writes_idle_receipt_only_after_hub_drain_ack() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("device"), "fiction-runner-device").unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut opts = options(&data, listener.local_addr().unwrap().port());
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process = tokio::spawn(async move {
            connection(&mut opts, Path::new("/fiction/unused"), &cwd, &mut stopped).await
        });
        let mut socket = accept_join(&listener).await;
        crate::wire::write_msg(&mut socket, &hello()).await.unwrap();
        assert!(matches!(
            read_msg::<ClientMsg>(&mut socket).await.unwrap(),
            ClientMsg::DeviceStatus { .. }
        ));
        std::fs::write(
            data.join("update-activate.json"),
            serde_json::to_vec("2222222222222222222222222222222222222222").unwrap(),
        )
        .unwrap();
        let drain = timeout(Duration::from_secs(3), read_msg::<ClientMsg>(&mut socket))
            .await
            .unwrap()
            .unwrap();
        let ClientMsg::RunnerDrain { id } = drain else {
            panic!("missing drain request")
        };
        let receipt = data
            .join("runtime")
            .join(format!("{}.update-ready", std::process::id()));
        assert!(!receipt.exists());
        crate::wire::write_msg(
            &mut socket,
            &ServerMsg::DevicePing {
                id: "still-connected".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(read_msg::<ClientMsg>(&mut socket).await.unwrap(),
            ClientMsg::DevicePong { id } if id == "still-connected"));
        assert!(!receipt.exists());
        crate::wire::write_msg(&mut socket, &ServerMsg::RunnerDrainAck { id })
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            while !receipt.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("idle runner did not acknowledge drain");
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!receipt.exists());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn runner_update_fetch_does_not_block_transport_or_discard_partial_frame() {
        use tokio::io::AsyncWriteExt;

        let data = crate::test_util::scratch();
        std::fs::write(data.join("device"), "fiction-runner-device").unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let http = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let remote = format!("http://{}/fiction.git", http.local_addr().unwrap());
        for args in [
            vec!["init", "--quiet"],
            vec!["remote", "add", "origin", &remote],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&data)
                .status()
                .unwrap()
                .success());
        }
        let mut opts = options(&data, listener.local_addr().unwrap().port());
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process = tokio::spawn(async move {
            fn fetch_only(_: &Path, repo: &Path, _: &str) -> Result<String, String> {
                super::super::device::origin_main_sha(repo)
            }
            connection_once(
                &mut opts,
                Path::new("/fiction/unused"),
                &cwd,
                &mut stopped,
                &mut None,
                fetch_only,
            )
            .await
        });
        let mut socket = accept_join(&listener).await;
        crate::wire::write_msg(&mut socket, &hello()).await.unwrap();
        assert!(matches!(
            read_msg::<ClientMsg>(&mut socket).await.unwrap(),
            ClientMsg::DeviceStatus { .. }
        ));
        crate::wire::write_msg(
            &mut socket,
            &ServerMsg::DeviceUpdate {
                sha: "2222222222222222222222222222222222222222".into(),
            },
        )
        .await
        .unwrap();
        assert!(matches!(read_msg::<ClientMsg>(&mut socket).await.unwrap(),
            ClientMsg::DeviceStatus { update_state, .. } if update_state == "updating"));
        let frame = crate::wire::frame_of(&ServerMsg::DevicePing {
            id: "fiction-fragmented".into(),
        })
        .unwrap();
        socket.write_all(&frame[..2]).await.unwrap();
        let (mut fetch, _) = timeout(Duration::from_secs(35), http.accept())
            .await
            .expect("runner did not start update fetch")
            .unwrap();
        socket.write_all(&frame[2..]).await.unwrap();
        let pong = timeout(Duration::from_secs(2), async {
            loop {
                match read_msg::<ClientMsg>(&mut socket).await.unwrap() {
                    ClientMsg::Devices { id, .. } => {
                        crate::wire::write_msg(
                            &mut socket,
                            &ServerMsg::DeviceReply {
                                id,
                                result: Some(serde_json::json!({})),
                                error: None,
                            },
                        )
                        .await
                        .unwrap();
                    }
                    msg => break msg,
                }
            }
        })
        .await
        .expect("git fetch blocked runner transport");
        assert!(matches!(pong, ClientMsg::DevicePong { id } if id == "fiction-fragmented"));
        fetch
            .write_all(
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        drop(fetch);
        let status = timeout(Duration::from_secs(3), read_msg::<ClientMsg>(&mut socket))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(status, ClientMsg::DeviceStatus { update_state, .. }
            if update_state == "failed")
        );
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn runner_unresponsive_hub_probe_times_out_and_reconnects() {
        let data = crate::test_util::scratch();
        std::fs::write(data.join("device"), "fiction-runner-device").unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut opts = options(&data, listener.local_addr().unwrap().port());
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process = tokio::spawn(async move {
            reconnect(&mut opts, Path::new("/fiction/unused"), &cwd, &mut stopped).await;
        });
        let mut stalled = accept_join(&listener).await;
        crate::wire::write_msg(&mut stalled, &hello())
            .await
            .unwrap();
        read_msg::<ClientMsg>(&mut stalled).await.unwrap();
        timeout(Duration::from_secs(35), async {
            loop {
                if matches!(
                    read_msg::<ClientMsg>(&mut stalled).await.unwrap(),
                    ClientMsg::Devices { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .expect("runner did not probe idle hub");
        let (mut recovered, _) =
            timeout(CONNECT_TIMEOUT + Duration::from_secs(3), listener.accept())
                .await
                .expect("unresponsive hub did not trigger reconnect")
                .unwrap();
        assert!(
            matches!(read_msg::<ClientMsg>(&mut recovered).await.unwrap(),
            ClientMsg::Join { name, device, session, .. }
                if name == "fiction-runner-owner" && device == "fiction-runner-device" && session == SESSION)
        );
        read_msg::<ClientMsg>(&mut recovered).await.unwrap();
        crate::wire::write_msg(&mut recovered, &hello())
            .await
            .unwrap();
        assert!(matches!(
            read_msg::<ClientMsg>(&mut recovered).await.unwrap(),
            ClientMsg::DeviceStatus { .. }
        ));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(2), process)
            .await
            .unwrap()
            .unwrap();
        assert!(std::fs::read_to_string(data.join("error.log"))
            .unwrap()
            .contains("hub 保活超时"));
        std::fs::remove_dir_all(data).unwrap();
    }
}
