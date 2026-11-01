//! 会话事件循环：读帧、改房间、回推，不等人把 Copilot 跑完。
//! Job：单 runner 同时一个 inflight，其余排队。rumi 执行中可再接一段，池子两段。断线取消该 runner 的 Job。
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
use tokio::sync::{watch, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::protocol::{
    dispatch_notice, nid, now_ms, valid_name, valid_source, validate_images, ClientKind, ClientMsg,
    Device, Hist, Image, Line, Phase, Scope, ServerMsg, RUMI, STOPPED,
};
use crate::wire::{frame_of, read_msg, skippable_frame, write_frame};

const HISTORY: usize = 80;
const PROG_KEEP: usize = 4;
const OUT_SOFT: usize = 48;
const WRITE_TRIES: u32 = 3;

/// Client ids are replay keys. Anything else gets a fresh hub id, same as before.
fn accept_line_id(raw: &str) -> String {
    let id = raw.trim();
    if (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        id.to_string()
    } else {
        nid()
    }
}

fn stored_msg(item: &Hist) -> Option<ServerMsg> {
    match item {
        Hist::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => Some(ServerMsg::Msg {
            id: id.clone(),
            scope: *scope,
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
            ts: *ts,
        }),
        _ => None,
    }
}

fn image_caption(text: &str, images: &[Image]) -> String {
    if images.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n[图片 ×{}]", images.len())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Life {
    Queued,
    Inflight,
}

struct AskFlags {
    submission_id: String,
    edit: bool,
    rumi: bool,
    images: Vec<Image>,
    /// Silent dispatcher that should also receive DM progress.
    watch: Option<String>,
    relay_path: Vec<String>,
    /// 失败或没做完就再派。房间任务默认开。`rumi send` 用派发字段决定。
    loop_on: bool,
    loop_max: u32,
    parent: String,
    iter: u32,
    /// 设了的话，启动前先告诉这个上游的等待方：下一棒的 id。
    continue_of: Option<String>,
    task: bool,
    review_of: String,
    goal: Option<String>,
    chat: bool,
    managed: bool,
}

impl AskFlags {
    fn task(watch: Option<String>) -> Self {
        Self {
            submission_id: String::new(),
            edit: false,
            rumi: false,
            images: Vec::new(),
            watch,
            relay_path: Vec::new(),
            loop_on: true,
            loop_max: crate::job_loop::DEFAULT_MAX,
            parent: String::new(),
            iter: 1,
            continue_of: None,
            task: false,
            review_of: String::new(),
            goal: None,
            chat: false,
            managed: false,
        }
    }
}

struct Job {
    submission_id: String,
    id: String,
    scope: Scope,
    asker: String,
    runner: String,
    /// Client that actually runs the job. Empty means runner is that client.
    host: String,
    to: Option<String>,
    text: String,
    goal: String,
    images: Vec<Image>,
    answer: String,
    status: String,
    life: Life,
    seq: u64,
    edit: bool,
    rumi: bool,
    /// Silent session to also receive this job's DM progress. Not a peer.
    watch: Option<String>,
    relay_path: Vec<String>,
    loop_on: bool,
    loop_max: u32,
    parent: String,
    iter: u32,
    task: bool,
    review_of: String,
    chat: bool,
    isolated_stop: bool,
    managed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct ReviewEvent {
    asker: String,
    runner: String,
    goal: String,
    result: String,
    phase: String,
    #[serde(default)]
    review_id: String,
}

/// One live socket. The map key is the person's name for the seat that holds it,
/// or `/{name}/{device}` for another device of that person.
struct Seat {
    person: String,
    device: String,
    kind: ClientKind,
    agent: bool,
    editor: bool,
    gen: u64,
    /// Empty for old clients. Same person + device + session is one socket.
    session: String,
}

struct CompactPending {
    owner: String,
    key: String,
    covered: HashSet<String>,
}

#[derive(PartialEq, Eq)]
struct AgentRouteRequest {
    data: PathBuf,
    text: String,
    agents: Vec<crate::local_intent::Agent>,
    hosts: Vec<String>,
    epoch: u64,
}

struct Inner {
    token: String,
    clients: HashMap<String, Outbox>,
    /// Session keys that must not appear in peers or enter/leave.
    silent: HashSet<String>,
    /// Present for every non-silent socket, keyed like `clients`.
    seats: HashMap<String, Seat>,
    seat_gen: u64,
    agents: HashSet<String>,
    /// Mounted agent name -> owner and optional place. Not a peer. Kept across disconnect.
    mounts: HashMap<String, crate::backends::Mount>,
    /// Mounted names whose copilot process has answered. Not persisted.
    ready: HashSet<String>,
    editor: Option<String>,
    editors: HashSet<String>,
    room: VecDeque<Hist>,
    dms: HashMap<String, VecDeque<Hist>>,
    contexts: HashMap<String, crate::compact::Context>,
    compacting: HashMap<String, CompactPending>,
    reviews: HashMap<String, ReviewEvent>,
    jobs: HashMap<String, Job>,
    task_subscribers: HashSet<String>,
    data: PathBuf,
    seq: u64,
    route_epoch: u64,
}

pub struct Hub {
    pub addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Hub {
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        self.task.abort();
    }

    /// `--http-port` > 0 时在 127.0.0.1 上提供派发。0 不启动。
    pub(crate) fn spawn_http(&self, port: u16, token: String) {
        if port == 0 {
            return;
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let hub = self.addr;
        tokio::spawn(async move {
            if let Err(e) = crate::http::serve(addr, token, hub).await {
                crate::log_err_here(&format!("http: {e}"));
            }
        });
    }
}

pub async fn start_hub(
    host: &str,
    port: u16,
    token: String,
    data: PathBuf,
) -> std::io::Result<Hub> {
    crate::prompt::init_agent(&data)?;
    let listener = TcpListener::bind((host, port)).await?;
    let addr = listener.local_addr()?;
    let (room, dms, contexts, reviews) = load_disk(&data);
    let editors = load_editors(&data);
    let mounts = load_mounts(&data);
    let inner = Arc::new(Mutex::new(Inner {
        token,
        clients: HashMap::new(),
        silent: HashSet::new(),
        seats: HashMap::new(),
        seat_gen: 0,
        agents: HashSet::new(),
        mounts,
        ready: HashSet::new(),
        editor: None,
        editors,
        room,
        dms,
        contexts,
        compacting: HashMap::new(),
        reviews,
        jobs: HashMap::new(),
        task_subscribers: HashSet::new(),
        data,
        seq: 1,
        route_epoch: 0,
    }));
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
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else { break };
                    let hub = hub.clone();
                    tokio::spawn(handle(sock, hub));
                }
            }
        }
    });
    Ok(Hub {
        addr,
        shutdown,
        task,
    })
}

async fn handle(sock: TcpStream, hub: Arc<Mutex<Inner>>) {
    let _ = sock.set_nodelay(true);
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
                        if let Some(request) = h.agent_route_request(&who, &m) {
                            drop(h);
                            let result = crate::local_intent::route(
                                &request.data, &request.text, &request.agents,
                            ).await;
                            h = hub.lock().await;
                            let seat_live = h.seats.get(&who).is_some_and(|seat| seat.gen == gen);
                            let route_current = seat_live && h.route_epoch == request.epoch;
                            if route_current {
                                match result {
                                    Ok(Some(crate::local_intent::Destination::Agent(target))) => {
                                        if h.agent_route_request(&who, &m).as_ref() == Some(&request)
                                        {
                                            if let ClientMsg::Say { runner, .. } = &mut m {
                                                *runner = Some(target);
                                            }
                                        } else {
                                            crate::log_err(
                                                &h.data,
                                                "本地 agent 候选或任务状态已变化，交回 rumi",
                                            );
                                        }
                                    }
                                    Err(error) => {
                                        crate::log_err(
                                            &h.data,
                                            &format!("本地 agent 分派回退 rumi：{error}"),
                                        );
                                    }
                                    Ok(_) => {}
                                }
                            } else if seat_live {
                                // 清空使这次分派作废。座位还在，这句不入账。
                                continue;
                            }
                            // 座位已被接替：原句已经读进来，照原样入账，不丢掉。
                        }
                        let next = h.on_client(&who, m);
                        h.deliver_reviews();
                        seat = Some((next, gen));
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

#[derive(Clone)]
struct Outbox {
    inner: Arc<StdMutex<OutInner>>,
    wake: Arc<Notify>,
}

struct OutInner {
    q: VecDeque<OutItem>,
    dead: Option<String>,
    closed: bool,
}

struct OutItem {
    frame: Bytes,
    job: Option<String>,
    droppable: bool,
}

impl Outbox {
    fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(OutInner {
                q: VecDeque::new(),
                dead: None,
                closed: false,
            })),
            wake: Arc::new(Notify::new()),
        }
    }

    /// Live Prog coalesces to `PROG_KEEP`. Droppable frames stay under `OUT_SOFT`
    /// by dropping the oldest. Sys/Msg/Ok/Err/Presence/Job/终态 are not droppable
    /// and are never a reason to drop the peer.
    fn push(&self, frame: Bytes, job: Option<String>, droppable: bool) -> Result<(), String> {
        let mut g = self.inner.lock().unwrap();
        if let Some(why) = &g.dead {
            return Err(why.clone());
        }
        if g.closed {
            return Err("连接已关".into());
        }
        if let Some(id) = &job {
            g.q.retain(|item| item.job.as_deref() != Some(id.as_str()));
            let mut extra = g.q.iter().filter(|item| item.job.is_some()).count();
            while extra >= PROG_KEEP {
                if let Some(i) = g.q.iter().position(|item| item.job.is_some()) {
                    g.q.remove(i);
                    extra -= 1;
                } else {
                    break;
                }
            }
        }
        g.q.push_back(OutItem {
            frame,
            job,
            droppable,
        });
        while g.q.iter().filter(|item| item.droppable).count() > OUT_SOFT {
            let Some(i) = g.q.iter().position(|item| item.droppable) else {
                break;
            };
            g.q.remove(i);
        }
        drop(g);
        self.wake.notify_one();
        Ok(())
    }

    fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.wake.notify_waiters();
    }

    fn mark_dead(&self, why: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.dead.is_none() {
            g.dead = Some(why.to_string());
        }
        g.closed = true;
        drop(g);
        self.wake.notify_waiters();
    }

    async fn next_frame(&self) -> Option<Bytes> {
        loop {
            {
                let mut g = self.inner.lock().unwrap();
                if let Some(item) = g.q.pop_front() {
                    return Some(item.frame);
                }
                if g.closed || g.dead.is_some() {
                    return None;
                }
            }
            self.wake.notified().await;
        }
    }

    /// Transient write errors are retried. A closed peer (broken pipe / reset) is the only
    /// write failure that marks the outbox dead.
    async fn drain(self, write: &mut tokio::net::tcp::OwnedWriteHalf) -> Result<(), String> {
        while let Some(frame) = self.next_frame().await {
            let mut tries = 0u32;
            loop {
                match write_frame(write, &frame).await {
                    Ok(()) => break,
                    Err(e) if write_transient(&e) && tries < WRITE_TRIES => {
                        tries += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(20 * u64::from(tries)))
                            .await;
                    }
                    Err(e) => {
                        let why = format!("写出失败 ({e})");
                        self.mark_dead(&why);
                        return Err(why);
                    }
                }
            }
        }
        Ok(())
    }
}

fn write_transient(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
    )
}

fn classify(msg: &ServerMsg) -> (Option<String>, bool) {
    match msg {
        ServerMsg::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        } => (None, true),
        ServerMsg::Prog {
            phase: Phase::Thinking | Phase::Streaming | Phase::Replace,
            job_id,
            ..
        } => (Some(job_id.clone()), true),
        _ => (None, false),
    }
}

fn deliver(out: &Outbox, msg: &ServerMsg) -> Option<String> {
    let frame = frame_of(msg).ok()?;
    let (job, droppable) = classify(msg);
    out.push(frame, job, droppable).err()
}

fn leave_text(data: &Path, name: &str, why: Option<&str>) -> String {
    match why.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => {
            let path = crate::log_err(data, &format!("{name} 离开: {w}"));
            format!("{name} 离开: {w} · {path}")
        }
        None => format!("{name} 离开"),
    }
}

impl Inner {
    fn agent_route_request(&self, name: &str, msg: &ClientMsg) -> Option<AgentRouteRequest> {
        let ClientMsg::Say {
            text,
            ask: true,
            runner: Some(runner),
            ..
        } = msg
        else {
            return None;
        };
        if !crate::protocol::is_rumi(runner)
            || self.silent.contains(name)
            || !self.seats.contains_key(name)
            || text.contains('@')
            || text.trim().is_empty()
            || text.chars().count() > crate::local_intent::MAX_CHARS
            || crate::intent::steer_local(text).is_some()
            || crate::intent::smalltalk(text, false)
            || matches!(
                crate::intent::parse(text),
                crate::intent::Intent::Spawn | crate::intent::Intent::NeedName
            )
            || self
                .contexts
                .get("")
                .is_some_and(|context| !context.summary.is_empty())
        {
            return None;
        }
        match self.data.join("local-intent.json").try_exists() {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                crate::log_err(
                    &self.data,
                    &format!("本地 agent 分派配置无法检查，交回 rumi：{error}"),
                );
                return None;
            }
        }
        let asker = self.person_of(name);
        if self
            .jobs
            .values()
            .any(|job| job.scope == Scope::Room && (job.asker == asker || job.rumi))
        {
            return None;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if !crate::jobs::room_tasks(&rows, &asker, None).is_empty() {
            return None;
        }
        let mut agents = Vec::new();
        let mut hosts = Vec::new();
        for name in self.reachable_agents() {
            if crate::protocol::is_rumi(&name) {
                continue;
            }
            if let (Some(duty), Some(host)) = (
                crate::backends::duty(&self.data, &name),
                self.runner_host(&name),
            ) {
                agents.push(crate::local_intent::Agent { name, duty });
                hosts.push(host);
            }
        }
        if agents.is_empty() || agents.len() > crate::local_intent::MAX_AGENTS {
            return None;
        }
        Some(AgentRouteRequest {
            data: self.data.clone(),
            text: text.trim().to_string(),
            agents,
            hosts,
            epoch: self.route_epoch,
        })
    }

    fn peers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .clients
            .keys()
            .filter(|n| !self.silent.contains(n.as_str()))
            .map(|k| self.person_of(k))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    fn person_of(&self, key: &str) -> String {
        self.seats
            .get(key)
            .map(|s| s.person.clone())
            .unwrap_or_else(|| key.to_string())
    }

    fn keys_of(&self, person: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .seats
            .iter()
            .filter(|(k, s)| s.person == person && self.clients.contains_key(k.as_str()))
            .map(|(k, _)| (*k).clone())
            .collect();
        keys.sort();
        keys
    }

    fn live(&self, name: &str) -> bool {
        if name.is_empty() || self.silent.contains(name) {
            return false;
        }
        self.clients.contains_key(name) || self.seats.values().any(|s| s.person == name)
    }

    /// Socket that should run jobs for this name. The seat holding the name wins
    /// when it is an agent; otherwise another agent device of that person.
    fn agent_socket(&self, person: &str) -> Option<String> {
        if self.seats.get(person).is_some_and(|s| s.agent) && self.clients.contains_key(person) {
            return Some(person.to_string());
        }
        let mut keys: Vec<String> = self
            .seats
            .iter()
            .filter(|(k, s)| s.person == person && s.agent && self.clients.contains_key(k.as_str()))
            .map(|(k, _)| (*k).clone())
            .collect();
        keys.sort();
        keys.into_iter().next()
    }

    fn device_list(&self) -> Vec<Device> {
        let mut list: Vec<Device> = self
            .seats
            .iter()
            .filter(|(k, _)| {
                self.clients.contains_key(k.as_str()) && !self.silent.contains(k.as_str())
            })
            .map(|(_, s)| Device {
                name: s.person.clone(),
                device: s.device.clone(),
                kind: s.kind,
            })
            .collect();
        list.sort_by(|a, b| (&a.name, &a.device).cmp(&(&b.name, &b.device)));
        list
    }

    fn agents(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .agents
            .iter()
            .filter(|n| self.live(n))
            .cloned()
            .collect();
        names.extend(
            self.mounts
                .keys()
                .filter(|n| crate::backends::duty(&self.data, n).is_some())
                .cloned(),
        );
        names.sort();
        names.dedup();
        names
    }

    fn reachable_agents(&self) -> Vec<String> {
        self.agents()
            .into_iter()
            .filter(|n| self.runner_host(n).is_some())
            .collect()
    }

    /// Silent dispatch sees names that can take a job. If nobody is reachable,
    /// the saved mounts stay so the hub can answer「已挂」instead of「没有 runner」.
    fn dispatch_agents(&self) -> Vec<String> {
        let live = self.reachable_agents();
        let mut names = if live.is_empty() { self.agents() } else { live };
        if names.len() > 1 {
            names.retain(|name| name != RUMI);
        }
        names
    }

    fn backend_rows(&self) -> Vec<crate::protocol::Backend> {
        crate::backends::classify(
            &crate::backends::paired(&self.data, &self.mounts),
            &self.agents,
            |name| self.clients.contains_key(name),
            &self.ready,
        )
    }

    fn runner_host(&self, runner: &str) -> Option<String> {
        if self.silent.contains(runner) {
            return None;
        }
        if runner == RUMI {
            return self
                .editor
                .as_ref()
                .filter(|name| {
                    self.clients.contains_key(*name)
                        && crate::backends::duty(&self.data, RUMI).is_some()
                })
                .cloned();
        }
        if let Some(mount) = self.mounts.get(runner) {
            if crate::backends::duty(&self.data, runner).is_none() {
                return None;
            }
            return self
                .clients
                .contains_key(&mount.owner)
                .then(|| mount.owner.clone());
        }
        if let Some(key) = self.agent_socket(runner) {
            return Some(key);
        }
        self.clients
            .contains_key(runner)
            .then(|| runner.to_string())
    }

    fn presence(&self) -> ServerMsg {
        ServerMsg::Presence {
            peers: self.peers(),
            agents: self.agents(),
            devices: self.device_list(),
            backends: self.backend_rows(),
        }
    }

    fn send_person(&mut self, person: &str, msg: &ServerMsg) {
        let keys = self.keys_of(person);
        if keys.is_empty() {
            self.send_to(person, msg);
            return;
        }
        for key in keys {
            self.send_to(&key, msg);
        }
    }

    fn push_room(&mut self, item: Hist) {
        crate::archive::keep(&self.data, &item);
        self.room.push_back(item);
        trim(&mut self.room);
        self.save();
    }

    fn push_dm(&mut self, a: &str, b: &str, item: Hist) {
        crate::archive::keep(&self.data, &item);
        let key = pair(a, b);
        let log = self.dms.entry(key).or_default();
        log.push_back(item);
        trim(log);
        self.save();
    }

    fn fanout(&mut self, msg: &ServerMsg, except: Option<&str>) {
        let mut dead = Vec::new();
        for (name, tx) in &self.clients {
            if except == Some(name.as_str()) {
                continue;
            }
            if let Some(why) = deliver(tx, msg) {
                dead.push((name.clone(), why));
            }
        }
        for (name, why) in dead {
            self.drop_peer(&name, Some(&why));
        }
    }

    fn send_to(&mut self, name: &str, msg: &ServerMsg) {
        let Some(tx) = self.clients.get(name).cloned() else {
            return;
        };
        if let Some(why) = deliver(&tx, msg) {
            self.drop_peer(name, Some(&why));
        }
    }

    fn find_line(&self, id: &str) -> Option<Hist> {
        let hit = |item: &&Hist| matches!(item, Hist::Msg { id: found, .. } if found == id);
        if let Some(item) = self.room.iter().find(hit) {
            return Some(item.clone());
        }
        for log in self.dms.values() {
            if let Some(item) = log.iter().find(hit) {
                return Some(item.clone());
            }
        }
        None
    }

    /// Same client id already in history. Ack the sender and do not start another job.
    fn replay_line(&mut self, name: &str, id: &str) -> bool {
        let item = self.find_line(id).or_else(|| self.jobs.values()
            .find(|job| job.submission_id == id)
            .map(|job| Hist::Msg {
                id:id.into(), scope:job.scope, from:job.asker.clone(), to:job.to.clone(),
                text:job.goal.clone(), ts:now_ms(),
            }));
        let Some(item) = item else { return false; };
        if matches!(&item, Hist::Msg {from, ..} if from != &self.person_of(name)) {
            self.send_to(name, &ServerMsg::Err { message:"消息 id 已属于另一提交者".into() });
            return true;
        }
        if let Some(msg) = stored_msg(&item) {
            self.send_to(name, &msg);
        }
        true
    }

    fn join(&mut self, tx: &Outbox, msg: ClientMsg) -> Result<(String, u64), String> {
        let ClientMsg::Join {
            name,
            token,
            agent,
            editor,
            silent,
            device,
            client_kind,
            session,
        } = msg
        else {
            return Err("先登录".into());
        };
        if !self.token.is_empty() && token != self.token {
            return Err("token 不对".into());
        }
        if silent {
            return self.join_silent(tx);
        }
        let name = name.trim().to_string();
        if name == RUMI {
            return Err("rumi 是系统角色".into());
        }
        if !valid_name(&name) {
            return Err("名字 1-24，不能有空格或 /".into());
        }
        let device = crate::device::normalize_device(&device);
        let session = crate::device::normalize_session(&session);
        if !device.is_empty() {
            if let Some(key) = self.seat_key(&name, &device, &session) {
                return self.takeover(
                    tx,
                    &key,
                    &name,
                    &device,
                    &session,
                    client_kind,
                    agent,
                    editor,
                );
            }
        }
        // The name key is the dispatch address. A second device or a second
        // session only branches off when that key is already held. Reclaiming
        // a free name keeps mounts and assign pointed at the same person.
        // A different session does not replace the socket that is already live.
        if self.clients.contains_key(&name) || (device.is_empty() && self.live(&name)) {
            if device.is_empty() {
                return Err("名字已被占用".into());
            }
            return self.join_extra(tx, &name, &device, &session, client_kind, agent, editor);
        }
        self.join_primary(tx, &name, &device, &session, client_kind, agent, editor)
    }

    fn seat_key(&self, person: &str, device: &str, session: &str) -> Option<String> {
        self.seats.iter().find_map(|(key, seat)| {
            (seat.person == person && seat.device == device && seat.session == session)
                .then(|| key.clone())
        })
    }

    fn next_gen(&mut self) -> u64 {
        self.seat_gen = self.seat_gen.wrapping_add(1).max(1);
        self.seat_gen
    }

    fn join_primary(
        &mut self,
        tx: &Outbox,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.next_gen();
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(name.to_string(), tx.clone());
        if agent {
            self.agents.insert(name.to_string());
        }
        self.seats.insert(
            name.to_string(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, name, name, true, claimed)
    }

    /// Second live client of `name`. The name key stays with the first seat so
    /// dispatch and DMs keep their old address. A different session on the
    /// same device is this path, not a kick.
    fn join_extra(
        &mut self,
        tx: &Outbox,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let key = if session.is_empty() {
            format!("/{name}/{device}")
        } else {
            format!("/{name}/{device}/{session}")
        };
        let gen = self.next_gen();
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(key.clone(), tx.clone());
        if agent {
            self.agents.insert(name.to_string());
        }
        self.seats.insert(
            key.clone(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, &key, name, true, claimed)
    }

    /// Same name, device, and session. Replace that socket only. No new "进入".
    fn takeover(
        &mut self,
        tx: &Outbox,
        key: &str,
        name: &str,
        device: &str,
        session: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.next_gen();
        // The old process will not finish its inflight. Cancel that socket's jobs
        // before the new one is greeted, or the reissued Say waits forever.
        self.cancel_host(key);
        let other_agent = self
            .seats
            .iter()
            .any(|(k, s)| k != key && s.person == name && s.agent && self.clients.contains_key(k));
        let claimed = self.claim_editor(name, editor);
        self.clients.insert(key.to_string(), tx.clone());
        if agent || other_agent {
            self.agents.insert(name.to_string());
        } else {
            self.agents.remove(name);
        }
        self.seats.insert(
            key.to_string(),
            Seat {
                person: name.to_string(),
                device: device.to_string(),
                kind,
                agent,
                editor: editor && !claimed,
                gen,
                session: session.to_string(),
            },
        );
        self.greet(tx, key, name, false, claimed)
    }

    /// `true` when some other person already owns the workspace.
    fn claim_editor(&mut self, name: &str, editor: bool) -> bool {
        if !editor {
            return false;
        }
        if self.editor.as_ref().is_some_and(|cur| cur != name) {
            return true;
        }
        self.editor = Some(name.to_string());
        self.mounts.insert(
            RUMI.to_string(),
            crate::backends::Mount {
                owner: name.to_string(),
                ..Default::default()
            },
        );
        save_mounts(&self.data, &self.mounts);
        self.editors.insert(name.to_string());
        save_editors(&self.data, &self.editors);
        false
    }

    fn greet(
        &mut self,
        tx: &Outbox,
        key: &str,
        person: &str,
        announce: bool,
        shadowed: bool,
    ) -> Result<(String, u64), String> {
        let gen = self.seats.get(key).map(|s| s.gen).unwrap_or(0);
        self.deliver_ok(tx, key, person);
        if announce {
            let suffix = self
                .seats
                .get(key)
                .map(|s| crate::device::presence_suffix(s.kind, &s.device))
                .unwrap_or_default();
            let text = format!("{person} 进入{suffix}");
            let ts = now_ms();
            self.push_room(Hist::Sys {
                text: text.clone(),
                ts,
            });
            self.fanout(&ServerMsg::Sys { text, ts }, Some(key));
        }
        self.fanout(&self.presence(), None);
        if shadowed {
            self.send_to(
                key,
                &ServerMsg::Err {
                    message: "已有 rumi 工作空间".into(),
                },
            );
        }
        Ok((key.to_string(), gen))
    }

    fn deliver_ok(&mut self, tx: &Outbox, key: &str, person: &str) {
        let mut dm = Vec::new();
        for (pair_key, log) in &self.dms {
            let mut parts = pair_key.split('\0');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            if a == person || b == person {
                dm.extend(log.iter().cloned());
            }
        }
        dm.sort_by_key(hist_ts);
        let owned = if key == person {
            self.owned_by(person)
        } else {
            Vec::new()
        };
        let _ = deliver(
            tx,
            &ServerMsg::Ok {
                name: person.to_string(),
                peers: self.peers(),
                agents: self.agents(),
                room: self.room.iter().cloned().collect(),
                dm,
                owned,
                devices: self.device_list(),
                backends: self.backend_rows(),
            },
        );
    }

    /// Token already checked. Not a peer. No enter line, no presence fanout.
    /// Device and kind are ignored: a dispatcher must not show up.
    fn join_silent(&mut self, tx: &Outbox) -> Result<(String, u64), String> {
        let key = format!("~{}", nid());
        self.clients.insert(key.clone(), tx.clone());
        self.silent.insert(key.clone());
        let _ = deliver(
            tx,
            &ServerMsg::Ok {
                name: key.clone(),
                peers: self.peers(),
                agents: self.dispatch_agents(),
                room: self.room.iter().cloned().collect(),
                dm: vec![],
                owned: vec![],
                devices: self.device_list(),
                backends: self.backend_rows(),
            },
        );
        Ok((key, 0))
    }

    fn leave(&mut self, name: &str, gen: u64, why: Option<&str>) {
        if self.seats.get(name).is_some_and(|s| s.gen != gen) {
            return;
        }
        self.drop_peer(name, why);
    }

    fn drop_peer(&mut self, name: &str, why: Option<&str>) {
        self.compacting.retain(|_, pending| pending.owner != name);
        let seat = self.seats.remove(name);
        let person = seat
            .as_ref()
            .map(|s| s.person.clone())
            .unwrap_or_else(|| name.to_string());
        let suffix = seat
            .as_ref()
            .map(|s| crate::device::presence_suffix(s.kind, &s.device))
            .unwrap_or_default();
        let extra = seat.as_ref().is_some_and(|s| s.person != name);
        let silent = self.silent.remove(name);
        let present = self.clients.remove(name).is_some();
        self.task_subscribers.remove(name);
        if silent {
            return;
        }
        let others = self.keys_of(&person);
        if !extra {
            let still_agent = others
                .iter()
                .any(|k| self.seats.get(k).is_some_and(|s| s.agent));
            if !still_agent {
                self.agents.remove(name);
            }
            if self.editor.as_deref() == Some(name)
                && !others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.editor))
            {
                self.editor = None;
            }
            // 断线取消该 runner 的 Job。留着的话，重连后的新 Say 会排在幽灵 inflight 后面，永远不 launch。
            // 另一台还在当 agent 时，只取消这只插座上的，不动它的队列。
            if still_agent {
                self.cancel_host(name);
            } else {
                self.cancel_runner(name);
            }
            self.drop_owned(name);
        } else {
            let still_agent = self.seats.get(&person).is_some_and(|s| s.agent)
                || others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.agent));
            if !still_agent {
                self.agents.remove(&person);
            }
            if self.editor.as_deref() == Some(person.as_str())
                && !self.seats.get(&person).is_some_and(|s| s.editor)
                && !others
                    .iter()
                    .any(|k| self.seats.get(k).is_some_and(|s| s.editor))
            {
                self.editor = None;
            }
            self.cancel_host(name);
        }
        if !present {
            return;
        }
        let shown = if suffix.is_empty() && !others.is_empty() {
            "（未知）".to_string()
        } else {
            suffix
        };
        let text = if shown.is_empty() {
            leave_text(&self.data, &person, why)
        } else {
            match why.map(str::trim).filter(|w| !w.is_empty()) {
                Some(w) => {
                    let path = crate::log_err(&self.data, &format!("{person} 离开: {w}"));
                    format!("{person} 离开: {w}{shown} · {path}")
                }
                None => format!("{person} 离开{shown}"),
            }
        };
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.clone(),
            ts,
        });
        self.fanout(&ServerMsg::Sys { text, ts }, None);
        self.fanout(&self.presence(), None);
    }

    fn is_extra(&self, key: &str) -> bool {
        self.seats.get(key).is_some_and(|s| s.person != key)
    }

    fn on_client(&mut self, name: &str, msg: ClientMsg) -> String {
        if self.silent.contains(name) {
            return self.on_dispatch(name, msg);
        }
        if self.is_extra(name) {
            match &msg {
                ClientMsg::Rename { .. }
                | ClientMsg::Grant { .. }
                | ClientMsg::Mount { .. }
                | ClientMsg::Rumi { .. }
                | ClientMsg::Clear { .. }
                | ClientMsg::Compact { .. } => {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "这台不能改房间，用占着名字的那台".into(),
                        },
                    );
                    return name.to_string();
                }
                _ => {}
            }
        }
        let who = self.person_of(name);
        let (msg, images) = match msg {
            ClientMsg::Ask {
                text,
                to,
                runner,
                images,
                id,
            } => {
                let error = if images.is_empty() {
                    Some("没有图片".to_string())
                } else if to.is_some() && runner.is_some() {
                    Some("私信图片不能指定其他执行者".to_string())
                } else {
                    validate_images(&images).err()
                };
                if let Some(message) = error {
                    self.send_to(name, &ServerMsg::Err { message });
                    return name.to_string();
                }
                let text = if text.trim().is_empty() {
                    "请识别图片内容".to_string()
                } else {
                    text
                };
                let msg = if let Some(to) = to {
                    ClientMsg::Dm {
                        to,
                        text,
                        ask: true,
                        id,
                    }
                } else {
                    ClientMsg::Say {
                        text,
                        ask: true,
                        runner,
                        id,
                    }
                };
                (msg, images)
            }
            msg => (msg, Vec::new()),
        };
        match msg {
            ClientMsg::Retry { job_id, images } => {
                if let Err(message) = self.retry_job(name, &who, &job_id, images) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::Tasks => {
                self.task_subscribers.insert(name.to_string());
                self.send_tasks(name);
            }
            ClientMsg::Task { text, runner, to } => {
                self.start_independent(name, &who, text, runner, to, false);
            }
            ClientMsg::Talk { text, runner, to } => {
                self.start_independent(name, &who, text, runner, to, true);
            }
            ClientMsg::TaskControl { id, action } => {
                if let Err(message) = self.control_task(&who, &id, action) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
            }
            ClientMsg::Plan { job_id, items } => {
                if self.jobs.get(&job_id).is_some_and(|job| {
                    job_host(job) == name && job.life == Life::Inflight && !job.chat
                }) {
                    match crate::tools::plan::validate(&items) {
                        Ok(()) => {
                            if let Err(error) = crate::jobs::save_plan(&self.data, &job_id, &items)
                            {
                                self.send_to(
                                    name,
                                    &ServerMsg::Err {
                                        message: format!("任务计划保存失败：{error}"),
                                    },
                                );
                            } else {
                                self.relay_plan(&job_id, items);
                            }
                        }
                        Err(message) => self.send_to(name, &ServerMsg::Err { message }),
                    }
                } else {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "计划不属于当前执行".into(),
                        },
                    );
                }
            }
            ClientMsg::Ask { .. } => unreachable!("image requests are normalized by on_client"),
            ClientMsg::Join { .. } => {}
            ClientMsg::Assign {
                text,
                runner,
                from,
                to,
                loop_on,
                loop_max,
            } => {
                return self.dispatch(name, text, runner, from, to, loop_on, loop_max);
            }
            ClientMsg::Rename { name: next } => return self.rename(name, &next),
            ClientMsg::Grant { name: who, on } => return self.grant(name, &who, on),
            ClientMsg::Mount {
                name: who,
                on,
                cwd,
                context,
            } => return self.mount(name, &who, on, cwd, context),
            ClientMsg::Ready { name: who, on } => return self.voice_ready(name, &who, on),
            ClientMsg::Rumi { to, text } => return self.rumi_say(name, &to, &text),
            ClientMsg::Clear { to } => return self.clear(name, to),
            ClientMsg::Compact { to } => {
                if let Err(message) = self.start_compact(name, to) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                return name.to_string();
            }
            ClientMsg::CompactResult { id, summary, error } => {
                if let Err(message) = self.finish_compact(name, &id, summary, error) {
                    self.send_to(name, &ServerMsg::Err { message });
                }
                return name.to_string();
            }
            ClientMsg::Say {
                text,
                ask,
                runner,
                id,
            } => {
                let legacy_replay = crate::protocol::replayed_text(&text);
                let text = legacy_replay.unwrap_or(&text).trim().to_string();
                if text.is_empty() {
                    return name.to_string();
                }
                let id = accept_line_id(&id);
                if self.replay_line(name, &id) {
                    return name.to_string();
                }
                let expected_runner = runner.clone().unwrap_or_else(|| who.clone());
                let expected_runner = if crate::protocol::is_rumi(&expected_runner) { RUMI.to_string() } else { expected_runner };
                if ask && legacy_replay.is_some() && !text.contains('\n') && self.jobs.values().any(|job| {
                    job.scope == Scope::Room && job.asker == who && job.text == text
                        && job.images == images && shown_runner(job) == expected_runner
                }) {
                    self.send_to(name, &ServerMsg::Msg {
                        id, scope:Scope::Room, from:who.clone(), to:None, text, ts:now_ms(),
                    });
                    return name.to_string();
                }
                let raw = runner.filter(|r| !r.is_empty());
                let rumi_edit = ask && raw.as_deref().is_some_and(crate::protocol::is_rumi);
                let runner = if rumi_edit {
                    who.clone()
                } else {
                    raw.unwrap_or_else(|| who.clone())
                };
                if ask && !rumi_edit && self.runner_host(&runner).is_none() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: crate::backends::offline_reason(&runner, self.counts(&runner)),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = image_caption(&text, &images);
                let entry = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Room,
                    from: who.clone(),
                    to: None,
                    text: shown.clone(),
                    ts,
                };
                self.push_room(entry);
                self.fanout(
                    &ServerMsg::Msg {
                        id: id.clone(),
                        scope: Scope::Room,
                        from: who.clone(),
                        to: None,
                        text: shown,
                        ts,
                    },
                    None,
                );
                if rumi_edit {
                    self.start_rumi(&who, text, images, id);
                } else if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id;
                    self.assign(&runner, Scope::Room, &who, None, text, flags);
                }
            }
            ClientMsg::Dm { to, text, ask, id } => {
                let to = to.trim().to_string();
                let text = crate::protocol::replayed_text(&text).unwrap_or(&text).trim().to_string();
                if to.is_empty() || text.is_empty() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "用法 /dm 名字 内容".into(),
                        },
                    );
                    return name.to_string();
                }
                let id = accept_line_id(&id);
                if self.replay_line(name, &id) {
                    return name.to_string();
                }
                if to == who {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "不能私信自己".into(),
                        },
                    );
                    return name.to_string();
                }
                if !self.live(&to) {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: format!("{to} 不在线"),
                        },
                    );
                    return name.to_string();
                }
                let ts = now_ms();
                let shown = image_caption(&text, &images);
                let hist = Hist::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown.clone(),
                    ts,
                };
                self.push_dm(&who, &to, hist);
                let msg = ServerMsg::Msg {
                    id: id.clone(),
                    scope: Scope::Dm,
                    from: who.clone(),
                    to: Some(to.clone()),
                    text: shown,
                    ts,
                };
                self.send_person(&who, &msg);
                self.send_person(&to, &msg);
                if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    flags.submission_id = id;
                    self.assign(&to, Scope::Dm, &who, Some(to.clone()), text, flags);
                }
            }
            ClientMsg::Prog {
                job_id,
                scope,
                asker,
                to,
                phase,
                text,
            } => {
                let _ = scope;
                let _ = asker;
                let _ = to;
                let Some(job) = self.jobs.get(&job_id) else {
                    return name.to_string();
                };
                if job_host(job) != name || job.life != Life::Inflight {
                    return name.to_string();
                }
                match phase {
                    Phase::Pulse => {}
                    Phase::Streaming | Phase::Replace => {
                        // 不扇出。仍记下全文，空 Done 和前一段进度还能用。
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            match phase {
                                Phase::Streaming => job.answer.push_str(&text),
                                Phase::Replace => job.answer = text,
                                _ => {}
                            }
                        }
                    }
                    Phase::Thinking | Phase::Note => {
                        if let Some(job) = self.jobs.get_mut(&job_id) {
                            let step = text.trim();
                            if !step.is_empty() {
                                job.status = step.to_string();
                            }
                        }
                        let Some(job) = self.jobs.get(&job_id) else {
                            return name.to_string();
                        };
                        let watch = job.watch.clone();
                        let msg = ServerMsg::Prog {
                            job_id,
                            scope: job.scope,
                            asker: job.asker.clone(),
                            runner: shown_runner(job),
                            to: job.to.clone(),
                            phase,
                            text,
                            ts: now_ms(),
                        };
                        self.relay_prog(&msg, watch.as_deref());
                        self.publish_tasks();
                    }
                    Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                    Phase::Done | Phase::Error => {
                        self.finish_inflight(name, &job_id, phase, text);
                    }
                }
            }
        }
        name.to_string()
    }

    fn rename(&mut self, old: &str, new: &str) -> String {
        let new = new.trim().to_string();
        if new == old {
            self.send_to(old, &ServerMsg::Name { name: new });
            return old.to_string();
        }
        if new == RUMI {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "rumi 是系统角色".into(),
                },
            );
            return old.to_string();
        }
        if !valid_name(&new) {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "名字 1-24，不能有空格或 /".into(),
                },
            );
            return old.to_string();
        }
        if self.clients.contains_key(&new) || self.mounts.contains_key(&new) {
            self.send_to(
                old,
                &ServerMsg::Err {
                    message: "名字已被占用".into(),
                },
            );
            return old.to_string();
        }
        let Some(tx) = self.clients.remove(old) else {
            return old.to_string();
        };
        if self.task_subscribers.remove(old) {
            self.task_subscribers.insert(new.to_string());
        }
        self.clients.insert(new.clone(), tx);
        if self.agents.remove(old) {
            self.agents.insert(new.clone());
        }
        let mut moved = false;
        for mount in self.mounts.values_mut() {
            if mount.owner == old {
                mount.owner = new.clone();
                moved = true;
            }
        }
        if moved {
            save_mounts(&self.data, &self.mounts);
        }
        if self.editor.as_deref() == Some(old) {
            self.editor = Some(new.clone());
        }
        if self.editors.remove(old) {
            self.editors.insert(new.clone());
            save_editors(&self.data, &self.editors);
        }
        for job in self.jobs.values_mut() {
            if job.runner == old {
                job.runner = new.clone();
            }
            if job.host == old {
                job.host = new.clone();
            }
            if job.asker == old {
                job.asker = new.clone();
            }
            if job.to.as_deref() == Some(old) {
                job.to = Some(new.clone());
            }
            if job.watch.as_deref() == Some(old) {
                job.watch = Some(new.clone());
            }
        }
        self.rekey_dms(old, &new);
        self.rekey_seat(old, &new);
        self.send_to(&new, &ServerMsg::Name { name: new.clone() });
        let text = format!("{old} 改名为 {new}");
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.clone(),
            ts,
        });
        self.fanout(&ServerMsg::Sys { text, ts }, None);
        self.fanout(&self.presence(), None);
        new
    }

    fn rekey_seat(&mut self, old: &str, new: &str) {
        if let Some(mut seat) = self.seats.remove(old) {
            seat.person = new.to_string();
            self.seats.insert(new.to_string(), seat);
        }
        for seat in self.seats.values_mut() {
            if seat.person == old {
                seat.person = new.to_string();
            }
        }
    }

    fn rekey_dms(&mut self, old: &str, new: &str) {
        for event in self.reviews.values_mut() {
            if event.asker == old {
                event.asker = new.to_string();
            }
        }
        self.compacting.retain(|_, pending| {
            pending.owner != old && !pending.key.split('\0').any(|p| p == old)
        });
        let context_keys: Vec<_> = self
            .contexts
            .keys()
            .filter(|key| key.split('\0').any(|p| p == old))
            .cloned()
            .collect();
        for key in context_keys {
            if let Some(context) = self.contexts.remove(&key) {
                let mut parts = key.split('\0');
                let a = parts.next().unwrap_or("");
                let b = parts.next().unwrap_or("");
                self.contexts.insert(
                    pair(
                        if a == old { new } else { a },
                        if b == old { new } else { b },
                    ),
                    context,
                );
            }
        }
        let keys: Vec<String> = self
            .dms
            .keys()
            .filter(|k| k.split('\0').any(|p| p == old))
            .cloned()
            .collect();
        for key in keys {
            let Some(taken) = self.dms.remove(&key) else {
                continue;
            };
            let mut parts = key.split('\0');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            let a = if a == old { new } else { a };
            let b = if b == old { new } else { b };
            let log = self.dms.entry(pair(a, b)).or_default();
            log.extend(taken);
            trim(log);
        }
        self.save();
    }

    fn relay_prog(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        if matches!(msg, ServerMsg::Prog { job_id, .. }
            if self.jobs.get(job_id).is_some_and(|job| !job.review_of.is_empty()))
        {
            return;
        }
        let ServerMsg::Prog {
            scope,
            asker,
            runner,
            to,
            ..
        } = msg
        else {
            return;
        };
        if *scope == Scope::Room {
            self.fanout(msg, None);
            return;
        }
        self.send_person(runner, msg);
        if asker != runner {
            self.send_person(asker, msg);
        }
        if let Some(to) = to {
            if to != runner && to != asker {
                self.send_person(to, msg);
            }
        }
        if let Some(w) = watch {
            if w != runner && w != asker && to.as_deref() != Some(w) {
                self.send_to(w, msg);
            }
        }
    }

    fn start_rumi(&mut self, asker: &str, text: String, images: Vec<Image>, submission_id: String) {
        let Some(editor) = self.editor.clone() else {
            self.note("rumi 的工作空间不在线");
            return;
        };
        if !self.live(&editor) {
            self.editor = None;
            self.note("rumi 的工作空间不在线");
            return;
        }
        let may_edit = self.editors.contains(asker);
        let mut flags = AskFlags::task(None);
        flags.edit = may_edit;
        flags.rumi = true;
        flags.images = images;
        flags.submission_id = submission_id;
        self.assign(RUMI, Scope::Room, asker, None, text, flags);
    }

        fn retry_job(&mut self, name: &str, who: &str, id: &str, images: Vec<Image>) -> Result<(), String> {
            validate_images(&images)?;
            let rows = crate::jobs::query(&self.data, &crate::jobs::JobQuery { id: None, limit: usize::MAX });
            let source = rows.iter().find(|row| row.id == id).ok_or("重连任务记录缺失，不能安全重放")?;
            let origin = crate::jobs::root(&rows, id).ok_or("重连任务链缺失")?;
            if origin.from != who || source.kind == "managed_task" || source.kind == "review" {
                return Err("不能重放他人任务或独立任务".into());
            }
            if let Some(live) = self.jobs.values().find(|job| {
                crate::jobs::root(&rows, &job.id).is_some_and(|root| root.id == origin.id)
            }) {
                let live_id = live.id.clone();
                if job_host(live) == name {
                    self.launch(&live_id);
                    return Ok(());
                }
                return Err("原任务仍在执行或等工具；没有启动第二条链".into());
            }
            if rows.iter().any(|row| {
                crate::jobs::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
                    && (matches!(row.phase.as_str(), "accepted" | "cleared") || row.result == STOPPED)
            }) || source.result != "断线取消" {
                return Err("原任务并非断线取消；先核对结果，不能自动重放".into());
            }
            let source = rows.iter().find(|row| {
                crate::jobs::root(&rows, &row.id).is_some_and(|root| root.id == origin.id)
                    && !rows.iter().any(|child| child.parent == row.id)
            }).ok_or("重连任务活链无法判定")?;
            if source.result != "断线取消" {
                return Err("原链已有新的结果，不能重放僵尸任务".into());
            }
            let scope = if source.scope == "room" { Scope::Room } else { Scope::Dm };
            let text = crate::protocol::replayed_text(&origin.task).unwrap_or(&origin.task).to_string();
            let mut flags = AskFlags::task(None);
            flags.parent = source.id.clone();
            flags.goal = Some(origin.task.clone());
            flags.iter = source.iter.saturating_add(1);
            flags.images = images;
            flags.edit = crate::protocol::is_rumi(&source.runner) && self.editors.contains(who);
            flags.rumi = crate::protocol::is_rumi(&source.runner);
            flags.submission_id = origin.submission_id.clone();
            if flags.iter > flags.loop_max {
                return Err("重连恢复已到迭代上限；先核对已有工作".into());
            }
            self.assign(&source.runner, scope, who,
                (scope == Scope::Dm).then(|| source.runner.clone()), text, flags)
                .ok_or_else(|| String::from("重连执行者不在线，任务未启动"))?;
            Ok(())
        }
    fn rumi_say(&mut self, who: &str, to: &str, text: &str) -> String {
        if self.editor.as_deref() != Some(who) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "只有工作空间能代表 rumi".into(),
                },
            );
            return who.to_string();
        }
        let text = text.trim();
        if to.is_empty() || text.is_empty() {
            return who.to_string();
        }
        self.note(text);
        who.to_string()
    }

    fn mount(
        &mut self,
        who: &str,
        raw: &str,
        on: bool,
        cwd: Option<String>,
        context: Option<String>,
    ) -> String {
        let name = raw.trim();
        if crate::protocol::is_rumi(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "rumi 随工作空间自动挂载".into(),
                },
            );
            return who.to_string();
        }
        if !on {
            let Some(mount) = self.mounts.get(name).cloned() else {
                return who.to_string();
            };
            if mount.owner != who {
                self.send_to(
                    who,
                    &ServerMsg::Err {
                        message: "不是你挂的".into(),
                    },
                );
                return who.to_string();
            }
            self.mounts.remove(name);
            self.ready.remove(name);
            save_mounts(&self.data, &self.mounts);
            self.cancel_runner(name);
            self.note(&format!("{name} 已卸下"));
            self.fanout(&self.presence(), None);
            return who.to_string();
        }
        if name == "copilot" || !valid_name(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: crate::backends::AGENT_USAGE.into(),
                },
            );
            return who.to_string();
        }
        if let Some(mut mount) = self.mounts.get(name).cloned() {
            if mount.owner == who {
                if !crate::backends::merge_place(&mut mount, cwd, context) {
                    return who.to_string();
                }
                let note = crate::backends::mounted_note(who, name, &mount, false);
                self.mounts.insert(name.to_string(), mount);
                save_mounts(&self.data, &self.mounts);
                self.note(&note);
                self.fanout(&self.presence(), None);
                return who.to_string();
            }
        }
        if name == who || self.clients.contains_key(name) || self.mounts.contains_key(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "名字已被占用".into(),
                },
            );
            return who.to_string();
        }
        if self
            .mounts
            .iter()
            .filter(|(name, m)| name.as_str() != RUMI && m.owner == who)
            .count()
            >= 8
        {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "最多 8 个".into(),
                },
            );
            return who.to_string();
        }
        let mount = crate::backends::Mount {
            owner: who.to_string(),
            cwd: cwd.unwrap_or_default(),
            context: context.unwrap_or_default(),
        };
        let note = crate::backends::mounted_note(who, name, &mount, true);
        self.mounts.insert(name.to_string(), mount);
        save_mounts(&self.data, &self.mounts);
        self.note(&note);
        self.fanout(&self.presence(), None);
        who.to_string()
    }

    fn counts(&self, name: &str) -> bool {
        self.mounts.contains_key(name) && crate::backends::duty(&self.data, name).is_some()
    }

    fn owned_by(&self, who: &str) -> Vec<String> {
        let mut names: Vec<_> = self
            .mounts
            .iter()
            .filter(|(n, m)| m.owner == who && crate::backends::duty(&self.data, n).is_some())
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        names
    }

    fn drop_owned(&mut self, owner: &str) {
        let names: Vec<String> = self
            .mounts
            .iter()
            .filter(|(_, m)| m.owner == owner)
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            self.cancel_runner(&name);
            self.ready.remove(&name);
        }
    }

    fn voice_ready(&mut self, who: &str, raw: &str, on: bool) -> String {
        let name = raw.trim();
        let Some(mount) = self.mounts.get(name).cloned() else {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "没有这个 agent".into(),
                },
            );
            return who.to_string();
        };
        if mount.owner != who {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "不是你挂的".into(),
                },
            );
            return who.to_string();
        }
        let changed = if on {
            self.ready.insert(name.to_string())
        } else {
            self.ready.remove(name)
        };
        if changed {
            self.fanout(&self.presence(), None);
        }
        who.to_string()
    }

    fn grant(&mut self, who: &str, name: &str, on: bool) -> String {
        if self.editor.as_deref() != Some(who) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "只有工作空间主人能授权".into(),
                },
            );
            return who.to_string();
        }
        if !valid_name(name) {
            self.send_to(
                who,
                &ServerMsg::Err {
                    message: "用法 /grant 名字".into(),
                },
            );
            return who.to_string();
        }
        if on {
            self.editors.insert(name.to_string());
            self.note(&format!("已授权 {name} 修改 rumi"));
        } else {
            self.editors.remove(name);
            self.note(&format!("已收回 {name} 的修改权限"));
        }
        save_editors(&self.data, &self.editors);
        who.to_string()
    }

    fn on_dispatch(&mut self, name: &str, msg: ClientMsg) -> String {
        match msg {
            ClientMsg::Assign {
                text,
                runner,
                from,
                to,
                loop_on,
                loop_max,
            } => self.dispatch(name, text, runner, from, to, loop_on, loop_max),
            _ => {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "只能派发".into(),
                    },
                );
                name.to_string()
            }
        }
    }

    fn dispatch(
        &mut self,
        session: &str,
        text: String,
        runner: Option<String>,
        from: Option<String>,
        to: Option<String>,
        loop_on: Option<bool>,
        loop_max: Option<u32>,
    ) -> String {
        let text = text.trim().to_string();
        if text.is_empty() {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "缺少任务文本".into(),
                },
            );
            return session.to_string();
        }
        let from = from.unwrap_or_default();
        let from = from.trim().to_string();
        if !valid_source(&from) {
            self.send_to(
                session,
                &ServerMsg::Err {
                    message: "来源 1-24，不能有 /".into(),
                },
            );
            return session.to_string();
        }
        let peer = to.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(peer) = peer {
            if !self.live(&peer) {
                self.send_to(
                    session,
                    &ServerMsg::Err {
                        message: format!("{peer} 不在线"),
                    },
                );
                return session.to_string();
            }
            let note = dispatch_notice(&from, &text);
            let ts = now_ms();
            self.push_dm(
                &from,
                &peer,
                Hist::Sys {
                    text: note.clone(),
                    ts,
                },
            );
            let msg = ServerMsg::Sys { text: note, ts };
            self.send_to(session, &msg);
            self.send_person(&peer, &msg);
            let mut flags = AskFlags::task(Some(session.to_string()));
            flags.loop_on = loop_on.unwrap_or(false);
            if let Some(max) = loop_max {
                flags.loop_max = crate::job_loop::clamp_max(max);
            }
            self.assign(&peer, Scope::Dm, &from, Some(peer.clone()), text, flags);
            return session.to_string();
        }
        let runner = match self.resolve_runner(runner.as_deref()) {
            Ok(name) => name,
            Err(message) => {
                self.send_to(session, &ServerMsg::Err { message });
                return session.to_string();
            }
        };
        self.note(&dispatch_notice(&from, &text));
        let mut flags = AskFlags::task(Some(session.to_string()));
        flags.loop_on = loop_on.unwrap_or(false);
        if let Some(max) = loop_max {
            flags.loop_max = crate::job_loop::clamp_max(max);
        }
        let text = if flags.loop_on {
            self.resume_context(&from, &runner, text, &mut flags)
        } else {
            text
        };
        self.assign(&runner, Scope::Room, &from, None, text, flags);
        session.to_string()
    }

    fn resolve_runner(&self, explicit: Option<&str>) -> Result<String, String> {
        let explicit = explicit.map(|name| {
            let name = name.trim();
            if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            }
        });
        let names = self.dispatch_agents();
        crate::backends::choose_runner(
            explicit,
            &names,
            |name| self.runner_host(name).is_some(),
            |name| self.counts(name),
        )
    }

    /// 追加到 log/jobs。不改房间、不改 log/chat、不改 hist.json。
    fn remember_job(&self, id: &str, phase: &str, result: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        self.archive(job, phase, result);
    }

    fn archive(&self, job: &Job, phase: &str, result: &str) {
        crate::archive::append_job_submission(
            &self.data,
            now_ms(),
            &job.id,
            &job.asker,
            &shown_runner(job),
            phase,
            &job.text,
            result,
            &job.parent,
            job.iter,
            if job.managed {
                "managed_task"
            } else if !job.review_of.is_empty() {
                "review"
            } else if job.task {
                "task"
            } else {
                ""
            },
            if job.scope == Scope::Room {
                "room"
            } else {
                "dm"
            },
            &job.submission_id,
        );
        if job.task || job.managed || !job.review_of.is_empty() {
            self.publish_tasks();
        }
    }

    fn send_tasks(&self, name: &str) {
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(tx) = self.clients.get(name) {
            let mut tasks = crate::jobs::task_list(&rows, &self.person_of(name));
            for task in &mut tasks {
                task.todos = crate::jobs::load_plan(&self.data, &task.job_id);
                if matches!(task.status.as_str(), "queued" | "inflight")
                    && !self.jobs.contains_key(&task.job_id)
                {
                    task.status = "error".into();
                    task.result = "执行已失联；请先检查已有工作，再手动继续。".into();
                }
                if let Some(job) = self.jobs.get(&task.job_id) {
                    if job.status.contains("tool-wait") {
                        task.status = "tool-wait".into();
                    }
                    if !job.status.is_empty() {
                        task.result = job.status.clone();
                    }
                }
            }
            let _ = deliver(tx, &ServerMsg::Tasks { tasks });
        }
    }

    fn publish_tasks(&self) {
        for name in &self.task_subscribers {
            if self.clients.contains_key(name) {
                self.send_tasks(name);
            }
        }
    }

    fn relay_plan(&mut self, job_id: &str, items: Vec<crate::protocol::Todo>) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (scope, asker, to) = (job.scope, job.asker.clone(), job.to.clone());
        let event = ServerMsg::Plan {
            job_id: job_id.into(),
            scope,
            asker: asker.clone(),
            runner: shown_runner(job),
            to: to.clone(),
            items,
        };
        if scope == Scope::Room {
            self.fanout(&event, None);
        } else {
            self.send_person(&asker, &event);
            if let Some(to) = to {
                self.send_person(&to, &event);
            }
        }
    }

    fn start_independent(
        &mut self,
        name: &str,
        who: &str,
        text: String,
        runner: String,
        to: Option<String>,
        chat: bool,
    ) {
        let text = text.trim().to_string();
        let runner = runner.trim();
        let error = if text.is_empty() {
            Some("任务或对话不能为空")
        } else if to.as_ref().is_some_and(|to| to != runner || to == who) {
            Some("私信只能交给当前对方")
        } else if self.runner_host(runner).is_none() {
            Some("执行者不在线")
        } else {
            None
        };
        if let Some(message) = error {
            self.send_to(
                name,
                &ServerMsg::Err {
                    message: message.into(),
                },
            );
            return;
        }
        let mut flags = AskFlags::task(None);
        flags.task = !chat;
        flags.managed = !chat;
        flags.chat = chat;
        flags.loop_on = !chat;
        flags.edit = crate::protocol::is_rumi(runner) && self.editors.contains(who) && !chat;
        let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
        let line = ServerMsg::Msg {
            id: nid(),
            scope,
            from: who.into(),
            to: to.clone(),
            text: format!("@{runner} {text}"),
            ts: now_ms(),
        };
        if let ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } = &line
        {
            let hist = Hist::Msg {
                id: id.clone(),
                scope: *scope,
                from: from.clone(),
                to: to.clone(),
                text: text.clone(),
                ts: *ts,
            };
            if *scope == Scope::Room {
                self.push_room(hist);
                self.fanout(&line, None);
            } else if let Some(peer) = to {
                self.push_dm(who, peer, hist);
                self.send_person(who, &line);
                self.send_person(peer, &line);
            }
        }
        self.assign(runner, scope, who, to, text, flags);
    }

    fn control_task(
        &mut self,
        who: &str,
        id: &str,
        action: crate::protocol::TaskAction,
    ) -> Result<(), String> {
        use crate::protocol::TaskAction;
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = crate::jobs::task_list(&rows, who);
        let task = tasks
            .iter()
            .find(|task| task.id == id)
            .ok_or("任务不存在或不可见")?;
        if task.from != who {
            return Err("只能管理自己发起的任务".into());
        }
        match action {
            TaskAction::Stop => {
                let job = self
                    .jobs
                    .get_mut(&task.job_id)
                    .ok_or("任务已停止或已结束")?;
                if job.life == Life::Inflight {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_to(&host, &ServerMsg::Cancel { job_id });
                } else {
                    let job = self.jobs.remove(&task.job_id).unwrap();
                    self.emit_terminal(&job, Phase::Error, STOPPED.into());
                    self.promote(&job.runner);
                }
            }
            TaskAction::Resume => {
                if self
                    .jobs
                    .values()
                    .any(|job| job.id == task.job_id || job.parent == task.job_id)
                {
                    return Err("任务已经在执行或排队".into());
                }
                if !matches!(
                    task.status.as_str(),
                    "blocked" | "error" | "done" | "inflight" | "queued"
                ) {
                    return Err("只能继续未验收的已停止任务".into());
                }
                let origin = crate::jobs::root(&rows, &task.job_id).ok_or("任务链不完整")?;
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = task.job_id.clone();
                flags.iter = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .map_or(1, |row| row.iter.saturating_add(1));
                flags.goal = Some(origin.task.clone());
                flags.edit = crate::protocol::is_rumi(&task.runner) && self.editors.contains(who);
                let text = format!(
                    "继续这项任务，先检查已完成的工作，不要盲目重复操作。\n目标：{}\n上次结果：{}",
                    origin.task, task.result
                );
                if self
                    .assign(
                        &task.runner,
                        task.scope,
                        who,
                        task.peer.clone(),
                        text,
                        flags,
                    )
                    .is_none()
                {
                    return Err("执行者不在线，任务未恢复".into());
                }
            }
        }
        Ok(())
    }

    fn resume_context(
        &self,
        asker: &str,
        runner: &str,
        text: String,
        flags: &mut AskFlags,
    ) -> String {
        let Some(pending) = crate::jobs::pending_tasks(&self.data, Some(asker))
            .into_iter()
            .find(|row| row.runner == runner)
        else {
            return text;
        };
        flags.parent = pending.id.clone();
        flags.task = true;
        flags.managed = pending.kind == "managed_task";
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(origin) = crate::jobs::root(&rows, &pending.id) {
            flags.goal = Some(format!(
                "{}\n\n来自 {asker} 的条件更新（不替代原验收标准）：\n{text}",
                origin.task,
            ));
        }
        crate::job_loop::resume_task(&pending, &text)
    }

    fn link_task(&self, job: &mut Job, id: &str) -> Result<(), String> {
        if job.scope != Scope::Room {
            return Err("私信不能关联房间任务".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let owner = crate::jobs::root(&rows, &job.id).ok_or("当前任务链无法读取")?;
        let target = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("关联任务不存在")?;
        let origin = crate::jobs::root(&rows, id).ok_or("关联任务链无效")?;
        if target.scope != "room"
            || origin.from != owner.from
            || !matches!(target.kind.as_str(), "task" | "review" | "managed_task")
            || matches!(target.phase.as_str(), "cleared")
            || matches!(target.result.as_str(), STOPPED | "断线取消")
        {
            return Err("不能关联其他提出人、私信或已清空/停止的任务".into());
        }
        let mut cursor = target;
        loop {
            if cursor.phase == "cleared" {
                return Err("不能关联已清空的任务链".into());
            }
            if cursor.id == job.id {
                return Err("任务关联不能形成环".into());
            }
            if cursor.parent.is_empty() {
                break;
            }
            cursor = rows
                .iter()
                .find(|row| row.id == cursor.parent)
                .ok_or("关联任务链无效")?;
        }
        job.parent = id.to_string();
        job.task = true;
        job.managed |= origin.kind == "managed_task" || target.kind == "managed_task";
        if owner.id != origin.id {
            job.goal = format!(
                "{}\n\n本次请求（不替代原验收标准）：\n{}",
                origin.task, job.goal,
            );
        }
        Ok(())
    }

    fn queue_review(&mut self, job: &Job, phase: Phase, result: &str) {
        if job.scope != Scope::Room || job.rumi || !job.task || self.reviews.contains_key(&job.id) {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let Some(origin) = crate::jobs::root(&rows, &job.id) else {
            self.review_error(&job.asker, "找不到原任务，结果未自动回传");
            return;
        };
        let asker = origin.from.clone();
        self.reviews.insert(
            job.id.clone(),
            ReviewEvent {
                asker: asker.clone(),
                runner: shown_runner(job),
                goal: job.goal.clone(),
                result: result.to_string(),
                phase: crate::jobs::phase_name(phase).into(),
                review_id: String::new(),
            },
        );
        if let Err(error) = self.try_save() {
            self.review_error(&asker, &format!("回传事件保存失败：{error}"));
            return;
        }
        self.deliver_reviews();
    }

    fn review_error(&mut self, asker: &str, message: &str) {
        crate::log_err(&self.data, message);
        self.send_person(
            asker,
            &ServerMsg::Err {
                message: message.to_string(),
            },
        );
    }

    fn ack_review(&mut self, job: &Job) {
        if !self
            .reviews
            .get(&job.review_of)
            .is_some_and(|event| event.review_id == job.id)
        {
            return;
        }
        let event = self.reviews.remove(&job.review_of).unwrap();
        if let Err(error) = self.try_save() {
            let asker = event.asker.clone();
            self.reviews.insert(job.review_of.clone(), event);
            self.review_error(&asker, &format!("回传确认保存失败：{error}"));
        }
    }

    fn deliver_reviews(&mut self) {
        if self.reviews.is_empty() || self.runner_host(RUMI).is_none() {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for (source, event) in self.reviews.clone() {
            if self.jobs.contains_key(&event.review_id) {
                continue;
            }
            if rows.iter().any(|row| {
                row.id == event.review_id
                    && (matches!(row.phase.as_str(), "accepted" | "blocked" | "cleared")
                        || (row.phase == "handoff"
                            && rows.iter().any(|child| child.parent == row.id))
                        || row.result == STOPPED)
            }) {
                self.reviews.remove(&source);
                self.save();
                continue;
            }
            if !event.review_id.is_empty() {
                crate::jobs::persist_meta(
                    &self.data,
                    &event.review_id,
                    "",
                    "",
                    "error",
                    "",
                    "断线取消",
                    now_ms(),
                    "",
                    0,
                    "",
                    "",
                );
            }
            let text = serde_json::json!({
                "event": "task_result", "source_id": source, "from": event.asker,
                "runner": event.runner, "goal": event.goal, "status": event.phase,
                "result": event.result,
            })
            .to_string();
            let mut flags = AskFlags::task(None);
            flags.parent = source.clone();
            flags.task = true;
            flags.managed = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: Some(source.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.edit = self.editors.contains(&event.asker);
            flags.review_of = source;
            flags.goal = Some(event.goal);
            self.assign(RUMI, Scope::Room, &event.asker, None, text, flags);
        }
    }

    fn note(&mut self, text: &str) {
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.to_string(),
            ts,
        });
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts,
            },
            None,
        );
    }

    fn assign(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        mut flags: AskFlags,
    ) -> Option<String> {
        let editor;
        let runner = if crate::protocol::is_rumi(runner) {
            let Some(name) = self.runner_host(RUMI) else {
                self.send_to(
                    asker,
                    &ServerMsg::Err {
                        message: "rumi 的工作空间或 agent 描述不在线".into(),
                    },
                );
                return None;
            };
            editor = name;
            flags.rumi = true;
            &editor
        } else {
            runner
        };
        let Some(host) = self.runner_host(runner) else {
            return None;
        };
        let launch_now = if flags.chat {
            !self
                .jobs
                .values()
                .any(|job| job.runner == runner && job.chat && job.life == Life::Inflight)
        } else if flags.managed {
            self.open_slots(runner) == (0, 0)
        } else {
            self.can_launch(runner, flags.rumi)
        };
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let continue_parent = flags.continue_of.clone();
        let continue_watch = flags.watch.clone();
        let rumi_flag = flags.rumi;
        let review_of = flags.review_of.clone();
        self.jobs.insert(
            job_id.clone(),
            Job {
                submission_id: flags.submission_id,
                id: job_id.clone(),
                scope,
                asker: asker.to_string(),
                runner: runner.to_string(),
                host,
                to,
                goal: flags.goal.unwrap_or_else(|| text.clone()),
                text,
                images: flags.images,
                answer: String::new(),
                status: String::new(),
                life: if launch_now {
                    Life::Inflight
                } else {
                    Life::Queued
                },
                seq,
                edit: flags.edit,
                rumi: flags.rumi,
                watch: flags.watch,
                relay_path: flags.relay_path,
                loop_on: flags.loop_on,
                loop_max: crate::job_loop::clamp_max(flags.loop_max),
                parent: flags.parent,
                iter: flags.iter.max(1),
                task: flags.task,
                review_of: flags.review_of,
                chat: flags.chat,
                isolated_stop: false,
                managed: flags.managed,
            },
        );
        if let Some(event) = self.reviews.get_mut(&review_of) {
            let previous = event.review_id.clone();
            event.review_id = job_id.clone();
            if let Err(error) = self.try_save() {
                self.jobs.remove(&job_id);
                self.reviews.get_mut(&review_of).unwrap().review_id = previous;
                self.review_error(asker, &format!("回传投递保存失败：{error}"));
                return None;
            }
        }
        self.remember_job(&job_id, if launch_now { "inflight" } else { "queued" }, "");
        if let Some(parent) = continue_parent {
            if let Some(watch) = continue_watch {
                let (scope, asker, runner_name, to) = {
                    let job = self.jobs.get(&job_id).unwrap();
                    (
                        job.scope,
                        job.asker.clone(),
                        shown_runner(job),
                        job.to.clone(),
                    )
                };
                self.send_to(
                    &watch,
                    &ServerMsg::Prog {
                        job_id: parent,
                        scope,
                        asker,
                        runner: runner_name,
                        to,
                        phase: Phase::Continue,
                        text: job_id.clone(),
                        ts: now_ms(),
                    },
                );
            }
        }
        if rumi_flag && !launch_now && self.open_slots(runner).0 >= 2 {
            self.note(&format!("{asker}，两段都在跑，这句先排队。"));
        }
        if launch_now {
            self.launch(&job_id);
        }
        Some(job_id)
    }

    /// rumi inflight, other inflight.
    fn open_slots(&self, runner: &str) -> (usize, usize) {
        let mut rumi = 0;
        let mut other = 0;
        for job in self.jobs.values() {
            if job.runner != runner || job.life != Life::Inflight || job.chat {
                continue;
            }
            if job.rumi {
                rumi += 1;
            } else {
                other += 1;
            }
        }
        (rumi, other)
    }

    fn can_launch(&self, runner: &str, rumi: bool) -> bool {
        if self.runner_host(runner).is_none() {
            return false;
        }
        let (rumi_n, other_n) = self.open_slots(runner);
        if rumi {
            other_n == 0 && rumi_n < 2
        } else {
            rumi_n + other_n == 0
        }
    }

    fn launch(&mut self, id: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let queued = job.life == Life::Queued;
        let host = job_host(job).to_string();
        if !self.clients.contains_key(&host) {
            return;
        }
        let runner = job.runner.clone();
        let voice = if job.chat {
            shown_runner(job)
        } else if host == runner || job.rumi {
            String::new()
        } else {
            runner.clone()
        };
        let scope = job.scope;
        let asker = job.asker.clone();
        let to = job.to.clone();
        let text = job.text.clone();
        let images = job.images.clone();
        let edit = job.edit;
        let rumi = job.rumi;
        let review = !job.review_of.is_empty();
        let chat = job.chat;
        let task = job.managed;
        let mut transcript = self.transcript(scope, &asker, &runner);
        if scope == Scope::Room {
            let rows = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let owner = crate::jobs::root(&rows, id)
                .map(|row| row.from.as_str())
                .unwrap_or(&asker);
            let agents: Vec<_> = self
                .backend_rows()
                .into_iter()
                .map(|backend| {
                    let duty = if backend.name == RUMI {
                        None
                    } else {
                        crate::backends::duty(&self.data, &backend.name)
                            .map(|body| crate::prompt::clip_head(&body, 600))
                    };
                    let live: Vec<_> = self.jobs.values().filter(|running| {
                        running.id != id && running.scope == Scope::Room
                            && shown_runner(running) == backend.name
                    }).collect();
                    let execution = if live.iter().any(|running| running.status.contains("tool-wait")) {
                        "tool-wait"
                    } else if live.iter().any(|running| running.life == Life::Inflight) {
                        "inflight"
                    } else if !live.is_empty() { "queued" } else { "idle" };
                    let progress: Vec<_> = live.iter().map(|running| serde_json::json!({
                        "id":running.id, "status":running.status, "task":crate::prompt::clip_head(&running.text, 160)
                    })).collect();
                    serde_json::json!({"name": backend.name, "state": backend.state,
                        "execution":execution, "progress":progress, "duty": duty})
                })
                .collect();
            let mut tasks = crate::jobs::room_tasks(&rows, owner, Some(&job.parent));
            tasks.retain(|task| task["id"] != id);
            for running in self.jobs.values().filter(|running| {
                running.id != id && running.scope == Scope::Room && !running.chat
            }) {
                let status = if running.status.contains("tool-wait") { "tool-wait" }
                    else if running.life == Life::Inflight { "inflight" } else { "queued" };
                if let Some(task) = tasks.iter_mut().find(|task| task["id"] == running.id) {
                    task["status"] = serde_json::json!(status);
                    task["progress"] = serde_json::json!(running.status);
                } else {
                    tasks.push(serde_json::json!({"id":running.id, "from":running.asker,
                        "runner":shown_runner(running), "status":status, "progress":running.status,
                        "goal":crate::prompt::clip_head(&running.goal, 160), "detail":false}));
                }
            }
            transcript.push(Line {
                from: crate::prompt::TASK_FROM.into(),
                text: serde_json::json!({
                    "request_id": id, "from": owner,
                    "related_task": job.parent, "goal": job.goal,
                    "tasks": tasks, "agents": agents,
                })
                .to_string(),
            });
        }
        if let Some(job) = self.jobs.get_mut(id) {
            job.life = Life::Inflight;
        }
        if queued {
            self.remember_job(id, "inflight", "");
        }
        let prior = if rumi && !review && !task && !chat {
            self.peer_progress(id, &runner)
        } else {
            String::new()
        };
        let duty = if rumi {
            crate::backends::duty(&self.data, RUMI).unwrap_or_default()
        } else if voice.is_empty() {
            String::new()
        } else {
            crate::backends::duty(&self.data, &voice).unwrap_or_default()
        };
        if !prior.is_empty() {
            self.note(&format!("{asker}，前一段走到：{prior}。"));
        }
        let job = self.jobs.get(id).unwrap();
        let opening = ServerMsg::Prog {
            job_id: id.to_string(),
            scope,
            asker: asker.clone(),
            runner: shown_runner(job),
            to: to.clone(),
            phase: Phase::Thinking,
            text: format!("当前：准备处理 {}", crate::copilot::one_line(&text)),
            ts: now_ms(),
        };
        let watch = job.watch.clone();
        self.relay_prog(&opening, watch.as_deref());
        self.send_to(
            &host,
            &ServerMsg::Job {
                job_id: id.to_string(),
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
            },
        );
    }

    fn peer_progress(&self, id: &str, runner: &str) -> String {
        self.jobs
            .values()
            .filter(|j| j.id != id && j.runner == runner && j.rumi && j.life == Life::Inflight)
            .min_by_key(|j| j.seq)
            .map(progress_line)
            .unwrap_or_default()
    }

    fn promote(&mut self, runner: &str) {
        let chat = self
            .jobs
            .values()
            .filter(|job| job.runner == runner && job.chat && job.life == Life::Queued)
            .min_by_key(|job| job.seq)
            .map(|job| job.id.clone());
        if !self
            .jobs
            .values()
            .any(|job| job.runner == runner && job.chat && job.life == Life::Inflight)
        {
            if let Some(id) = chat {
                self.launch(&id);
            }
        }
        let next = self
            .jobs
            .iter()
            .filter(|(_, j)| j.runner == runner && !j.chat && j.life == Life::Queued)
            .min_by_key(|(_, j)| j.seq)
            .map(|(id, j)| (id.clone(), j.rumi, j.managed));
        let Some((id, rumi, task)) = next else {
            return;
        };
        if if task {
            self.open_slots(runner) == (0, 0)
        } else {
            self.can_launch(runner, rumi)
        } {
            self.launch(&id);
        }
    }

    fn emit_terminal(&mut self, job: &Job, phase: Phase, text: String) {
        self.archive(job, crate::jobs::phase_name(phase), &text);
        if !job.review_of.is_empty() && text.is_empty() {
            return;
        }
        let watch = job.watch.clone();
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text,
                ts: now_ms(),
            },
            watch.as_deref(),
        );
    }

    /// `/stop` 和普通终态分开。停不进闭环。
    fn finish_inflight(&mut self, host: &str, job_id: &str, phase: Phase, mut text: String) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        if phase == Phase::Done && text.is_empty() {
            text = job.answer.clone();
        }
        let stop = phase == Phase::Error && text == STOPPED;
        let Some(job) = self.jobs.remove(job_id) else {
            return;
        };
        let runner = job.runner.clone();
        if stop && !job.chat {
            self.emit_terminal(&job, phase, text);
            self.ack_review(&job);
            // 还有一段 rumi 在跑时，不要把排队的也清掉。/stop 会把两段都停掉，最后一段再清。
            if !job.isolated_stop && self.open_slots(&runner).0 == 0 {
                self.drop_queued(&runner);
            }
            self.promote(&runner);
            return;
        }
        self.settle(job, phase, text);
    }

    fn settle(&mut self, mut job: Job, phase: Phase, full: String) {
        if job.chat {
            self.emit_terminal(&job, phase, crate::job_loop::public_text(&full));
            self.promote(&job.runner);
            return;
        }
        if phase == Phase::Error && full.starts_with(crate::copilot::STARTUP_FAILED) {
            self.emit_terminal(&job, phase, full.clone());
            self.queue_review(&job, phase, &full);
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        let mut relation_error = None;
        if let Ok(id) = crate::job_loop::task_id(&full) {
            if !id.is_empty() && id != job.parent {
                if let Err(error) = self.link_task(&mut job, &id) {
                    relation_error = Some(error);
                }
            }
        }
        let marked = crate::job_loop::has_marker(&full);
        let verdict = relation_error
            .map(|reason| crate::job_loop::Verdict::Blocked { reason })
            .unwrap_or_else(|| {
                crate::job_loop::review(&crate::job_loop::Input {
                    failed: phase == Phase::Error,
                    text: &full,
                    loop_on: job.loop_on,
                    iter: job.iter,
                    max: job.loop_max,
                    review: !job.review_of.is_empty(),
                })
            });
        let runner = job.runner.clone();
        job.task |= crate::job_loop::is_task(&full)
            || matches!(
                verdict,
                crate::job_loop::Verdict::Continue { .. }
                    | crate::job_loop::Verdict::Handoff { .. }
                    | crate::job_loop::Verdict::Blocked { .. }
            );
        match verdict {
            crate::job_loop::Verdict::Pass => {
                let shown = terminal_line(&job, &full, "已完成");
                self.emit_terminal(&job, phase, shown);
                let relayed = phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::job_loop::Verdict::Accept => {
                let shown = terminal_line(&job, &full, "已验收");
                self.emit_terminal(&job, phase, shown.clone());
                if job.loop_on || job.task {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, &shown);
                }
                let relayed = !marked
                    && phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
            }
            crate::job_loop::Verdict::Continue { task, checkpoint } => {
                let shown = room_line(&full, &task);
                self.emit_terminal(&job, phase, shown);
                self.spawn_continue(&job, &task, &full, &checkpoint);
            }
            crate::job_loop::Verdict::Handoff { to, task } => {
                let shown = room_line(&full, &task);
                self.emit_terminal(&job, phase, shown);
                self.handoff(&job, &to, &task, &full);
                self.ack_review(&job);
            }
            crate::job_loop::Verdict::Blocked { reason } => {
                let duplicate = !job.review_of.is_empty()
                    && crate::jobs::query(&self.data, &crate::jobs::JobQuery {
                        id: Some(job.review_of.clone()), limit: 1,
                    }).iter().any(|row| row.phase == "blocked" && row.result.trim() == reason.trim());
                if duplicate {
                    self.archive(&job, "blocked", &reason);
                    self.ack_review(&job);
                    self.promote(&runner);
                    return;
                }
                let shown = room_line(&full, &reason);
                self.emit_terminal(&job, phase, shown);
                self.mark_blocked(&job, &reason);
                self.queue_review(&job, Phase::Blocked, &full);
                self.ack_review(&job);
            }
            crate::job_loop::Verdict::Error { reason } => {
                self.emit_terminal(&job, Phase::Error, reason);
                self.ack_review(&job);
            }
        }
        self.promote(&runner);
    }

    fn spawn_continue(
        &mut self,
        job: &Job,
        task: &str,
        full: &str,
        checkpoint: &crate::job_loop::Checkpoint,
    ) {
        if self.runner_host(&job.runner).is_none() {
            self.mark_blocked(job, "执行者不在，没法继续");
            self.queue_review(job, Phase::Blocked, "执行者不在，没法继续");
            self.ack_review(job);
            return;
        }
        self.archive(job, "continue", "");
        let next = crate::job_loop::continuation_task(
            &job.goal,
            task,
            full,
            checkpoint,
            job.iter.saturating_add(1),
        );
        let mut flags = AskFlags::task(job.watch.clone());
        flags.edit = job.edit;
        flags.rumi = job.rumi;
        flags.relay_path = job.relay_path.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.parent = job.id.clone();
        flags.submission_id = job.submission_id.clone();
        flags.iter = job.iter.saturating_add(1);
        flags.task = job.task;
        flags.managed = job.managed;
        flags.review_of = job.review_of.clone();
        flags.continue_of = Some(job.id.clone());
        flags.goal = Some(job.goal.clone());
        self.assign(
            &job.runner,
            job.scope,
            &job.asker,
            job.to.clone(),
            next,
            flags,
        );
    }

    fn handoff(&mut self, job: &Job, to: &str, task: &str, full: &str) {
        let Some(target) = canon_agent(to) else {
            self.mark_blocked(job, "交接目标无效");
            self.queue_review(job, Phase::Blocked, "交接目标无效");
            return;
        };
        let sender = shown_runner(job);
        if target == RUMI && !job.rumi && job.scope == Scope::Room {
            self.archive(job, "handoff", task);
            self.queue_review(job, Phase::Handoff, full);
            return;
        }
        if target == sender || job.relay_path.iter().any(|name| name == &target) {
            self.mark_blocked(job, "同一链路不重复调用 agent");
            self.queue_review(job, Phase::Blocked, "同一链路不重复调用 agent");
            return;
        }
        if self.runner_host(&target).is_none() {
            let why = crate::backends::offline_reason(&target, self.counts(&target));
            self.mark_blocked(job, &why);
            self.queue_review(job, Phase::Blocked, &why);
            return;
        }
        self.archive(job, "handoff", &format!("{target} {task}"));
        self.tell(job, Phase::Handoff, &format!("交给 {target}"));
        let mut path = job.relay_path.clone();
        path.push(sender.clone());
        self.note(&dispatch_notice(&sender, task));
        let mut flags = AskFlags::task(None);
        flags.relay_path = path;
        flags.parent = job.id.clone();
        flags.loop_on = true;
        flags.submission_id = job.submission_id.clone();
        flags.iter = job.iter.saturating_add(1);
        flags.loop_max = job.loop_max;
        flags.task = job.task;
        flags.managed = job.managed;
        flags.goal = Some(job.goal.clone());
        self.assign(&target, Scope::Room, &sender, None, task.to_string(), flags);
    }

    fn mark_blocked(&mut self, job: &Job, reason: &str) {
        if crate::job_loop::technical_obstacle(reason) {
            self.archive(job, "error", reason);
            self.note(&format!("{} 技术错误：{reason}；未验收，需换路", shown_runner(job)));
            self.tell(job, Phase::Error, reason);
            return;
        }
        self.archive(job, "blocked", reason);
        self.note(&format!("{} 卡住了：{reason}", shown_runner(job)));
        self.tell(job, Phase::Blocked, reason);
    }

    /// 只打给静默派发方。房间正文仍是 Done / Error 那一行。
    fn tell(&mut self, job: &Job, phase: Phase, text: &str) {
        let Some(watch) = job.watch.as_deref() else {
            return;
        };
        self.send_to(
            watch,
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: text.to_string(),
                ts: now_ms(),
            },
        );
    }

    fn relay_answer(&mut self, job: &Job, text: &str) -> bool {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return false;
        };
        let mut names = self.agents();
        names.extend(["rumi".to_string(), "copilot".to_string()]);
        names.extend(self.mounts.keys().cloned());
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        names.dedup();
        let separator = |c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c);
        let Some((target, body)) = names.iter().find_map(|name| {
            let rest = address.strip_prefix(name.as_str())?;
            if !rest.is_empty() && !rest.starts_with(separator) {
                return None;
            }
            let target = if crate::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            };
            Some((target.to_string(), rest.trim_start_matches(separator)))
        }) else {
            return false;
        };
        let sender = shown_runner(job);
        if body.is_empty() || target == sender {
            return false;
        }
        if target == RUMI && !job.rumi && job.task {
            self.queue_review(job, Phase::Done, text);
            return true;
        }
        if job.relay_path.contains(&target) {
            self.note(&format!(
                "{sender} → {target} 未派发：同一链路不重复调用 agent。"
            ));
            return false;
        }
        if self.runner_host(&target).is_none() {
            self.note(&format!(
                "{sender} → {target} 未派发：{}",
                crate::backends::offline_reason(&target, self.counts(&target))
            ));
            return false;
        }
        let mut relay_path = job.relay_path.clone();
        relay_path.push(sender.clone());
        let mut flags = AskFlags::task(None);
        flags.relay_path = relay_path;
        flags.parent = job.id.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.task = job.task;
        flags.managed = job.managed;
        self.note(&dispatch_notice(&sender, body));
        self.assign(&target, Scope::Room, &sender, None, body.to_string(), flags)
            .is_some()
    }

    fn publish(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        let ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
        } = msg
        else {
            return;
        };
        let hist = Hist::Prog {
            job_id: job_id.clone(),
            scope: *scope,
            asker: asker.clone(),
            runner: runner.clone(),
            to: to.clone(),
            phase: *phase,
            text: text.clone(),
            ts: *ts,
        };
        if *scope == Scope::Room {
            self.push_room(hist);
        } else if let Some(other) = to.as_deref().or(Some(asker.as_str())) {
            self.push_dm(asker, other, hist);
        }
        self.relay_prog(msg, watch);
    }

    /// 清空当前这列。不写终态，避免清完又留下一行。不改 log/chat。
    fn clear(&mut self, name: &str, to: Option<String>) -> String {
        if let Some(peer) = to {
            let peer = peer.trim().to_string();
            if peer.is_empty() || peer == name || !valid_name(&peer) {
                self.send_to(
                    name,
                    &ServerMsg::Err {
                        message: "用法 /clear".into(),
                    },
                );
                return name.to_string();
            }
            self.dms.remove(&pair(name, &peer));
            self.clear_context(&pair(name, &peer));
            self.drop_cleared_jobs(Scope::Dm, name, &peer);
            self.save();
            self.fanout(
                &ServerMsg::Cleared {
                    scope: Scope::Dm,
                    a: name.to_string(),
                    b: peer,
                },
                None,
            );
            return name.to_string();
        }
        self.route_epoch = self.route_epoch.wrapping_add(1);
        self.room.clear();
        let managed: HashSet<_> = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        )
        .into_iter()
        .filter(|row| row.kind == "managed_task")
        .map(|row| row.id)
        .collect();
        self.reviews.retain(|id, _| managed.contains(id));
        self.clear_context("");
        self.drop_cleared_jobs(Scope::Room, "", "");
        self.save();
        self.fanout(
            &ServerMsg::Cleared {
                scope: Scope::Room,
                a: String::new(),
                b: String::new(),
            },
            None,
        );
        name.to_string()
    }

    fn clear_context(&mut self, key: &str) {
        self.contexts.remove(key);
        self.compacting.retain(|_, pending| pending.key != key);
    }

    fn start_compact(&mut self, name: &str, to: Option<String>) -> Result<(), String> {
        if !self.seats.get(name).is_some_and(|seat| seat.agent) {
            return Err("这台没有模型执行能力，不能压缩".into());
        }
        let key = match to {
            Some(peer) => {
                let peer = peer.trim();
                if peer == name || !valid_name(peer) {
                    return Err("用法 /compact".into());
                }
                pair(name, peer)
            }
            None => String::new(),
        };
        if self.compacting.values().any(|pending| pending.key == key) {
            return Err("这列正在压缩".into());
        }
        let log = if key.is_empty() {
            Some(&self.room)
        } else {
            self.dms.get(&key)
        };
        let previous = self.contexts.get(&key).cloned().unwrap_or_default();
        let mut covered = HashSet::new();
        let mut lines = Vec::new();
        let mut ids = HashSet::new();
        for hist in log.into_iter().flatten() {
            let Some(id) = crate::compact::key(hist) else {
                continue;
            };
            if !previous.covered.contains(&id) {
                if let Some(line) = hist_line(hist) {
                    lines.push(line);
                }
                if let Hist::Prog { job_id, .. } = hist {
                    ids.insert(job_id.clone());
                }
            }
            covered.insert(id);
        }
        if lines.is_empty() && ids.is_empty() && previous.summary.is_empty() {
            return Err("这列没有需要压缩的上下文".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let scope = if key.is_empty() { "room" } else { "dm" };
        let by_id: HashMap<_, _> = rows
            .iter()
            .filter(|row| row.scope == scope)
            .map(|row| (row.id.as_str(), row))
            .collect();
        for id in ids.clone() {
            let mut cursor = id.as_str();
            let mut seen = HashSet::new();
            while let Some(row) = by_id.get(cursor) {
                if row.parent.is_empty() || !seen.insert(cursor) {
                    break;
                }
                if !by_id.contains_key(row.parent.as_str()) {
                    break;
                }
                ids.insert(row.parent.clone());
                cursor = &row.parent;
            }
        }
        let tasks: Vec<_> = rows
            .into_iter()
            .filter(|row| ids.contains(&row.id))
            .map(|row| {
                serde_json::json!({
                    "id": row.id, "parent": row.parent, "from": row.from,
                    "runner": row.runner, "task": row.task, "status": row.phase,
                    "result": row.result, "kind": row.kind,
                })
            })
            .collect();
        let prompt = crate::compact::prompt(&previous.summary, &lines, &serde_json::json!(tasks))?;
        let id = nid();
        // Register before delivery: a failed socket may synchronously drop its pending work.
        self.compacting.insert(
            id.clone(),
            CompactPending {
                owner: name.to_string(),
                key,
                covered,
            },
        );
        self.send_to(name, &ServerMsg::Compact { id, prompt });
        Ok(())
    }

    fn finish_compact(
        &mut self,
        name: &str,
        id: &str,
        summary: String,
        error: String,
    ) -> Result<(), String> {
        let Some(pending) = self.compacting.get(id) else {
            return Err("压缩请求已失效，旧上下文未改".into());
        };
        if pending.owner != name {
            return Err("不能提交别人的压缩结果".into());
        }
        let pending = self.compacting.remove(id).unwrap();
        if !error.is_empty() {
            return Err(format!("压缩失败，旧上下文未改：{error}"));
        }
        let chars = summary.chars().count();
        let previous = self.contexts.insert(
            pending.key.clone(),
            crate::compact::Context {
                summary,
                covered: pending.covered,
            },
        );
        if let Err(e) = self.try_save() {
            match previous {
                Some(context) => {
                    self.contexts.insert(pending.key, context);
                }
                None => {
                    self.contexts.remove(&pending.key);
                }
            }
            return Err(format!("压缩保存失败，旧上下文未改：{e}"));
        }
        self.send_to(name, &ServerMsg::Compacted { chars });
        Ok(())
    }

    fn drop_cleared_jobs(&mut self, scope: Scope, a: &str, b: &str) {
        if scope == Scope::Room {
            for pending in crate::jobs::pending_tasks(&self.data, None) {
                if pending.kind != "managed_task" {
                    crate::jobs::persist_meta(
                        &self.data,
                        &pending.id,
                        "",
                        "",
                        "cleared",
                        "",
                        "",
                        now_ms(),
                        "",
                        0,
                        "",
                        "",
                    );
                }
            }
        }
        let ids: Vec<(String, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| !job.managed && job_matches_clear(job, scope, a, b))
            .map(|(id, job)| (id.clone(), job.runner.clone()))
            .collect();
        let mut runners = Vec::new();
        for (id, runner) in ids {
            self.remember_job(&id, "cleared", "");
            self.jobs.remove(&id);
            if !runners.contains(&runner) {
                runners.push(runner);
            }
        }
        for runner in runners {
            self.promote(&runner);
        }
        self.publish_tasks();
    }

    /// Jobs running on this socket only. Other devices of the same person keep theirs.
    fn cancel_host(&mut self, host: &str) {
        let mut ids: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.host == host)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, "断线取消".into());
        }
    }

    /// 断线：删掉这个 runner 的 inflight 和排队，并给房间/私信一个终态。不踢别人。
    fn cancel_runner(&mut self, name: &str) {
        let mut ids: Vec<(u64, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.runner == name)
            .map(|(id, job)| (job.seq, id.clone()))
            .collect();
        ids.sort_by_key(|(seq, _)| *seq);
        for (_, id) in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, "断线取消".into());
        }
    }

    fn drop_queued(&mut self, runner: &str) {
        let ids: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.runner == runner && j.life == Life::Queued)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.emit_terminal(&job, Phase::Error, STOPPED.into());
        }
    }

    fn save(&self) {
        if let Err(e) = self.try_save() {
            crate::log_err(&self.data, &format!("历史保存失败：{e}"));
        }
    }

    fn try_save(&self) -> std::io::Result<()> {
        let dms: Vec<DmLog> = self
            .dms
            .iter()
            .filter_map(|(key, log)| {
                if log.is_empty() {
                    return None;
                }
                let mut parts = key.split('\0');
                Some(DmLog {
                    a: parts.next()?.to_string(),
                    b: parts.next()?.to_string(),
                    log: log.clone(),
                })
            })
            .collect();
        let disk = Disk {
            room: self.room.clone(),
            dms,
            contexts: self.contexts.clone(),
            reviews: self.reviews.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&disk).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(&self.data)?;
        let tmp = self.data.join("hist.json.tmp");
        let path = self.data.join("hist.json");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)
    }

    /// Last 8 settled lines. Live status and mid-flight notes are not fed back.
    fn transcript(&self, scope: Scope, asker: &str, runner: &str) -> Vec<Line> {
        let key = if scope == Scope::Room {
            String::new()
        } else {
            pair(asker, runner)
        };
        let context = self.contexts.get(&key);
        let empty = VecDeque::new();
        let log: &VecDeque<Hist> = if scope == Scope::Room {
            &self.room
        } else {
            self.dms.get(&pair(asker, runner)).unwrap_or(&empty)
        };
        let recent = log
            .iter()
            .rev()
            .filter(|hist| {
                !context.is_some_and(|context| {
                    crate::compact::key(hist).is_some_and(|key| context.covered.contains(&key))
                })
            })
            .filter_map(hist_line)
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev();
        context
            .map(|context| Line {
                from: crate::compact::FROM.into(),
                text: context.summary.clone(),
            })
            .into_iter()
            .chain(recent)
            .collect()
    }
}

fn job_matches_clear(job: &Job, scope: Scope, a: &str, b: &str) -> bool {
    if job.scope != scope {
        return false;
    }
    if scope == Scope::Room {
        return true;
    }
    let to = job.to.as_deref().unwrap_or("");
    (job.asker == a && to == b) || (job.asker == b && to == a)
}

fn pair(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}\0{b}")
    } else {
        format!("{b}\0{a}")
    }
}

fn progress_line(job: &Job) -> String {
    let step = if !job.status.trim().is_empty() {
        clip_chars(job.status.trim(), 24)
    } else if !job.answer.trim().is_empty() {
        clip_chars(job.answer.trim(), 24)
    } else {
        "刚开始".into()
    };
    let what = clip_chars(job.text.trim(), 12);
    if what.is_empty() {
        step
    } else {
        format!("「{what}」{step}")
    }
}

fn clip_chars(s: &str, n: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= n {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn room_line(full: &str, fallback: &str) -> String {
    let public = crate::job_loop::public_text(full);
    if public.is_empty() {
        fallback.to_string()
    } else {
        public
    }
}

fn terminal_line(job: &Job, full: &str, fallback: &str) -> String {
    if job.review_of.is_empty() {
        room_line(full, fallback)
    } else {
        crate::job_loop::public_text(full)
    }
}

fn canon_agent(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if crate::protocol::is_rumi(name) {
        return Some(RUMI.to_string());
    }
    valid_name(name).then(|| name.to_string())
}

fn shown_runner(job: &Job) -> String {
    if job.rumi {
        RUMI.to_string()
    } else {
        job.runner.clone()
    }
}

fn job_host(job: &Job) -> &str {
    if job.host.is_empty() {
        job.runner.as_str()
    } else {
        job.host.as_str()
    }
}

fn load_mounts(dir: &Path) -> HashMap<String, crate::backends::Mount> {
    crate::backends::load(dir)
}

fn save_mounts(dir: &Path, mounts: &HashMap<String, crate::backends::Mount>) {
    crate::backends::save(dir, mounts);
}

fn load_editors(dir: &Path) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(dir.join("editors.json")) else {
        return HashSet::new();
    };
    serde_json::from_str::<Vec<String>>(&text)
        .unwrap_or_default()
        .into_iter()
        .filter(|n| valid_name(n))
        .collect()
}

fn save_editors(dir: &Path, editors: &HashSet<String>) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut names: Vec<_> = editors.iter().cloned().collect();
    names.sort();
    let Ok(bytes) = serde_json::to_vec(&names) else {
        return;
    };
    let _ = std::fs::write(dir.join("editors.json"), bytes);
}

fn hist_ts(h: &Hist) -> u64 {
    match h {
        Hist::Sys { ts, .. } | Hist::Msg { ts, .. } | Hist::Prog { ts, .. } => *ts,
    }
}

fn trim(log: &mut VecDeque<Hist>) {
    while log.len() > HISTORY {
        log.pop_front();
    }
}

#[derive(Serialize, Deserialize)]
struct Disk {
    #[serde(default)]
    room: VecDeque<Hist>,
    #[serde(default)]
    dms: Vec<DmLog>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    contexts: HashMap<String, crate::compact::Context>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    reviews: HashMap<String, ReviewEvent>,
}

#[derive(Serialize, Deserialize)]
struct DmLog {
    a: String,
    b: String,
    #[serde(default)]
    log: VecDeque<Hist>,
}

type HistoryState = (
    VecDeque<Hist>,
    HashMap<String, VecDeque<Hist>>,
    HashMap<String, crate::compact::Context>,
    HashMap<String, ReviewEvent>,
);

fn load_disk(dir: &Path) -> HistoryState {
    let path = dir.join("hist.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (
            VecDeque::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
    };
    if text.trim().is_empty() {
        return (
            VecDeque::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
    }
    let disk: Disk = match serde_json::from_str(&text) {
        Ok(disk) => disk,
        Err(_) => {
            let _ = std::fs::rename(&path, dir.join("hist.json.bak"));
            return (
                VecDeque::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
            );
        }
    };
    let mut room = disk.room;
    room.retain(settled_hist);
    trim(&mut room);
    let mut dms = HashMap::new();
    for mut item in disk.dms {
        if item.a.is_empty() || item.b.is_empty() || item.a == item.b {
            continue;
        }
        item.log.retain(settled_hist);
        trim(&mut item.log);
        dms.entry(pair(&item.a, &item.b))
            .or_insert_with(VecDeque::new)
            .extend(item.log);
    }
    for log in dms.values_mut() {
        trim(log);
    }
    (room, dms, disk.contexts, disk.reviews)
}

fn settled_hist(h: &Hist) -> bool {
    !matches!(
        h,
        Hist::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        }
    )
}

fn hist_line(h: &Hist) -> Option<Line> {
    match h {
        Hist::Msg { from, text, .. } => Some(Line {
            from: from.clone(),
            text: text.clone(),
        }),
        Hist::Prog {
            runner,
            text,
            phase,
            ..
        } if *phase == Phase::Done => Some(Line {
            from: format!("{runner}·copilot"),
            text: text.clone(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::STOPPED;
    use crate::wire::{read_msg, write_msg};
    use std::path::PathBuf;
    use tokio::net::TcpStream;
    use tokio::time::{timeout, Duration};

    struct Conn {
        r: tokio::net::tcp::OwnedReadHalf,
        w: tokio::net::tcp::OwnedWriteHalf,
    }

    impl Conn {
        async fn join(addr: SocketAddr, name: &str) -> Self {
            Self::enter(addr, name, false, false).await
        }

        async fn edit(addr: SocketAddr, name: &str) -> Self {
            Self::enter(addr, name, true, true).await
        }

        async fn enter(addr: SocketAddr, name: &str, agent: bool, editor: bool) -> Self {
            let sock = TcpStream::connect(addr).await.unwrap();
            let _ = sock.set_nodelay(true);
            let (r, mut w) = sock.into_split();
            write_msg(
                &mut w,
                &ClientMsg::Join {
                    name: name.into(),
                    token: String::new(),
                    agent,
                    editor,
                    silent: false,
                    device: String::new(),
                    client_kind: ClientKind::Unknown,
                    session: String::new(),
                },
            )
            .await
            .unwrap();
            Self { r, w }
        }

        async fn enter_device(
            addr: SocketAddr,
            name: &str,
            agent: bool,
            device: &str,
            kind: ClientKind,
        ) -> Self {
            let sock = TcpStream::connect(addr).await.unwrap();
            let _ = sock.set_nodelay(true);
            let (r, mut w) = sock.into_split();
            write_msg(
                &mut w,
                &ClientMsg::Join {
                    name: name.into(),
                    token: String::new(),
                    agent,
                    editor: false,
                    silent: false,
                    device: device.into(),
                    client_kind: kind,
                    session: String::new(),
                },
            )
            .await
            .unwrap();
            Self { r, w }
        }

        async fn enter_session(
            addr: SocketAddr,
            name: &str,
            agent: bool,
            device: &str,
            session: &str,
        ) -> Self {
            let sock = TcpStream::connect(addr).await.unwrap();
            let _ = sock.set_nodelay(true);
            let (r, mut w) = sock.into_split();
            write_msg(
                &mut w,
                &ClientMsg::Join {
                    name: name.into(),
                    token: String::new(),
                    agent,
                    editor: false,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: session.into(),
                },
            )
            .await
            .unwrap();
            Self { r, w }
        }

        async fn send(&mut self, msg: &ClientMsg) {
            write_msg(&mut self.w, msg).await.unwrap();
        }

        async fn ghost(addr: SocketAddr) -> Self {
            let sock = TcpStream::connect(addr).await.unwrap();
            let _ = sock.set_nodelay(true);
            let (r, mut w) = sock.into_split();
            write_msg(
                &mut w,
                &ClientMsg::Join {
                    name: "send".into(),
                    token: String::new(),
                    agent: false,
                    editor: false,
                    silent: true,
                    device: "Pixel".into(),
                    client_kind: ClientKind::Phone,
                    session: String::new(),
                },
            )
            .await
            .unwrap();
            Self { r, w }
        }

        async fn recv(&mut self) -> ServerMsg {
            timeout(Duration::from_secs(2), read_msg(&mut self.r))
                .await
                .expect("timeout")
                .expect("read")
        }
    }

    async fn until<F>(conn: &mut Conn, mut pred: F) -> ServerMsg
    where
        F: FnMut(&ServerMsg) -> bool,
    {
        for _ in 0..12 {
            let msg = conn.recv().await;
            if pred(&msg) {
                return msg;
            }
        }
        panic!("missing expected frame");
    }

    fn write_duty(dir: &Path, name: &str, body: &str) {
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join(format!("{name}.md")), body).unwrap();
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-hist-{}-{}", std::process::id(), nid()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn task_state(transcript: &[Line]) -> serde_json::Value {
        serde_json::from_str(
            &transcript
                .iter()
                .find(|line| line.from == crate::prompt::TASK_FROM)
                .unwrap()
                .text,
        )
        .unwrap()
    }

    async fn result(conn: &mut Conn, id: &str, text: &str) {
        conn.send(&ClientMsg::Prog {
            job_id: id.into(),
            scope: Scope::Room,
            asker: "ignored".into(),
            to: None,
            phase: Phase::Done,
            text: text.into(),
        })
        .await;
    }

    #[tokio::test]
    async fn task_area_queues_work_but_not_chat_and_stops_only_one_task() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
        until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        alice.send(&ClientMsg::Tasks).await;
        until(
            &mut alice,
            |msg| matches!(msg, ServerMsg::Tasks { tasks } if tasks.is_empty()),
        )
        .await;
        alice
            .send(&ClientMsg::Task {
                text: "first".into(),
                runner: "worker".into(),
                to: None,
            })
            .await;
        let ServerMsg::Job {
            job_id: first,
            task,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(task);
        until(
            &mut alice,
            |msg| matches!(msg, ServerMsg::Tasks { tasks } if tasks.len() == 1),
        )
        .await;
        alice
            .send(&ClientMsg::Task {
                text: "second".into(),
                runner: "worker".into(),
                to: None,
            })
            .await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks } if tasks.len() == 2 && tasks.iter().any(|task| task.status == "queued"))).await;
        alice
            .send(&ClientMsg::Talk {
                text: "discuss without stopping".into(),
                runner: "worker".into(),
                to: None,
            })
            .await;
        let ServerMsg::Job {
            job_id: chat,
            chat: true,
            task: false,
            edit: false,
            ..
        } = until(&mut worker, |msg| {
            matches!(msg, ServerMsg::Job { chat: true, .. })
        })
        .await
        else {
            unreachable!()
        };
        result(&mut worker, &chat, "still working").await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Prog { job_id, phase: Phase::Done, .. } if job_id == &chat)).await;
        alice.send(&ClientMsg::Clear { to: None }).await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Cleared { .. })).await;
        alice.send(&ClientMsg::Tasks).await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks } if tasks.len() == 2 && tasks.iter().any(|task| task.job_id == first && task.status == "inflight"))).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        bob.send(&ClientMsg::TaskControl {
            id: first.clone(),
            action: crate::protocol::TaskAction::Stop,
        })
        .await;
        until(
            &mut bob,
            |msg| matches!(msg, ServerMsg::Err { message } if message.contains("只能管理")),
        )
        .await;
        alice
            .send(&ClientMsg::TaskControl {
                id: first.clone(),
                action: crate::protocol::TaskAction::Stop,
            })
            .await;
        until(
            &mut worker,
            |msg| matches!(msg, ServerMsg::Cancel { job_id } if job_id == &first),
        )
        .await;
        worker
            .send(&ClientMsg::Prog {
                job_id: first,
                scope: Scope::Room,
                asker: "ignored".into(),
                to: None,
                phase: Phase::Error,
                text: STOPPED.into(),
            })
            .await;
        let next = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await;
        assert!(
            matches!(next, ServerMsg::Job { text, task: true, chat: false, .. } if text == "second")
        );
        hub.shutdown().await;
        drop((alice, bob, worker));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_area_restores_interrupted_work_and_todos_without_replaying() {
        let data = scratch();
        crate::jobs::persist_meta(
            &data,
            "seed",
            "alice",
            "worker",
            "inflight",
            "original acceptance",
            "",
            1,
            "",
            1,
            "managed_task",
            "room",
        );
        let items = vec![crate::protocol::Todo {
            id: "check".into(),
            title: "inspect existing work".into(),
            status: crate::protocol::TodoStatus::InProgress,
        }];
        crate::jobs::save_plan(&data, "seed", &items).unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
        until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        alice.send(&ClientMsg::Tasks).await;
        let ServerMsg::Tasks { tasks } =
            until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "error");
        assert_eq!(tasks[0].todos, items);
        alice
            .send(&ClientMsg::TaskControl {
                id: "seed".into(),
                action: crate::protocol::TaskAction::Resume,
            })
            .await;
        let ServerMsg::Job {
            job_id,
            transcript,
            task: true,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(task_state(&transcript)["goal"], "original acceptance");
        assert_ne!(job_id, "seed");
        let ServerMsg::Tasks { tasks } = until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks } if tasks.iter().any(|task| task.job_id == job_id))).await else { unreachable!() };
        assert_eq!(tasks.len(), 1, "continuations are one durable task");
        assert_eq!(tasks[0].id, "seed");
        hub.shutdown().await;
        drop((alice, worker));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_area_private_tasks_and_plans_stay_private_and_require_the_host() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut bob = Conn::enter(hub.addr, "bob", true, false).await;
        until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut eve = Conn::join(hub.addr, "eve").await;
        until(&mut eve, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Task {
                text: "private goal".into(),
                runner: "bob".into(),
                to: Some("bob".into()),
            })
            .await;
        let ServerMsg::Job {
            job_id,
            scope: Scope::Dm,
            ..
        } = until(&mut bob, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let items = vec![crate::protocol::Todo {
            id: "private".into(),
            title: "private plan".into(),
            status: crate::protocol::TodoStatus::Pending,
        }];
        bob.send(&ClientMsg::Plan {
            job_id: job_id.clone(),
            items: items.clone(),
        })
        .await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Plan { scope: Scope::Dm, runner, items: plan, .. } if runner == "bob" && plan == &items)).await;
        for (person, peer) in [(&mut alice, "bob"), (&mut bob, "alice")] {
            person.send(&ClientMsg::Tasks).await;
            let ServerMsg::Tasks { tasks } =
                until(person, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
            else {
                unreachable!()
            };
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].peer.as_deref(), Some(peer));
            assert_eq!(tasks[0].todos, items);
        }
        eve.send(&ClientMsg::Plan {
            job_id: job_id.clone(),
            items: Vec::new(),
        })
        .await;
        until(&mut eve, |msg| matches!(msg, ServerMsg::Err { .. })).await;
        assert_eq!(crate::jobs::load_plan(&data, &job_id), items);
        eve.send(&ClientMsg::Tasks).await;
        loop {
            let msg = eve.recv().await;
            assert!(!matches!(
                msg,
                ServerMsg::Plan { .. }
                    | ServerMsg::Msg {
                        scope: Scope::Dm,
                        ..
                    }
                    | ServerMsg::Prog {
                        scope: Scope::Dm,
                        ..
                    }
            ));
            if let ServerMsg::Tasks { tasks } = msg {
                assert!(tasks.is_empty());
                break;
            }
        }
        assert!(load_disk(&data)
            .0
            .iter()
            .all(|hist| !matches!(hist, Hist::Msg { text, .. } if text.contains("private goal"))));
        hub.shutdown().await;
        drop((alice, bob, eve));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_result_returns_to_rumi_silently_and_can_dispatch_same_worker_again() {
        let data = scratch();
        write_duty(&data, RUMI, crate::prompt::DEFAULT_AGENT);
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "mac").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Say {
                text: "deliver and verify".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id: root, .. } =
            until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(!saw_job(&mut coder).await);
        result(&mut owner, &root, "delegate\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"implement\"}").await;
        let mut reviews = Vec::new();
        for round in 0..2 {
            let ServerMsg::Job {
                job_id: worker,
                rumi,
                review,
                edit,
                ..
            } = until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(!rumi && !review && !edit);
            if round == 0 {
                alice
                    .send(&ClientMsg::Say {
                        text: "怎么样了".into(),
                        ask: true,
                        runner: Some(RUMI.into()),
                        id: String::new(),
                    })
                    .await;
                let ServerMsg::Job {
                    job_id: status_id,
                    transcript,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                let state = task_state(&transcript);
                assert!(state["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|task| task["id"] == worker && task["status"] == "inflight"));
                result(
                    &mut owner,
                    &status_id,
                    "执行者仍在处理，尚未验收。\nRUMI_LOOP {\"decision\":\"done\"}",
                )
                .await;
                until(&mut owner, |m| {
                    matches!(m, ServerMsg::Prog { job_id, phase: Phase::Done, .. } if job_id == &status_id)
                })
                .await;
                let active = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(worker.clone()),
                        limit: 1,
                    },
                );
                assert_eq!(active[0].phase, "inflight");
                assert!(!saw_job(&mut coder).await);
                crate::archive::append_job_context(
                    &data,
                    now_ms(),
                    "followup",
                    "alice",
                    "coder",
                    "accepted",
                    "explain progress",
                    "explained",
                    &worker,
                    1,
                    "task",
                    "room",
                );
            }
            result(&mut coder, &worker, if round == 0 {
                "implemented\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}"
            } else {
                "verified\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"rumi-bot\",\"task\":\"review evidence\"}"
            }).await;
            let ServerMsg::Job {
                job_id: mut review_id,
                asker,
                text,
                prior,
                rumi,
                review,
                edit,
                transcript,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(rumi && review && !edit);
            assert_eq!(asker, "alice");
            assert!(prior.is_empty());
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["source_id"], worker);
            assert_eq!(event["goal"], "deliver and verify");
            assert_eq!(task_state(&transcript)["goal"], "deliver and verify");
            reviews.push(review_id.clone());
            if round == 0 {
                result(
                    &mut owner,
                    &review_id,
                    "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}",
                )
                .await;
                let ServerMsg::Job { job_id, review, .. } =
                    until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(review);
                review_id = job_id;
                result(&mut owner, &review_id, "needs verification\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"verify\"}").await;
            } else {
                owner
                    .send(&ClientMsg::Prog {
                        job_id: review_id.clone(),
                        scope: Scope::Room,
                        asker: "alice".into(),
                        to: None,
                        phase: Phase::Thinking,
                        text: "private review".into(),
                    })
                    .await;
                result(&mut owner, &review_id, "RUMI_LOOP {\"decision\":\"done\"}").await;
            }
        }
        owner
            .send(&ClientMsg::Say {
                text: "barrier".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        until(
            &mut owner,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
        )
        .await;
        let (room, _, _, events) = load_disk(&data);
        assert!(events.is_empty());
        assert!(!room.iter().any(
            |entry| matches!(entry, Hist::Prog { job_id, .. } if job_id == reviews.last().unwrap())
        ));
        assert!(!saw_job(&mut owner).await);

        for task in [false, true] {
            alice
                .send(&ClientMsg::Say {
                    text: "direct request".into(),
                    ask: true,
                    runner: Some("coder".into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job { job_id, asker, .. } =
                until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert_eq!(asker, "alice");
            assert!(!saw_job(&mut owner).await);
            result(
                &mut coder,
                &job_id,
                if task {
                    "done\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}"
                } else {
                    "answer\nRUMI_LOOP {\"decision\":\"done\"}"
                },
            )
            .await;
            if task {
                let ServerMsg::Job {
                    job_id: review_id,
                    review,
                    text,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(review);
                let event: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(event["source_id"], job_id);
                assert_eq!(event["goal"], "direct request");
                result(&mut owner, &review_id, "RUMI_LOOP {\"decision\":\"done\"}").await;
            } else {
                assert!(!saw_job(&mut owner).await);
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_review_recovers_pending_and_interrupted_events_without_replaying_completed_ones()
    {
        for phase in ["", "inflight", "accepted", "handoff"] {
            let data = scratch();
            write_duty(&data, RUMI, crate::prompt::DEFAULT_AGENT);
            crate::archive::append_job_context(
                &data,
                1,
                "source",
                "alice",
                "coder",
                "accepted",
                "original goal",
                "result",
                "",
                1,
                "task",
                "room",
            );
            if !phase.is_empty() {
                crate::archive::append_job_context(
                    &data,
                    2,
                    "old-review",
                    "alice",
                    RUMI,
                    phase,
                    "review",
                    "",
                    "source",
                    1,
                    "review",
                    "room",
                );
            }
            if phase == "handoff" {
                crate::archive::append_job_context(
                    &data,
                    3,
                    "successor",
                    RUMI,
                    "coder",
                    "inflight",
                    "next step",
                    "",
                    "old-review",
                    1,
                    "task",
                    "room",
                );
            }
            let disk = Disk {
                room: VecDeque::new(),
                dms: Vec::new(),
                contexts: HashMap::new(),
                reviews: HashMap::from([(
                    "source".into(),
                    ReviewEvent {
                        asker: "alice".into(),
                        runner: "coder".into(),
                        goal: "original goal".into(),
                        result: "result".into(),
                        phase: "done".into(),
                        review_id: if phase.is_empty() {
                            String::new()
                        } else {
                            "old-review".into()
                        },
                    },
                )]),
            };
            std::fs::write(data.join("hist.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            let mut owner = Conn::edit(hub.addr, "mac").await;
            until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
            if matches!(phase, "accepted" | "handoff") {
                assert!(!saw_job(&mut owner).await);
            } else {
                let ServerMsg::Job {
                    job_id,
                    review,
                    asker,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(review);
                assert_eq!(asker, "alice");
                assert!(!saw_job(&mut owner).await);
                result(&mut owner, &job_id, "RUMI_LOOP {\"decision\":\"done\"}").await;
                owner
                    .send(&ClientMsg::Say {
                        text: "barrier".into(),
                        ask: false,
                        runner: None,
                        id: String::new(),
                    })
                    .await;
                until(
                    &mut owner,
                    |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
                )
                .await;
            }
            assert!(load_disk(&data).3.is_empty(), "{phase}");
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn task_link_rejects_other_users_private_cleared_and_cyclic_targets() {
        let data = scratch();
        for (id, from, scope, phase) in [
            ("other", "bob", "room", "blocked"),
            ("private", "alice", "dm", "blocked"),
            ("cleared", "alice", "room", "cleared"),
        ] {
            crate::archive::append_job_context(
                &data, 1, id, from, "coder", phase, "goal", "blocker", "", 1, "task", scope,
            );
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for target in ["other", "private", "cleared", "self"] {
            alice
                .send(&ClientMsg::Say {
                    text: "followup".into(),
                    ask: true,
                    runner: Some("coder".into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job { job_id, .. } =
                until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            let target = if target == "self" {
                job_id.as_str()
            } else {
                target
            };
            result(&mut coder, &job_id, &format!("RUMI_LOOP {{\"decision\":\"done\",\"kind\":\"task\",\"task_id\":\"{target}\"}}")).await;
            until(
                &mut alice,
                |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("卡住了")),
            )
            .await;
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(job_id),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].phase, "blocked");
            assert!(rows[0].parent.is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_review_waits_for_rumi_and_clear_discards_pending_and_late_results() {
        for clear_offline in [false, true] {
            let data = scratch();
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
            until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
            let mut alice = Conn::join(hub.addr, "alice").await;
            until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
            alice
                .send(&ClientMsg::Say {
                    text: "deliver".into(),
                    ask: true,
                    runner: Some("coder".into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job { job_id, .. } =
                until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            result(
                &mut coder,
                &job_id,
                "delivered\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
            )
            .await;
            coder
                .send(&ClientMsg::Say {
                    text: "barrier".into(),
                    ask: false,
                    runner: None,
                    id: String::new(),
                })
                .await;
            until(
                &mut coder,
                |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
            )
            .await;
            assert_eq!(load_disk(&data).3.len(), 1);
            if clear_offline {
                alice.send(&ClientMsg::Clear { to: None }).await;
                until(&mut alice, |m| matches!(m, ServerMsg::Cleared { .. })).await;
            }
            let mut owner = Conn::edit(hub.addr, "mac").await;
            until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
            if !clear_offline {
                let ServerMsg::Job {
                    job_id: review_id,
                    review,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(review);
                alice.send(&ClientMsg::Clear { to: None }).await;
                until(&mut alice, |m| matches!(m, ServerMsg::Cleared { .. })).await;
                result(&mut owner, &review_id, "late\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"obsolete\"}").await;
            }
            assert!(!saw_job(&mut owner).await);
            assert!(!saw_job(&mut coder).await);
            assert!(load_disk(&data).3.is_empty());
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    fn image() -> Image {
        Image {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
            mime_type: "image/png".into(),
        }
    }

    #[tokio::test]
    async fn room_images_reach_editor_but_only_caption_is_broadcast() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut editor = Conn::edit(hub.addr, "mac").await;
        until(&mut editor, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Ask {
                text: String::new(),
                to: None,
                runner: Some(RUMI.into()),
                images: vec![image(), image()],
                id: String::new(),
            })
            .await;
        let job = until(&mut editor, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(
            matches!(job, ServerMsg::Job { text, images, rumi: true, .. }
            if text == "请识别图片内容" && images == vec![image(), image()])
        );
        let msg = until(&mut asker, |m| matches!(m, ServerMsg::Msg { .. })).await;
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("[图片 ×2]"), "{json}");
        assert!(!json.contains(&image().data), "{json}");
        let mut late = Conn::join(hub.addr, "late").await;
        let history = until(&mut late, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let json = serde_json::to_string(&history).unwrap();
        assert!(json.contains("[图片 ×2]"), "{json}");
        assert!(!json.contains(&image().data), "{json}");
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dm_images_survive_hub_queue() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::edit(hub.addr, "bob").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for text in ["one", "two"] {
            asker
                .send(&ClientMsg::Ask {
                    text: text.into(),
                    to: Some("bob".into()),
                    runner: None,
                    images: vec![image()],
                    id: String::new(),
                })
                .await;
        }
        let job = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job {
            job_id,
            images,
            scope,
            ..
        } = job
        else {
            unreachable!()
        };
        assert_eq!(images, vec![image()]);
        assert_eq!(scope, Scope::Dm);
        runner
            .send(&ClientMsg::Prog {
                job_id,
                scope,
                asker: "alice".into(),
                to: Some("bob".into()),
                phase: Phase::Done,
                text: "first answer".into(),
            })
            .await;
        let next = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(
            matches!(next, ServerMsg::Job { text, images, scope: Scope::Dm, .. }
            if text == "two" && images == vec![image()])
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn mounted_agent_receives_images_and_invalid_images_report_errors() {
        let data = scratch();
        write_duty(&data, "vision", "看图");
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "mac").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Mount {
                name: "vision".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        until(&mut owner, |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|n| n == "vision"))).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Ask {
                text: "bad".into(),
                to: None,
                runner: Some("vision".into()),
                images: vec![Image {
                    data: "broken".into(),
                    mime_type: "image/png".into(),
                }],
                id: String::new(),
            })
            .await;
        let err = until(&mut asker, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(err, ServerMsg::Err { message } if message.contains("Base64")));
        asker
            .send(&ClientMsg::Ask {
                text: "describe".into(),
                to: None,
                runner: Some("vision".into()),
                images: vec![image()],
                id: String::new(),
            })
            .await;
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(job, ServerMsg::Job { voice, images, .. }
            if voice == "vision" && images == vec![image()]));
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn rumi_question_keeps_other_agents_idle_until_explicit_handoff_and_allows_followup() {
        let data = scratch();
        for runner in ["coder", "scribe"] {
            crate::archive::append_job_context(
                &data,
                1,
                &format!("prior-{runner}"),
                "alice",
                runner,
                "blocked",
                "unrelated pending task",
                "missing address",
                "",
                1,
                "task",
                "room",
            );
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "coder").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut scribe = Conn::enter(hub.addr, "scribe", true, false).await;
        until(&mut scribe, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "这个问题怎么看".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job {
            job_id, rumi, text, ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(rumi);
        assert_eq!(text, "这个问题怎么看");
        assert!(!saw_job(&mut scribe).await);
        assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 2);

        asker
            .send(&ClientMsg::Say {
                text: "再解释一下依据".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job {
            job_id: followup,
            rumi,
            text,
            prior,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(rumi);
        assert_ne!(followup, job_id);
        assert_eq!(text, "再解释一下依据");
        assert!(prior.contains("这个问题怎么看"), "{prior}");
        assert!(!saw_job(&mut scribe).await);

        owner.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "请 scribe 核对证据\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"scribe\",\"task\":\"只核对证据并报告差异\"}".into(),
        }).await;
        let ServerMsg::Job {
            job_id: delegated,
            asker,
            text,
            ..
        } = until(&mut scribe, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(asker, RUMI);
        assert_eq!(text, "只核对证据并报告差异");
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(delegated),
                limit: 1,
            },
        );
        assert_eq!(rows[0].parent, job_id);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pending_task_links_only_after_model_selection_and_stops_after_acceptance() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "完成 TV 配置并验收".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id: first, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        runner
            .send(&ClientMsg::Prog {
                job_id: first.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: "待选择发布范围\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"待选择发布范围\"}"
                    .into(),
            })
            .await;
        until(
            &mut asker,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("卡住了")),
        )
        .await;
        assert!(!saw_job(&mut runner).await);
        assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
        let url = "https://example.test/preview?workspace=tv";
        asker
            .send(&ClientMsg::Say {
                text: url.into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
        asker
            .send(&ClientMsg::Say {
                text: url.into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job {
            job_id: resumed,
            text,
            transcript,
            ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(text, url);
        let state = task_state(&transcript);
        assert_eq!(state["tasks"][0]["id"], first);
        assert_eq!(state["tasks"][0]["goal"], "完成 TV 配置并验收");
        assert!(state["tasks"][0]["result"]
            .as_str()
            .unwrap()
            .contains("待选择发布范围"));
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(resumed.clone()),
                limit: 1,
            },
        );
        assert!(rows[0].parent.is_empty());
        assert_eq!(rows[0].iter, 1);
        runner
            .send(&ClientMsg::Prog {
                job_id: resumed.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: format!("已读到新入口\nRUMI_LOOP {{\"decision\":\"continue\",\"task\":\"线上验收\",\"task_id\":\"{first}\"}}"),
            })
            .await;
        let ServerMsg::Job {
            job_id: verification,
            text,
            transcript,
            ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(text.contains("原任务：\n完成 TV 配置并验收"), "{text}");
        assert!(text.contains(url), "{text}");
        assert!(task_state(&transcript)["goal"]
            .as_str()
            .unwrap()
            .contains(url));
        assert!(task_state(&transcript)["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == first
                && task["detail"] == true
                && task["result"].as_str().unwrap().contains("待选择发布范围")));
        runner
            .send(&ClientMsg::Prog {
                job_id: verification,
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: "TV 验收通过\nRUMI_LOOP {\"decision\":\"done\"}".into(),
            })
            .await;
        until(&mut asker, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(resumed),
                limit: 1,
            },
        );
        assert_eq!(rows[0].parent, first);
        assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
        asker
            .send(&ClientMsg::Say {
                text: "还有新消息".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn addressed_update_resumes_persisted_task_without_duplicating_active_work() {
        let data = scratch();
        crate::archive::append_job_context(
            &data,
            1,
            "prior",
            "alice",
            "coder",
            "blocked",
            "original acceptance",
            "missing address",
            "",
            4,
            "task",
            "room",
        );
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "new address".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job {
            text, transcript, ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(text, "new address");
        let state = task_state(&transcript);
        assert_eq!(state["tasks"][0]["goal"], "original acceptance");
        assert_eq!(state["tasks"][0]["result"], "missing address");
        asker
            .send(&ClientMsg::Say {
                text: "another update".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: None,
                limit: 10,
            },
        );
        assert_eq!(rows.len(), 2);
        assert!(rows[0].parent.is_empty());
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn addressed_followup_exposes_candidates_without_picking_newest_or_private_tasks() {
        let data = scratch();
        for (ts, id, scope) in [
            (1, "older", "room"),
            (2, "newest-room", "room"),
            (3, "private", "dm"),
        ] {
            crate::archive::append_job_context(
                &data,
                ts,
                id,
                "alice",
                "coder",
                "blocked",
                id,
                "missing address",
                "",
                1,
                "task",
                scope,
            );
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        bob.send(&ClientMsg::Say {
            text: "someone else's update".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        assert!(!saw_job(&mut runner).await);
        alice
            .send(&ClientMsg::Dm {
                to: "coder".into(),
                text: "private update".into(),
                ask: false,
                id: String::new(),
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        alice
            .send(&ClientMsg::Say {
                text: "new address".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job {
            job_id,
            text,
            transcript,
            ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(text, "new address");
        let state = task_state(&transcript);
        let ids: Vec<_> = state["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| task["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["newest-room", "older"]);
        assert!(!state.to_string().contains("private"));
        assert!(!saw_job(&mut runner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id),
                limit: 1,
            },
        );
        assert!(rows[0].parent.is_empty());
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dispatch_resumes_pending_tasks_only_when_the_loop_is_enabled() {
        let data = scratch();
        crate::archive::append_job_context(
            &data,
            1,
            "prior",
            "alice",
            "coder",
            "blocked",
            "original acceptance",
            "missing address",
            "",
            4,
            "task",
            "room",
        );
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::edit(hub.addr, "coder").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut ghost = Conn::ghost(hub.addr).await;
        until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for loop_on in [false, true] {
            ghost
                .send(&ClientMsg::Assign {
                    text: "new address".into(),
                    runner: Some("coder".into()),
                    from: Some("alice".into()),
                    to: None,
                    loop_on: Some(loop_on),
                    loop_max: None,
                })
                .await;
            let ServerMsg::Job {
                mut job_id, text, ..
            } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            if loop_on {
                assert!(text.contains("original acceptance"), "{text}");
                assert!(text.contains("missing address"), "{text}");
                assert!(text.contains("new address"), "{text}");
                runner
                    .send(&ClientMsg::Prog {
                        job_id,
                        scope: Scope::Room,
                        asker: "alice".into(),
                        to: None,
                        phase: Phase::Done,
                        text: "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"verify\"}".into(),
                    })
                    .await;
                let ServerMsg::Job {
                    job_id: next, text, ..
                } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(text.contains("original acceptance"), "{text}");
                assert!(text.contains("new address"), "{text}");
                assert!(!text.contains("未完成 task"), "{text}");
                job_id = next;
            } else {
                assert_eq!(text, "new address");
            }
            runner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Done,
                    text: if loop_on {
                        "RUMI_LOOP {\"decision\":\"done\"}".into()
                    } else {
                        "plain reply".into()
                    },
                })
                .await;
            until(&mut ghost, |m| {
                matches!(
                    m,
                    ServerMsg::Prog {
                        phase: Phase::Done,
                        ..
                    }
                )
            })
            .await;
        }
        assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn clear_prevents_old_room_tasks_from_waking_without_touching_private_tasks() {
        let data = scratch();
        for (id, scope) in [("room-task", "room"), ("private-task", "dm")] {
            crate::archive::append_job_context(
                &data,
                1,
                id,
                "alice",
                "coder",
                "blocked",
                "original acceptance",
                "missing address",
                "",
                4,
                "task",
                scope,
            );
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::edit(hub.addr, "coder").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker.send(&ClientMsg::Clear { to: None }).await;
        until(&mut asker, |m| matches!(m, ServerMsg::Cleared { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "new address".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: None,
                limit: 10,
            },
        );
        let room = rows.iter().find(|row| row.id == "room-task").unwrap();
        assert_eq!(room.phase, "cleared");
        assert_eq!(room.from, "alice");
        assert_eq!(room.runner, "coder");
        assert_eq!(room.task, "original acceptance");
        let private = rows.iter().find(|row| row.id == "private-task").unwrap();
        assert_eq!(private.phase, "blocked");
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn room_job_hits_sender_only() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        match job {
            ServerMsg::Job { asker, text, .. } => {
                assert_eq!(asker, "alice");
                assert_eq!(text, "hi");
            }
            _ => unreachable!(),
        }
        let msg = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
        assert!(
            matches!(msg, ServerMsg::Msg { from, text, .. } if from == "alice" && text == "hi")
        );
        let late = timeout(Duration::from_millis(200), b.recv()).await;
        assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn dm_job_hits_target() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Dm {
            to: "bob".into(),
            text: "看一下".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await;
        match job {
            ServerMsg::Job {
                asker, scope, text, ..
            } => {
                assert_eq!(asker, "alice");
                assert_eq!(scope, Scope::Dm);
                assert_eq!(text, "看一下");
            }
            _ => unreachable!(),
        }
        let for_a = timeout(Duration::from_millis(250), async {
            loop {
                let msg = a.recv().await;
                if matches!(msg, ServerMsg::Job { .. }) {
                    return true;
                }
            }
        })
        .await;
        assert!(for_a.is_err());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn room_agent_relay_reaches_target_and_publishes_reply_without_looping() {
        for streamed in [false, true] {
            let data = scratch();
            write_duty(&data, "max-aide", "回复已收到");
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            let mut owner = Conn::edit(hub.addr, "mac").await;
            until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
            owner
                .send(&ClientMsg::Mount {
                    name: "max-aide".into(),
                    on: true,
                    cwd: None,
                    context: None,
                })
                .await;
            until(&mut owner, |m| {
                matches!(m, ServerMsg::Presence { agents, .. }
                if agents.iter().any(|name| name == "max-aide"))
            })
            .await;
            let mut asker = Conn::join(hub.addr, "alice").await;
            until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
            asker
                .send(&ClientMsg::Say {
                    text: "测试消息链路".into(),
                    ask: true,
                    runner: Some(RUMI.into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job { job_id, .. } =
                until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            let message = " @max-aide，链路测试：收到请回复「已收到」。";
            if streamed {
                owner
                    .send(&ClientMsg::Prog {
                        job_id: job_id.clone(),
                        scope: Scope::Room,
                        asker: "alice".into(),
                        to: None,
                        phase: Phase::Replace,
                        text: message.into(),
                    })
                    .await;
                assert!(!saw_job(&mut owner).await);
            }
            owner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Done,
                    text: if streamed { "" } else { message }.into(),
                })
                .await;
            let ServerMsg::Job {
                job_id,
                asker: source,
                voice,
                text,
                edit,
                rumi,
                transcript,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert_eq!(source, RUMI);
            assert_eq!(voice, "max-aide");
            assert_eq!(text, "链路测试：收到请回复「已收到」。");
            assert!(!edit && !rumi);
            assert!(transcript.iter().any(|line| line.text == message));
            let source_notice = until(&mut asker, |m| {
                matches!(m, ServerMsg::Sys { text, .. }
                if text == "从 rumi-bot 收到：链路测试：收到请回复「已收到」。")
            })
            .await;
            assert!(matches!(source_notice, ServerMsg::Sys { .. }));
            owner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: source,
                    to: None,
                    phase: Phase::Done,
                    text: "@rumi，已收到".into(),
                })
                .await;
            until(&mut asker, |m| {
                matches!(m, ServerMsg::Prog {
                runner, phase: Phase::Done, text, ..
            } if runner == "max-aide" && text == "@rumi，已收到")
            })
            .await;
            until(&mut asker, |m| {
                matches!(m, ServerMsg::Sys { text, .. }
                if text.contains("同一链路不重复调用"))
            })
            .await;
            assert!(!saw_job(&mut owner).await);
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn startup_failure_does_not_retry_or_promote_a_question_to_a_task() {
        for delivery in [false, true] {
            let data = scratch();
            if delivery {
                write_duty(&data, RUMI, crate::prompt::DEFAULT_AGENT);
            }
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
            until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
            let mut asker = Conn::join(hub.addr, "alice").await;
            until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
            asker
                .send(&ClientMsg::Say {
                    text: if delivery {
                        "完成并验收，不得发布"
                    } else {
                        "hey"
                    }
                    .into(),
                    ask: true,
                    runner: Some("coder".into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job { mut job_id, .. } =
                until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            if delivery {
                result(
                    &mut runner,
                    &job_id,
                    "尚未验收\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"只读复验\"}",
                )
                .await;
                let ServerMsg::Job { job_id: next, .. } =
                    until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                job_id = next;
            }
            let error = format!(
                "{}copilot 启动超时{}",
                crate::copilot::STARTUP_FAILED,
                if delivery {
                    "\nRUMI_LOOP {\"decision\":\"done\"}"
                } else {
                    ""
                }
            );
            runner
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Error,
                    text: error.clone(),
                })
                .await;
            until(&mut asker, |m| matches!(m, ServerMsg::Prog { job_id: id, phase: Phase::Error, .. } if id == &job_id)).await;
            assert!(!saw_job(&mut runner).await);
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(job_id),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].phase, "error");
            assert_eq!(rows[0].result, error);
            assert_eq!(rows[0].kind, if delivery { "task" } else { "" });
            assert_eq!(rows[0].iter, if delivery { 2 } else { 1 });
            assert!(rows[0].task.contains(if delivery {
                "完成并验收，不得发布"
            } else {
                "hey"
            }));
            assert_eq!(
                crate::jobs::pending_tasks(&data, Some("alice")).len(),
                usize::from(delivery)
            );
            if delivery {
                let mut owner = Conn::edit(hub.addr, "mac").await;
                until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
                let ServerMsg::Job {
                    job_id: review_id,
                    text,
                    review,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(review);
                let event: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(event["status"], "error");
                assert_eq!(event["goal"], "完成并验收，不得发布");
                assert_eq!(event["result"], error);
                owner
                    .send(&ClientMsg::Prog {
                        job_id: review_id.clone(),
                        scope: Scope::Room,
                        asker: "alice".into(),
                        to: None,
                        phase: Phase::Error,
                        text: error.clone(),
                    })
                    .await;
                until(&mut asker, |m| matches!(m, ServerMsg::Prog { job_id, phase: Phase::Error, .. } if job_id == &review_id)).await;
                assert!(!saw_job(&mut owner).await);
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(review_id),
                        limit: 1,
                    },
                );
                assert_eq!(rows[0].phase, "error");
                assert!(rows[0].task.contains("完成并验收，不得发布"));
                assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn loop_continuations_keep_long_goal_and_only_the_latest_checkpoint() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut ghost = Conn::ghost(hub.addr).await;
        until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let goal = format!(
            "修登录：{}\n验收：线上读回一致，不得改付款。",
            "要求；".repeat(300)
        );
        ghost
            .send(&ClientMsg::Assign {
                text: goal.clone(),
                runner: Some("coder".into()),
                from: Some("alice".into()),
                to: None,
                loop_on: Some(true),
                loop_max: Some(4),
            })
            .await;
        let ServerMsg::Job { mut job_id, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let root = job_id.clone();
        for iter in 2..=4 {
            let relation = if iter > 2 {
                format!(",\"task_id\":\"{root}\"")
            } else {
                String::new()
            };
            runner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Done,
                    text: format!(
                        "不要重复搬运这段长结果\nRUMI_LOOP {{\"decision\":\"continue\",\"task\":\"步骤{iter}\",\"checkpoint\":{{\"verified\":[\"事实{iter}\"],\"pending\":[\"线上复验\"],\"evidence\":[\"evidence-{iter}.json\"]}}{relation}}}"
                    ),
                })
                .await;
            let ServerMsg::Job {
                job_id: next,
                text,
                transcript,
                ..
            } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(text.contains(&goal), "{text}");
            assert_eq!(text.matches("原任务：").count(), 1, "{text}");
            assert_eq!(text.matches("闭环继续").count(), 1, "{text}");
            assert!(text.contains(&format!("事实{iter}")), "{text}");
            assert!(text.contains(&format!("evidence-{iter}.json")), "{text}");
            assert!(!text.contains("长结果"), "{text}");
            assert!(!text.contains(&format!("步骤{}", iter - 1)), "{text}");
            assert_eq!(task_state(&transcript)["goal"], goal);
            job_id = next;
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn loop_continues_hands_off_and_stops_at_the_cap() {
        let data = scratch();
        write_duty(&data, "coder", "改代码");
        write_duty(&data, "scribe", "记一下");
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::enter(hub.addr, "alice", true, false).await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for name in ["coder", "scribe"] {
            owner
                .send(&ClientMsg::Mount {
                    name: name.into(),
                    on: true,
                    cwd: None,
                    context: None,
                })
                .await;
        }
        until(&mut owner, |m| {
            matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "scribe"))
        })
        .await;
        let mut ghost = Conn::ghost(hub.addr).await;
        until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        ghost
            .send(&ClientMsg::Assign {
                text: "修登录".into(),
                runner: Some("coder".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: Some(true),
                loop_max: Some(4),
            })
            .await;
        let ServerMsg::Job {
            job_id: first,
            voice,
            text,
            ..
        } = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
        )
        .await
        else {
            unreachable!()
        };
        assert_eq!(voice, "coder");
        assert_eq!(text, "修登录");
        owner
            .send(&ClientMsg::Prog {
                job_id: first.clone(),
                scope: Scope::Room,
                asker: "Grok Bot".into(),
                to: None,
                phase: Phase::Done,
                text: "还差测试\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}".into(),
            })
            .await;
        let ServerMsg::Job {
            job_id: second,
            voice,
            text,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(voice, "coder");
        assert_ne!(second, first);
        assert!(text.contains("闭环继续"), "{text}");
        assert!(text.contains("第 2 次"), "{text}");
        assert!(text.contains("补测试"), "{text}");
        owner
            .send(&ClientMsg::Prog {
                job_id: second.clone(),
                scope: Scope::Room,
                asker: "Grok Bot".into(),
                to: None,
                phase: Phase::Done,
                text:
                    "RUMI_LOOP {\"decision\":\"handoff\",\"to\":\"scribe\",\"task\":\"把结论记下\"}"
                        .into(),
            })
            .await;
        until(
            &mut owner,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.starts_with("从 coder 收到：")),
        )
        .await;
        let ServerMsg::Job {
            job_id: scribe,
            voice: _,
            text,
            asker,
            ..
        } = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "scribe"),
        )
        .await
        else {
            unreachable!()
        };
        assert_eq!(asker, "coder");
        assert_eq!(text, "把结论记下");
        owner
            .send(&ClientMsg::Prog {
                job_id: scribe.clone(),
                scope: Scope::Room,
                asker: "coder".into(),
                to: None,
                phase: Phase::Done,
                text: "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"再写一句\"}".into(),
            })
            .await;
        let ServerMsg::Job {
            job_id: scribe2,
            voice,
            text,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(voice, "scribe");
        assert_ne!(scribe2, scribe);
        assert!(text.contains("第 4 次"), "{text}");
        assert!(text.contains("原任务：\n修登录"), "{text}");
        assert!(!text.contains("原任务：\n把结论记下"), "{text}");
        owner
            .send(&ClientMsg::Prog {
                job_id: scribe2.clone(),
                scope: Scope::Room,
                asker: "coder".into(),
                to: None,
                phase: Phase::Done,
                text: "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"还要\"}".into(),
            })
            .await;
        until(&mut owner, |m| {
            matches!(m, ServerMsg::Prog { phase:Phase::Error, text, .. } if text.contains("迭代上限"))
        })
        .await;
        assert!(!saw_job(&mut owner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: None,
                limit: 20,
            },
        );
        let by_id = |id: &str| rows.iter().find(|row| row.id == id).unwrap().clone();
        let parent = by_id(&first);
        assert_eq!(parent.phase, "continue");
        assert_eq!(parent.task, "修登录");
        let mid = by_id(&second);
        assert_eq!(mid.phase, "handoff");
        assert_eq!(mid.parent, first);
        assert_eq!(mid.iter, 2);
        let child = by_id(&scribe);
        assert_eq!(child.parent, second);
        assert_eq!(child.phase, "continue");
        assert_eq!(child.from, "coder");
        assert_eq!(child.runner, "scribe");
        let last = by_id(&scribe2);
        assert_eq!(last.phase, "error");
        assert_eq!(last.iter, 4);
        assert!(last.result.contains("迭代上限"), "{}", last.result);
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
    }

    #[tokio::test]
    async fn room_agent_relay_ignores_non_addresses_errors_and_dms() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "bob", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for (scope, phase, answer) in [
            (Scope::Room, Phase::Done, "示例 @rumi 内容"),
            (Scope::Room, Phase::Done, "@rumi-extra 内容"),
            (Scope::Room, Phase::Done, "@rumi，"),
            (Scope::Room, Phase::Done, "@bob 自己"),
            (Scope::Room, Phase::Error, "@rumi 错误"),
            (Scope::Dm, Phase::Done, "@rumi 私信"),
        ] {
            asker
                .send(&if scope == Scope::Room {
                    ClientMsg::Say {
                        text: "test".into(),
                        ask: true,
                        runner: Some("bob".into()),
                        id: String::new(),
                    }
                } else {
                    ClientMsg::Dm {
                        to: "bob".into(),
                        text: "test".into(),
                        ask: true,
                        id: String::new(),
                    }
                })
                .await;
            let ServerMsg::Job { job_id, to, .. } =
                until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            runner
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope,
                    asker: "alice".into(),
                    to: to.clone(),
                    phase,
                    text: answer.into(),
                })
                .await;
            until(&mut asker, |m| {
                matches!(m, ServerMsg::Prog { job_id: id, phase: p, .. }
                if id == &job_id && *p == phase)
            })
            .await;
            if phase == Phase::Error {
                // 失败会再开一棒，但不会把正文里的 @ 当成交接。
                let ServerMsg::Job {
                    job_id: again,
                    text,
                    voice,
                    ..
                } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert_ne!(again, job_id);
                assert!(text.contains("闭环继续"), "{text}");
                assert!(voice.is_empty(), "{voice}");
                runner
                    .send(&ClientMsg::Prog {
                        job_id: again,
                        scope,
                        asker: "alice".into(),
                        to,
                        phase: Phase::Done,
                        text: r#"RUMI_LOOP {"decision":"done"}"#.into(),
                    })
                    .await;
                until(&mut asker, |m| {
                    matches!(
                        m,
                        ServerMsg::Prog {
                            phase: Phase::Done,
                            ..
                        }
                    )
                })
                .await;
                assert!(!saw_job(&mut runner).await, "{answer}");
            } else {
                assert!(!saw_job(&mut runner).await, "{answer}");
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn room_agent_relay_reports_unavailable_target() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::edit(hub.addr, "bob").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "test".into(),
                ask: true,
                runner: Some("bob".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        std::fs::remove_file(data.join("agents/rumi.md")).unwrap();
        runner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: "@rumi 请处理".into(),
            })
            .await;
        until(&mut asker, |m| {
            matches!(m, ServerMsg::Sys { text, .. }
            if text.starts_with(&format!("bob → {RUMI} 未派发：")))
        })
        .await;
        assert!(!saw_job(&mut runner).await);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn room_at_runs_on_named_peer() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            text: "看".into(),
            ask: true,
            runner: Some("bob".into()),
            id: String::new(),
        })
        .await;
        let job = until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await;
        match job {
            ServerMsg::Job {
                asker, scope, text, ..
            } => {
                assert_eq!(asker, "alice");
                assert_eq!(scope, Scope::Room);
                assert_eq!(text, "看");
            }
            _ => unreachable!(),
        }
        let late = timeout(Duration::from_millis(200), a.recv()).await;
        assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn rumi_mount_and_dispatch_use_the_current_description() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "owner").await;
        let ok = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(ok, ServerMsg::Ok { backends, owned, .. }
            if owned.contains(&RUMI.to_string())
                && backends.iter().any(|b| b.name == RUMI && b.owner == "owner")));
        assert_eq!(crate::backends::load(&data)[RUMI].owner, "owner");

        owner
            .send(&ClientMsg::Mount {
                name: RUMI.into(),
                on: false,
                cwd: None,
                context: None,
            })
            .await;
        let rejected = until(&mut owner, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(rejected, ServerMsg::Err { message } if message.contains("自动挂载")));
        assert_eq!(crate::backends::load(&data)[RUMI].owner, "owner");

        let updated =
            crate::prompt::DEFAULT_AGENT.replace("代表本机用简体中文回复", "CUSTOM_TOOLS");
        std::fs::write(data.join("agents/rumi.md"), &updated).unwrap();
        let mut dispatcher = Conn::ghost(hub.addr).await;
        let ok = until(&mut dispatcher, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(ok, ServerMsg::Ok { agents, .. } if agents == vec!["owner"]));
        dispatcher
            .send(&ClientMsg::Assign {
                text: "hello".into(),
                runner: Some(RUMI.into()),
                from: Some("external".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(
            matches!(job, ServerMsg::Job { rumi: true, edit: false, voice, duty, .. }
            if voice.is_empty() && duty == updated.trim())
        );
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn bot_aliases_share_the_workspace_and_publish_one_answer() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "owner").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut dispatch = Conn::ghost(hub.addr).await;
        until(&mut dispatch, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for alias in [RUMI, "rumi", "copilot"] {
            for external in [false, true] {
                if external {
                    dispatch
                        .send(&ClientMsg::Assign {
                            text: "查日志".into(),
                            runner: Some(alias.into()),
                            from: Some("external".into()),
                            to: None,
                            loop_on: None,
                            loop_max: None,
                        })
                        .await;
                } else {
                    owner
                        .send(&ClientMsg::Say {
                            text: "查日志".into(),
                            ask: true,
                            runner: Some(alias.into()),
                            id: String::new(),
                        })
                        .await;
                }
                let ServerMsg::Job {
                    job_id,
                    asker,
                    rumi,
                    edit,
                    voice,
                    ..
                } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                assert!(rumi, "{alias}");
                assert_eq!(edit, !external, "{alias}");
                assert!(voice.is_empty(), "{alias}");
                owner
                    .send(&ClientMsg::Prog {
                        job_id: job_id.clone(),
                        scope: Scope::Room,
                        asker,
                        to: None,
                        phase: Phase::Done,
                        text: "查完了".into(),
                    })
                    .await;
                until(&mut owner, |m| {
                    matches!(m, ServerMsg::Prog {
                    job_id: id, runner, phase: Phase::Done, text, ..
                } if id == &job_id && runner == RUMI && text == "查完了")
                })
                .await;
                assert!(timeout(Duration::from_millis(100), owner.recv())
                    .await
                    .is_err());
            }
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn rumi_edit_runs_on_editor_if_granted() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "yong").await;
        let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;

        bob.send(&ClientMsg::Say {
            text: "改一下".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        let held = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        match held {
            ServerMsg::Job {
                asker,
                edit,
                rumi,
                job_id,
                ..
            } => {
                assert_eq!(asker, "bob");
                assert!(rumi);
                assert!(!edit);
                owner
                    .send(&ClientMsg::Prog {
                        job_id,
                        scope: Scope::Room,
                        asker: "bob".into(),
                        to: None,
                        phase: Phase::Done,
                        text: "先不改".into(),
                    })
                    .await;
            }
            _ => unreachable!(),
        }
        let voice = until(&mut bob, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(voice, ServerMsg::Prog { runner, .. } if runner == RUMI));

        owner
            .send(&ClientMsg::Grant {
                name: "bob".into(),
                on: true,
            })
            .await;
        let _ = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已授权")),
        )
        .await;

        bob.send(&ClientMsg::Say {
            text: "改一下".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        match job {
            ServerMsg::Job {
                asker,
                text,
                edit,
                rumi,
                ..
            } => {
                assert_eq!(asker, "bob");
                assert_eq!(text, "改一下");
                assert!(edit);
                assert!(rumi);
            }
            _ => unreachable!(),
        }
        let late = timeout(Duration::from_millis(200), bob.recv()).await;
        assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn offline_dm_errors() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Dm {
            to: "carol".into(),
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let err = until(&mut a, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(err, ServerMsg::Err { message } if message.contains("不在线")));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn bad_token_rejected() {
        let hub = start_hub("127.0.0.1", 0, "secret".into(), scratch())
            .await
            .unwrap();
        let sock = TcpStream::connect(hub.addr).await.unwrap();
        let (mut r, mut w) = sock.into_split();
        write_msg(
            &mut w,
            &ClientMsg::Join {
                name: "alice".into(),
                token: "nope".into(),
                agent: false,
                editor: false,
                silent: false,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        let msg: ServerMsg = read_msg(&mut r).await.unwrap();
        assert!(matches!(msg, ServerMsg::Err { message } if message.contains("token")));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn silent_join_stays_out_of_presence_and_skips_leave() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut ada = Conn::join(hub.addr, "ada").await;
        let ok = ada.recv().await;
        assert!(matches!(ok, ServerMsg::Ok { .. }));
        let own = ada.recv().await;
        assert!(matches!(own, ServerMsg::Presence { .. }), "{own:?}");

        let mut ghost = Conn::ghost(hub.addr).await;
        let ok = ghost.recv().await;
        let ServerMsg::Ok {
            name,
            peers,
            devices,
            ..
        } = ok
        else {
            panic!("{ok:?}");
        };
        assert!(name.starts_with('~'), "{name}");
        assert!(!peers.iter().any(|p| p == &name || p == "send"));
        assert!(
            !devices
                .iter()
                .any(|d| d.name == "send" || d.device == "Pixel"),
            "silent join stays out of presence: {devices:?}"
        );

        let mut bob = Conn::join(hub.addr, "bob").await;
        let bob_ok = bob.recv().await;
        let ServerMsg::Ok { peers, .. } = bob_ok else {
            panic!("{bob_ok:?}");
        };
        assert_eq!(peers, vec!["ada".to_string(), "bob".to_string()]);

        let mut saw_enter = false;
        let presence = loop {
            let msg = ada.recv().await;
            match msg {
                ServerMsg::Sys { text, .. } if text.contains(&name) || text.contains("send") => {
                    saw_enter = true;
                }
                ServerMsg::Presence { peers, .. } => break peers,
                ServerMsg::Sys { text, .. } if text == "bob 进入" => {}
                other => panic!("unexpected {other:?}"),
            }
        };
        assert!(!saw_enter);
        assert_eq!(presence, vec!["ada".to_string(), "bob".to_string()]);

        drop(ghost);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut cy = Conn::join(hub.addr, "cy").await;
        let cy_ok = cy.recv().await;
        let ServerMsg::Ok { room, peers, .. } = cy_ok else {
            panic!("{cy_ok:?}");
        };
        assert_eq!(
            peers,
            vec!["ada".to_string(), "bob".to_string(), "cy".to_string()]
        );
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains('~') || text.contains("离开")
        )));
        let mut left = false;
        loop {
            let msg = ada.recv().await;
            match msg {
                ServerMsg::Sys { text, .. } if text.contains(&name) || text.contains("离开") => {
                    left = true;
                }
                ServerMsg::Presence { peers, .. } => {
                    assert_eq!(
                        peers,
                        vec!["ada".to_string(), "bob".to_string(), "cy".to_string()]
                    );
                    break;
                }
                ServerMsg::Sys { text, .. } if text == "cy 进入" => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(!left, "silent disconnect must not announce leave");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn same_person_two_devices_and_stable_reconnect() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut mac =
            Conn::enter_device(hub.addr, "ada", true, "MacBook", ClientKind::Desktop).await;
        let ok = mac.recv().await;
        let ServerMsg::Ok { name, devices, .. } = ok else {
            panic!("{ok:?}");
        };
        assert_eq!(name, "ada");
        assert!(devices.iter().any(|d| {
            d.name == "ada" && d.device == "MacBook" && d.kind == ClientKind::Desktop
        }));

        let mut phone =
            Conn::enter_device(hub.addr, "ada", false, "Pixel", ClientKind::Phone).await;
        let ok = phone.recv().await;
        let ServerMsg::Ok {
            name,
            peers,
            devices,
            ..
        } = ok
        else {
            panic!("{ok:?}");
        };
        assert_eq!(name, "ada");
        assert_eq!(peers, vec!["ada".to_string()]);
        assert!(devices.iter().any(|d| d.device == "MacBook"));
        assert!(devices
            .iter()
            .any(|d| d.device == "Pixel" && d.kind == ClientKind::Phone));

        phone
            .send(&ClientMsg::Say {
                text: "from the phone".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        let said = until(&mut mac, |m| matches!(m, ServerMsg::Msg { .. })).await;
        assert!(matches!(
            said,
            ServerMsg::Msg { from, text, .. } if from == "ada" && text == "from the phone"
        ));

        let sock = TcpStream::connect(hub.addr).await.unwrap();
        let (mut r, mut w) = sock.into_split();
        write_msg(
            &mut w,
            &ClientMsg::Join {
                name: "ada".into(),
                token: String::new(),
                agent: false,
                editor: false,
                silent: false,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        let denied: ServerMsg = read_msg(&mut r).await.unwrap();
        assert!(matches!(denied, ServerMsg::Err { message } if message.contains("占用")));
        drop(w);

        let mut again =
            Conn::enter_device(hub.addr, "ada", true, "MacBook", ClientKind::Desktop).await;
        let ok = again.recv().await;
        assert!(matches!(ok, ServerMsg::Ok { name, .. } if name == "ada"));

        let mut peek = Conn::join(hub.addr, "peek").await;
        let seen = peek.recv().await;
        let ServerMsg::Ok {
            room,
            peers,
            devices,
            ..
        } = seen
        else {
            panic!("{seen:?}");
        };
        assert_eq!(peers, vec!["ada".to_string(), "peek".to_string()]);
        assert_eq!(devices.iter().filter(|d| d.device == "MacBook").count(), 1);
        assert_eq!(
            room.iter()
                .filter(|h| matches!(h, Hist::Sys { text, .. } if text.contains("MacBook") && text.contains("进入")))
                .count(),
            1,
            "stable label reconnect must not look like a new person: {room:?}"
        );
        assert!(room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("Pixel") && text.contains("进入")
        )));

        let mut ghost = Conn::ghost(hub.addr).await;
        let _ = ghost.recv().await;
        ghost
            .send(&ClientMsg::Assign {
                text: "keep the name".into(),
                runner: Some("ada".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let job = until(&mut again, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(
            job,
            ServerMsg::Job { text, .. } if text == "keep the name"
        ));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn two_sessions_keep_lines_across_takeover_and_hub_restart() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut first = Conn::enter_session(hub.addr, "ada", true, "MacStudio", "s1").await;
        let ok = first.recv().await;
        assert!(matches!(ok, ServerMsg::Ok { name, .. } if name == "ada"));
        let _ = first.recv().await;

        let mut second = Conn::enter_session(hub.addr, "ada", true, "MacStudio", "s2").await;
        let ok = second.recv().await;
        let ServerMsg::Ok {
            room,
            devices,
            peers,
            ..
        } = ok
        else {
            panic!("{ok:?}");
        };
        assert_eq!(peers, vec!["ada".to_string()]);
        assert_eq!(
            devices.iter().filter(|d| d.device == "MacStudio").count(),
            2,
            "a second session stays: {devices:?}"
        );
        assert!(
            room.iter()
                .any(|h| matches!(h, Hist::Sys { text, .. } if text.contains("进入"))),
            "{room:?}"
        );
        let _ = second.recv().await;
        let entered = until(
            &mut first,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("进入")),
        )
        .await;
        assert!(matches!(entered, ServerMsg::Sys { text, .. } if text.contains("MacStudio")));

        first
            .send(&ClientMsg::Say {
                text: "第一句".into(),
                ask: false,
                runner: None,
                id: "m1".into(),
            })
            .await;
        let echo = until(&mut first, |m| matches!(m, ServerMsg::Msg { .. })).await;
        assert!(
            matches!(echo, ServerMsg::Msg { ref id, ref text, .. } if id == "m1" && text == "第一句")
        );
        let seen = until(&mut second, |m| matches!(m, ServerMsg::Msg { .. })).await;
        assert!(matches!(seen, ServerMsg::Msg { ref text, .. } if text == "第一句"));

        second
            .send(&ClientMsg::Say {
                text: "第二句".into(),
                ask: false,
                runner: None,
                id: "m2".into(),
            })
            .await;
        let _ = until(
            &mut first,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "第二句"),
        )
        .await;
        let _ = until(
            &mut second,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "第二句"),
        )
        .await;

        first
            .send(&ClientMsg::Say {
                text: "第一句".into(),
                ask: false,
                runner: None,
                id: "m1".into(),
            })
            .await;
        let again = until(
            &mut first,
            |m| matches!(m, ServerMsg::Msg { id, .. } if id == "m1"),
        )
        .await;
        assert!(matches!(again, ServerMsg::Msg { ref text, .. } if text == "第一句"));

        let mut replaced = Conn::enter_session(hub.addr, "ada", true, "MacStudio", "s1").await;
        let ok = replaced.recv().await;
        let ServerMsg::Ok { room, .. } = &ok else {
            panic!("{ok:?}");
        };
        assert_eq!(
            room.iter()
                .filter(|h| matches!(h, Hist::Sys { text, .. } if text.contains("进入")))
                .count(),
            2,
            "same session reconnect must not look like a new person: {room:?}"
        );
        assert_eq!(
            room.iter()
                .filter(|h| matches!(h, Hist::Msg { id, .. } if id == "m1"))
                .count(),
            1,
            "{room:?}"
        );
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text == "第二句")));

        first
            .send(&ClientMsg::Say {
                text: "还在路上".into(),
                ask: false,
                runner: None,
                id: "m3".into(),
            })
            .await;
        let late = until(
            &mut replaced,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "还在路上"),
        )
        .await;
        assert!(matches!(late, ServerMsg::Msg { ref id, .. } if id == "m3"));

        let chat = std::fs::read_to_string(data.join("log/chat")).unwrap();
        assert!(chat.contains("第一句"), "{chat}");
        assert!(chat.contains("第二句"), "{chat}");
        assert!(chat.contains("还在路上"), "{chat}");
        let hist = std::fs::read_to_string(data.join("hist.json")).unwrap();
        assert_eq!(hist.matches("第一句").count(), 1, "{hist}");
        assert!(hist.contains("第二句"), "{hist}");
        assert!(hist.contains("还在路上"), "{hist}");

        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut back = Conn::enter_session(hub.addr, "ada", true, "MacStudio", "s1").await;
        let ok = back.recv().await;
        let ServerMsg::Ok { room, .. } = ok else {
            panic!("{ok:?}");
        };
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { id, text, .. } if id == "m1" && text == "第一句")));
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { id, text, .. } if id == "m2" && text == "第二句")));
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { id, text, .. } if id == "m3" && text == "还在路上")));
        back.send(&ClientMsg::Say {
            text: "第一句".into(),
            ask: false,
            runner: None,
            id: "m1".into(),
        })
        .await;
        let replay = until(
            &mut back,
            |m| matches!(m, ServerMsg::Msg { id, .. } if id == "m1"),
        )
        .await;
        assert!(matches!(replay, ServerMsg::Msg { ref text, .. } if text == "第一句"));
        back.send(&ClientMsg::Say {
            text: "补上的".into(),
            ask: false,
            runner: None,
            id: "m4".into(),
        })
        .await;
        let _ = until(
            &mut back,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "补上的"),
        )
        .await;

        let mut other = Conn::enter_session(hub.addr, "ada", false, "MacStudio", "s2").await;
        let ok = other.recv().await;
        let ServerMsg::Ok { room, .. } = ok else {
            panic!("{ok:?}");
        };
        assert_eq!(
            room.iter()
                .filter(|h| matches!(h, Hist::Msg { id, .. } if id == "m1"))
                .count(),
            1,
            "{room:?}"
        );
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text == "补上的")));

        let mut ghost = Conn::ghost(hub.addr).await;
        let _ = ghost.recv().await;
        ghost
            .send(&ClientMsg::Assign {
                text: "keep the name".into(),
                runner: Some("ada".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let job = until(&mut back, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(job, ServerMsg::Job { text, .. } if text == "keep the name"));
        let hist = std::fs::read_to_string(data.join("hist.json")).unwrap();
        assert_eq!(hist.matches("第一句").count(), 1, "{hist}");
        assert!(hist.contains("补上的"), "{hist}");
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
    }

    #[tokio::test]
    async fn assign_posts_sys_and_job_not_a_chat_line() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
        let ok = mac.recv().await;
        assert!(matches!(ok, ServerMsg::Ok { .. }));
        let mut ghost = Conn::ghost(hub.addr).await;
        let ok = ghost.recv().await;
        let ServerMsg::Ok { peers, .. } = &ok else {
            panic!("{ok:?}");
        };
        assert!(!peers.iter().any(|p| p == "Grok Bot" || p == "send"));

        let long = "啊".repeat(90);
        ghost
            .send(&ClientMsg::Assign {
                text: long.clone(),
                runner: Some("mac".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let job = until(&mut mac, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { asker, text, .. } = job else {
            unreachable!();
        };
        assert_eq!(asker, "Grok Bot");
        assert_eq!(text, long);

        let mut peek = Conn::join(hub.addr, "peek").await;
        let ok = peek.recv().await;
        let ServerMsg::Ok { room, peers, .. } = ok else {
            panic!("{ok:?}");
        };
        assert!(!peers.iter().any(|p| p.starts_with('~') || p == "Grok Bot"));
        let note = dispatch_notice("Grok Bot", &long);
        assert!(note.ends_with('…'));
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Sys { text, .. } if text == &note)));
        assert!(!room.iter().any(|h| matches!(h, Hist::Msg { .. })));
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } if text.contains("离开") || text.contains("send 进入")
        )));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn assign_unknown_runner_errors_without_a_notice() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
        let _ = mac.recv().await;
        let mut ghost = Conn::ghost(hub.addr).await;
        let _ = ghost.recv().await;
        ghost
            .send(&ClientMsg::Assign {
                text: "没人".into(),
                runner: Some("ghost".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let err = ghost.recv().await;
        assert!(matches!(err, ServerMsg::Err { message } if message == "ghost 不在线"));
        ghost
            .send(&ClientMsg::Say {
                text: "不许说".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        let err = ghost.recv().await;
        assert!(matches!(err, ServerMsg::Err { message } if message == "只能派发"));

        let mut peek = Conn::join(hub.addr, "peek").await;
        let ok = peek.recv().await;
        let ServerMsg::Ok { room, peers, .. } = ok else {
            panic!("{ok:?}");
        };
        assert_eq!(peers, vec!["mac".to_string(), "peek".to_string()]);
        assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } | Hist::Msg { text, .. } if text.contains("没人") || text.contains("不许说")
        )));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn assign_lands_in_the_job_archive() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
        until(&mut mac, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut ghost = Conn::ghost(hub.addr).await;
        until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        ghost
            .send(&ClientMsg::Assign {
                text: "修一下登录".into(),
                runner: Some("mac".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let job = until(&mut mac, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!();
        };
        let chat_before = std::fs::read(data.join("log/chat")).unwrap();
        assert!(std::str::from_utf8(&chat_before)
            .unwrap()
            .contains("修一下登录"));
        let hist_before = std::fs::read(data.join("hist.json")).unwrap();
        assert!(std::str::from_utf8(&hist_before)
            .unwrap()
            .contains("Grok Bot"));
        mac.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "Grok Bot".into(),
            to: None,
            phase: Phase::Done,
            text: "改好了".into(),
        })
        .await;
        let done = until(&mut ghost, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "改好了"));
        let chat_after = std::fs::read_to_string(data.join("log/chat")).unwrap();
        assert!(chat_after.contains("修一下登录"), "{chat_after}");
        assert!(chat_after.starts_with(std::str::from_utf8(&chat_before).unwrap()));
        let hist_after = std::fs::read_to_string(data.join("hist.json")).unwrap();
        assert!(hist_after.contains("Grok Bot"), "{hist_after}");
        assert!(hist_after.contains("改好了"), "{hist_after}");
        assert!(!data.join("hist.json.bak").exists());
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id),
                limit: 10,
            },
        );
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].from, "Grok Bot");
        assert_eq!(rows[0].runner, "mac");
        assert_eq!(rows[0].phase, "done");
        assert_eq!(rows[0].snippet, "修一下登录");
        assert_eq!(rows[0].result, "改好了");
        assert!(rows[0].updated_ms >= rows[0].created_ms);
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(&data);
    }

    #[tokio::test]
    async fn progress_relays_to_room() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Thinking,
            text: "思考中".into(),
        })
        .await;
        let seen = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Thinking,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(seen, ServerMsg::Prog { runner, .. } if runner == "alice"));
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "pong".into(),
        })
        .await;
        let done = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "pong"));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn streaming_is_not_relayed_done_keeps_answer() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
        let _ = until(&mut b, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Thinking, text, .. }
            if text.contains("准备处理 hi"))
        })
        .await;
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Streaming,
            text: "pon".into(),
        })
        .await;
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Replace,
            text: "pong".into(),
        })
        .await;
        let late = timeout(Duration::from_millis(200), b.recv()).await;
        assert!(late.is_err(), "token must not fan out: {late:?}");
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: String::new(),
        })
        .await;
        let done = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "pong"));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn progress_updates_live_task_and_only_result_reaches_history() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        let opening = until(&mut b, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Thinking, text, .. }
            if text.contains("准备处理 hi"))
        })
        .await;
        assert!(matches!(opening, ServerMsg::Prog { .. }));
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Thinking,
            text: "正在读文件中".into(),
        })
        .await;
        let thinking = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Thinking,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(thinking, ServerMsg::Prog { text, .. } if text == "正在读文件中"));
        let mut acc = crate::copilot::Acc::default();
        let mut events = Vec::new();
        for line in [
            r#"{"type":"assistant.message","data":{"content":"已定位输入框问题，保留现有协议"}}"#,
            r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
        ] {
            crate::copilot::feed(&mut acc, line, &mut events);
        }
        for event in events {
            if let crate::copilot::Ev::Milestone(text) = event {
                a.send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Note,
                    text,
                })
                .await;
            }
        }
        let milestone = until(&mut b, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Note, text, .. }
            if text == "已定位输入框问题，保留现有协议")
        })
        .await;
        assert!(matches!(milestone, ServerMsg::Prog { .. }));
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Pulse,
            text: "5 分钟 · 仍在进行".into(),
        })
        .await;
        let stray = timeout(Duration::from_millis(200), b.recv()).await;
        assert!(stray.is_err(), "pulse must not fan out: {stray:?}");
        let final_text = format!("改好了\n验证通过\n{}", "完整验收结果".repeat(100));
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: final_text.clone(),
        })
        .await;
        let done = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == final_text));
        let mut c = Conn::join(hub.addr, "cara").await;
        let ok = until(&mut c, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let ServerMsg::Ok { room, .. } = ok else {
            unreachable!()
        };
        assert!(room.iter().all(|h| match h {
            Hist::Prog { phase, text, .. } => {
                !matches!(phase, Phase::Note | Phase::Pulse) && text != "先看输入框"
            }
            Hist::Msg { text, .. } | Hist::Sys { text, .. } => text != "先看输入框",
        }));
        assert!(room.iter().any(
            |h| matches!(h, Hist::Prog { phase: Phase::Done, text, .. } if text == &final_text)
        ));
        for expected in [
            "从 alice 收到：开始处理：hi",
            "从 alice 收到：已定位输入框问题，保留现有协议",
        ] {
            assert!(!room
                .iter()
                .any(|h| matches!(h, Hist::Sys { text, .. } if text == expected)));
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn private_milestone_never_becomes_a_room_notice() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let mut c = Conn::join(hub.addr, "cara").await;
        let _ = until(&mut c, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut c, |m| matches!(m, ServerMsg::Presence { .. })).await;
        a.send(&ClientMsg::Dm {
            to: "bob".into(),
            text: "私密任务".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        for (phase, text) in [(Phase::Note, "私密进展"), (Phase::Done, "私密结果")] {
            b.send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                // 以 Job 上的频道为准，不能借进度更改频道。
                scope: Scope::Room,
                asker: "cara".into(),
                to: None,
                phase,
                text: text.into(),
            })
            .await;
        }
        let _ = until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(timeout(Duration::from_millis(200), c.recv()).await.is_err());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn rename_updates_presence() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Rename { name: "ada".into() }).await;
        let renamed = until(&mut a, |m| matches!(m, ServerMsg::Name { .. })).await;
        assert!(matches!(renamed, ServerMsg::Name { name } if name == "ada"));
        let peers = until(&mut a, |m| matches!(m, ServerMsg::Presence { .. })).await;
        assert!(
            matches!(peers, ServerMsg::Presence { peers, .. } if peers == vec!["ada".to_string()])
        );
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn done_promotes_queued_job() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "one".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        a.send(&ClientMsg::Say {
            runner: None,
            text: "two".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        assert!(!saw_job(&mut a).await, "second job should stay queued");
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "pong".into(),
        })
        .await;
        let next = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(next, ServerMsg::Job { text, .. } if text == "two"));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn second_ask_waits_for_stop() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "one".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        a.send(&ClientMsg::Say {
            runner: None,
            text: "two".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        assert!(!saw_job(&mut a).await, "queued job launched early");
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Error,
            text: STOPPED.into(),
        })
        .await;
        let err = until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Error,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(err, ServerMsg::Prog { text, .. } if text == STOPPED));
        assert!(!saw_job(&mut a).await, "stop did not clear the queue");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn rumi_second_runs_beside_first_and_reports() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "yong").await;
        let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Grant {
                name: "bob".into(),
                on: true,
            })
            .await;
        let _ = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已授权")),
        )
        .await;

        bob.send(&ClientMsg::Say {
            text: "改一下光标".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        let first = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, prior, .. } = first else {
            unreachable!()
        };
        assert!(prior.is_empty(), "{prior}");
        owner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: "bob".into(),
                to: None,
                phase: Phase::Thinking,
                text: "正在改编辑器中".into(),
            })
            .await;
        let _ = until(&mut bob, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Thinking,
                    text,
                    ..
                } if text.contains("正在改编辑器中")
            )
        })
        .await;

        bob.send(&ClientMsg::Say {
            text: "停".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        let second = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        match second {
            ServerMsg::Job { text, prior, .. } => {
                assert_eq!(text, "停");
                assert!(prior.contains("正在改编辑器中"), "{prior}");
                assert!(prior.contains("改一下光标"), "{prior}");
            }
            _ => unreachable!(),
        }
        let note = until(
            &mut bob,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("前一段走到")),
        )
        .await;
        assert!(matches!(note, ServerMsg::Sys { text, .. } if text.contains("正在改编辑器中")));

        bob.send(&ClientMsg::Say {
            text: "再来".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        assert!(!saw_job(&mut owner).await, "third rumi job launched");
        let wait = until(
            &mut bob,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("先排队")),
        )
        .await;
        assert!(matches!(wait, ServerMsg::Sys { text, .. } if text.starts_with("bob")));
        hub.shutdown().await;
    }

    async fn saw_job(conn: &mut Conn) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            match timeout(left, conn.recv()).await {
                Ok(ServerMsg::Job { .. }) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    }

    #[tokio::test]
    async fn disconnect_drops_job_retry_needs_new_say() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Thinking,
            text: "思考中".into(),
        })
        .await;
        let _ = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Thinking,
                    ..
                }
            )
        })
        .await;
        drop(a);
        let cancelled = until(&mut b, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Error, text, .. } if text == "断线取消")
        })
        .await;
        assert!(matches!(cancelled, ServerMsg::Prog { job_id: id, .. } if id == job_id));
        let left = until(
            &mut b,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("离开")),
        )
        .await;
        assert!(matches!(left, ServerMsg::Sys { text, .. } if text.starts_with("alice 离开")));
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "还在".into(),
        })
        .await;
        assert!(no_done(&mut b).await, "old job id must not complete");
        a.send(&ClientMsg::Say {
            runner: None,
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let again = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id: fresh, .. } = again else {
            unreachable!()
        };
        assert_ne!(fresh, job_id);
        a.send(&ClientMsg::Prog {
            job_id: fresh,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "新的".into(),
        })
        .await;
        let done = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "新的"));
        hub.shutdown().await;
    }

    async fn no_done(conn: &mut Conn) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            match timeout(left, conn.recv()).await {
                Ok(ServerMsg::Prog {
                    phase: Phase::Done, ..
                }) => return false,
                Ok(_) => {}
                Err(_) => return true,
            }
        }
    }

    #[tokio::test]
    async fn unknown_phase_does_not_drop() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let body = br#"{"t":"prog","job_id":"x","scope":"room","asker":"alice","to":null,"phase":"nope","text":"x"}"#;
        let mut frame = Vec::with_capacity(4 + body.len());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(body);
        crate::wire::write_frame(&mut a.w, &frame).await.unwrap();
        a.send(&ClientMsg::Say {
            runner: None,
            text: "还在".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        let _ = until(
            &mut a,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "还在"),
        )
        .await;
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn hist_survives_restart() {
        let dir = scratch();
        {
            let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
                .await
                .unwrap();
            let mut a = Conn::join(hub.addr, "alice").await;
            let mut b = Conn::join(hub.addr, "bob").await;
            let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
            let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
            a.send(&ClientMsg::Say {
                runner: None,
                text: "记住".into(),
                ask: false,
                id: String::new(),
            })
            .await;
            let _ = until(
                &mut b,
                |m| matches!(m, ServerMsg::Msg { text, .. } if text == "记住"),
            )
            .await;
            a.send(&ClientMsg::Dm {
                to: "bob".into(),
                text: "悄悄".into(),
                ask: false,
                id: String::new(),
            })
            .await;
            let _ = until(
                &mut b,
                |m| matches!(m, ServerMsg::Msg { text, .. } if text == "悄悄"),
            )
            .await;
            hub.shutdown().await;
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
        let mut b = Conn::join(hub.addr, "bob").await;
        let ok = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let ServerMsg::Ok { room, dm, .. } = ok else {
            unreachable!()
        };
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text == "记住")));
        assert!(dm
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text == "悄悄")));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn compact_keeps_history_new_messages_and_private_context_across_restart() {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::enter(hub.addr, "alice", true, false).await;
        let mut b = Conn::enter(hub.addr, "bob", true, false).await;
        until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            text: "你好，重复闲聊".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;
        a.send(&ClientMsg::Dm {
            to: "bob".into(),
            text: "私密任务：核对账单".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Msg {
                    scope: Scope::Dm,
                    ..
                }
            )
        })
        .await;
        a.send(&ClientMsg::Say {
            text: "修复登录；验收登录测试".into(),
            ask: true,
            runner: None,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        a.send(&ClientMsg::Prog {
            job_id: job_id.clone(), scope: Scope::Room, asker: "alice".into(), to: None,
            phase: Phase::Done, text: "缺少复现地址\nRUMI_LOOP {\"decision\":\"blocked\",\"kind\":\"task\",\"reason\":\"缺少复现地址\"}".into(),
        }).await;
        until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
        crate::jobs::persist_meta(
            &dir,
            "root-login",
            "alice",
            "alice",
            "continue",
            "原任务：登录修复；原始验收标准：回归登录测试",
            "",
            now_ms(),
            "",
            1,
            "task",
            "room",
        );
        crate::jobs::persist_meta(
            &dir,
            &job_id,
            "",
            "",
            "blocked",
            "",
            "",
            now_ms(),
            "root-login",
            2,
            "task",
            "room",
        );

        a.send(&ClientMsg::Compact { to: None }).await;
        let ServerMsg::Compact { id, prompt } =
            until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
        else {
            unreachable!()
        };
        assert!(prompt.contains("重复闲聊"));
        assert!(prompt.contains(&job_id));
        assert!(prompt.contains("修复登录；验收登录测试"));
        assert!(prompt.contains("原始验收标准：回归登录测试"));
        assert!(!prompt.contains("私密任务"));
        let chat_before = std::fs::read(dir.join("log/chat")).unwrap();
        let jobs_before = std::fs::read(dir.join("log/jobs")).unwrap();
        a.send(&ClientMsg::CompactResult {
            id,
            summary: "登录修复：blocked；缺复现地址；验收登录测试".into(),
            error: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
        assert_eq!(std::fs::read(dir.join("log/chat")).unwrap(), chat_before);
        assert_eq!(std::fs::read(dir.join("log/jobs")).unwrap(), jobs_before);
        a.send(&ClientMsg::Compact { to: None }).await;
        let ServerMsg::Compact { id, prompt } =
            until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
        else {
            unreachable!()
        };
        assert!(prompt.contains("登录修复：blocked"));
        assert!(!prompt.contains("重复闲聊"));
        a.send(&ClientMsg::Say {
            text: "压缩期间的新消息".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        until(
            &mut a,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "压缩期间的新消息"),
        )
        .await;
        let summary = format!("{}登录仍待复现；验收登录测试", "已验证；".repeat(700));
        a.send(&ClientMsg::CompactResult {
            id,
            summary: summary.clone(),
            error: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;

        a.send(&ClientMsg::Compact {
            to: Some("bob".into()),
        })
        .await;
        let ServerMsg::Compact { id, prompt } =
            until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
        else {
            unreachable!()
        };
        assert!(prompt.contains("私密任务"));
        assert!(!prompt.contains("登录"));
        a.send(&ClientMsg::CompactResult {
            id,
            summary: "私密账单待核对".into(),
            error: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
        let mut again = Conn::join(hub.addr, "observer").await;
        let ServerMsg::Ok { room, dm, .. } =
            until(&mut again, |m| matches!(m, ServerMsg::Ok { .. })).await
        else {
            unreachable!()
        };
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text.contains("重复闲聊"))));
        assert!(dm.is_empty());
        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::enter(hub.addr, "alice", true, false).await;
        let mut b = Conn::enter(hub.addr, "bob", true, false).await;
        let ServerMsg::Ok { dm, .. } = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await
        else {
            unreachable!()
        };
        assert!(dm
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text.contains("私密任务"))));
        until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        b.send(&ClientMsg::Say {
            text: "继续".into(),
            ask: true,
            runner: None,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { transcript, .. } =
            until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(transcript
            .iter()
            .any(|line| line.from == crate::compact::FROM && line.text == summary));
        assert!(transcript
            .iter()
            .any(|line| line.text == "压缩期间的新消息"));
        assert!(transcript
            .iter()
            .all(|line| !line.text.contains("重复闲聊") && !line.text.contains("私密")));
        b.send(&ClientMsg::Dm {
            to: "alice".into(),
            text: "继续私信".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { transcript, .. } = until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Job {
                    scope: Scope::Dm,
                    ..
                }
            )
        })
        .await
        else {
            unreachable!()
        };
        assert!(transcript.iter().any(|line| line.text == "私密账单待核对"));
        assert!(transcript
            .iter()
            .all(|line| !line.text.contains("登录") && !line.text.contains("私密任务")));
        a.send(&ClientMsg::Clear { to: None }).await;
        until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Cleared {
                    scope: Scope::Room,
                    ..
                }
            )
        })
        .await;
        let (_, _, contexts, _) = load_disk(&dir);
        assert!(!contexts.contains_key(""));
        assert!(contexts.contains_key(&pair("alice", "bob")));
        a.send(&ClientMsg::Clear {
            to: Some("bob".into()),
        })
        .await;
        until(&mut a, |m| {
            matches!(
                m,
                ServerMsg::Cleared {
                    scope: Scope::Dm,
                    ..
                }
            )
        })
        .await;
        assert!(load_disk(&dir).2.is_empty());
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn compact_can_remove_all_small_talk_without_restoring_it_on_the_next_turn() {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::enter(hub.addr, "alice", true, false).await;
        until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            text: "无关寒暄".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;
        a.send(&ClientMsg::Compact { to: None }).await;
        let ServerMsg::Compact { id, .. } =
            until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
        else {
            unreachable!()
        };
        a.send(&ClientMsg::CompactResult {
            id,
            summary: String::new(),
            error: String::new(),
        })
        .await;
        let result = until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
        assert!(matches!(result, ServerMsg::Compacted { chars: 0 }));
        a.send(&ClientMsg::Say {
            text: "新任务".into(),
            ask: true,
            runner: None,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { transcript, .. } =
            until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(transcript.iter().all(|line| line.text != "无关寒暄"));
        assert!(transcript
            .iter()
            .any(|line| line.from == crate::compact::FROM && line.text.is_empty()));
        assert_eq!(load_disk(&dir).2[""].summary, "");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn compact_rejects_failed_foreign_stale_and_unsaved_results() {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::enter(hub.addr, "alice", true, false).await;
        let mut b = Conn::enter(hub.addr, "bob", true, false).await;
        until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            text: "保留原始上下文".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;

        for mode in ["foreign", "failed", "disk", "clear"] {
            a.send(&ClientMsg::Compact { to: None }).await;
            let ServerMsg::Compact { id, prompt } =
                until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
            else {
                unreachable!()
            };
            assert!(prompt.contains("保留原始上下文"));
            assert!(!prompt.contains("不应保存"));
            if mode == "foreign" {
                b.send(&ClientMsg::CompactResult {
                    id: id.clone(),
                    summary: "非法替换".into(),
                    error: String::new(),
                })
                .await;
                let err = until(&mut b, |m| matches!(m, ServerMsg::Err { .. })).await;
                assert!(matches!(err, ServerMsg::Err { message } if message.contains("别人的")));
                b.send(&ClientMsg::Compact { to: None }).await;
                let err = until(&mut b, |m| matches!(m, ServerMsg::Err { .. })).await;
                assert!(matches!(err, ServerMsg::Err { message } if message.contains("正在压缩")));
            }
            if mode == "clear" {
                a.send(&ClientMsg::Clear { to: None }).await;
                until(&mut a, |m| matches!(m, ServerMsg::Cleared { .. })).await;
            }
            if mode == "disk" {
                std::fs::create_dir(dir.join("hist.json.tmp")).unwrap();
            }
            a.send(&ClientMsg::CompactResult {
                id,
                summary: "不应保存".into(),
                error: if mode == "failed" || mode == "foreign" {
                    "模型失败".into()
                } else {
                    String::new()
                },
            })
            .await;
            until(&mut a, |m| matches!(m, ServerMsg::Err { .. })).await;
            if mode == "disk" {
                std::fs::remove_dir(dir.join("hist.json.tmp")).unwrap();
            }
            assert!(load_disk(&dir).2.is_empty(), "{mode}");
        }
        a.send(&ClientMsg::Say {
            text: "重新开始".into(),
            ask: true,
            runner: None,
            id: String::new(),
        })
        .await;
        let ServerMsg::Job { transcript, .. } =
            until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(transcript
            .iter()
            .all(|line| line.from != crate::compact::FROM));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn clear_opens_a_fresh_column() {
        let dir = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "记住".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        let _ = until(
            &mut b,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "记住"),
        )
        .await;
        a.send(&ClientMsg::Dm {
            to: "bob".into(),
            text: "悄悄".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        let _ = until(
            &mut b,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "悄悄"),
        )
        .await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "在跑".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        a.send(&ClientMsg::Clear { to: None }).await;
        let cleared = until(&mut b, |m| matches!(m, ServerMsg::Cleared { .. })).await;
        assert!(matches!(
            cleared,
            ServerMsg::Cleared {
                scope: Scope::Room,
                ..
            }
        ));
        a.send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "不该留下".into(),
        })
        .await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "新的".into(),
            ask: true,
            id: String::new(),
        })
        .await;
        let next = until(
            &mut a,
            |m| matches!(m, ServerMsg::Job { text, .. } if text == "新的"),
        )
        .await;
        let ServerMsg::Job { transcript, .. } = next else {
            unreachable!()
        };
        assert!(
            transcript
                .iter()
                .all(|l| l.text != "记住" && l.text != "在跑"),
            "new column should not carry the old one: {transcript:?}"
        );
        a.send(&ClientMsg::Clear {
            to: Some("bob".into()),
        })
        .await;
        let dm_cleared = until(&mut b, |m| {
            matches!(
                m,
                ServerMsg::Cleared {
                    scope: Scope::Dm,
                    ..
                }
            )
        })
        .await;
        assert!(matches!(
            dm_cleared,
            ServerMsg::Cleared { ref a, ref b, .. } if a == "alice" && b == "bob"
        ));
        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
        let mut b = Conn::join(hub.addr, "bob").await;
        let ok = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let ServerMsg::Ok { room, dm, .. } = ok else {
            unreachable!()
        };
        assert!(room.iter().all(|h| !matches!(
            h,
            Hist::Msg { text, .. } | Hist::Prog { text, .. } if text == "记住" || text == "不该留下" || text == "在跑"
        )));
        assert!(room
            .iter()
            .any(|h| matches!(h, Hist::Msg { text, .. } if text == "新的")));
        assert!(dm
            .iter()
            .all(|h| !matches!(h, Hist::Msg { text, .. } if text == "悄悄")));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn agent_follows_mount_and_rename() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut mounted = Conn::enter(hub.addr, "alice", true, false).await;
        let ok = until(&mut mounted, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(ok, ServerMsg::Ok { agents, .. } if agents == vec!["alice".to_string()]));
        let mut plain = Conn::enter(hub.addr, "bob", false, false).await;
        let seen = until(&mut plain, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(
            matches!(seen, ServerMsg::Ok { agents, .. } if agents == vec!["alice".to_string()])
        );
        mounted
            .send(&ClientMsg::Rename { name: "ada".into() })
            .await;
        let _ = until(
            &mut plain,
            |m| matches!(m, ServerMsg::Presence { agents, .. } if *agents == ["ada".to_string()]),
        )
        .await;
        drop(mounted);
        let _ = until(
            &mut plain,
            |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.is_empty()),
        )
        .await;
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn mounted_agent_runs_on_owner() {
        let dir = scratch();
        write_duty(&dir, "coder", "看代码");
        write_duty(&dir, "scribe", "记一下");
        let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
        let mut owner = Conn::enter(hub.addr, "alice", true, false).await;
        let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        owner
            .send(&ClientMsg::Mount {
                name: "scribe".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        let _ = until(&mut bob, |m| {
            matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "scribe"))
        })
        .await;
        bob.send(&ClientMsg::Say {
            text: "@coder 看一下".into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
        bob.send(&ClientMsg::Say {
            text: "@scribe 记一下".into(),
            ask: true,
            runner: Some("scribe".into()),
            id: String::new(),
        })
        .await;
        let first = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
        )
        .await;
        let second = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "scribe"),
        )
        .await;
        let ServerMsg::Job {
            job_id,
            asker,
            duty,
            ..
        } = first
        else {
            panic!("coder job");
        };
        assert_eq!(asker, "bob");
        assert_eq!(duty, "看代码");
        let _ = second;
        owner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: "bob".into(),
                to: None,
                phase: Phase::Done,
                text: "看过了".into(),
            })
            .await;
        let done = until(&mut bob, |m| {
            matches!(m, ServerMsg::Prog { phase: Phase::Done, runner, .. } if runner == "coder")
        })
        .await;
        assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "看过了"));
        drop(owner);
        let _ = until(&mut bob, |m| {
            matches!(
                m,
                ServerMsg::Presence { peers, agents, .. }
                    if !peers.iter().any(|p| p == "alice") && agents.iter().any(|a| a == "coder")
            )
        })
        .await;
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn local_agent_router_dispatches_once_and_preserves_coordinator_fallbacks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _local = crate::local_intent::TEST_LOCK.lock().await;
        let dir = scratch();
        write_duty(&dir, "coder", "Rust 开发");
        write_duty(&dir, "scribe", "整理笔记");
        let choice = Arc::new(AtomicUsize::new(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/api/chat",
            axum::routing::post({
                let (choice, calls, started, release) = (
                    choice.clone(),
                    calls.clone(),
                    started.clone(),
                    release.clone(),
                );
                move |axum::Json(input): axum::Json<serde_json::Value>| {
                    let (choice, calls, started, release) = (
                        choice.clone(),
                        calls.clone(),
                        started.clone(),
                        release.clone(),
                    );
                    async move {
                        let data: serde_json::Value = serde_json::from_str(
                            input["messages"].as_array().unwrap().last().unwrap()["content"]
                                .as_str()
                                .unwrap(),
                        )
                        .unwrap();
                        assert_eq!(data["agents"][0]["name"], "coder");
                        assert!(data.get("history").is_none());
                        let choice = choice.load(Ordering::SeqCst);
                        calls.fetch_add(1, Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        let content = if choice == 99 {
                            "invalid".into()
                        } else {
                            serde_json::json!({"agent":choice}).to_string()
                        };
                        axum::Json(serde_json::json!({"message":{"content":content},"done":true}))
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = dir.join("local-intent.json");
        std::fs::write(
            &config,
            serde_json::json!({"model":"test","address":address}).to_string(),
        )
        .unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "alice").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        for name in ["coder", "scribe"] {
            owner
                .send(&ClientMsg::Mount {
                    name: name.into(),
                    on: true,
                    cwd: None,
                    context: None,
                })
                .await;
        }
        until(&mut bob, |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "scribe"))).await;

        async fn complete(owner: &mut Conn, bob: &mut Conn, job: ServerMsg) {
            let ServerMsg::Job { job_id, .. } = job else {
                panic!("expected job")
            };
            owner
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker: "bob".into(),
                    to: None,
                    phase: Phase::Done,
                    text: "已回复".into(),
                })
                .await;
            until(bob, |m| matches!(m, ServerMsg::Prog { job_id:id, phase:Phase::Done, .. } if id == &job_id)).await;
        }
        for selected in [1, 0, 3, 99] {
            choice.store(selected, Ordering::SeqCst);
            bob.send(&ClientMsg::Say {
                text: "修复 Rust 编译错误".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
            timeout(Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            if selected == 1 {
                owner
                    .send(&ClientMsg::Ready {
                        name: "coder".into(),
                        on: true,
                    })
                    .await;
                until(&mut bob, |m| matches!(m, ServerMsg::Presence { backends, .. } if backends.iter().any(|b| b.name == "coder" && b.state == "ready"))).await;
            }
            release.notify_one();
            let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
            assert!(
                matches!(&job, ServerMsg::Job { rumi, voice, edit:false, asker, text, .. }
                if *rumi == (selected != 1) && voice == if selected == 1 { "coder" } else { "" }
                    && asker == "bob" && text == "修复 Rust 编译错误")
            );
            if selected == 1 {
                let before = calls.load(Ordering::SeqCst);
                bob.send(&ClientMsg::Say {
                    text: "帮我检查项目依赖".into(),
                    ask: true,
                    runner: Some(RUMI.into()),
                    id: String::new(),
                })
                .await;
                let followup = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
                assert!(matches!(&followup, ServerMsg::Job { rumi: true, .. }));
                complete(&mut owner, &mut bob, followup).await;
                assert_eq!(calls.load(Ordering::SeqCst), before);
            }
            complete(&mut owner, &mut bob, job).await;
        }
        let before = calls.load(Ordering::SeqCst);
        for (text, runner, expected_rumi) in [
            ("@scribe 整理笔记", "scribe", false),
            ("@rumi 看一下", RUMI, true),
            ("继续", RUMI, true),
        ] {
            bob.send(&ClientMsg::Say {
                text: text.into(),
                ask: true,
                runner: Some(runner.into()),
                id: String::new(),
            })
            .await;
            let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
            assert!(matches!(&job, ServerMsg::Job { rumi, .. } if *rumi == expected_rumi));
            complete(&mut owner, &mut bob, job).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), before);

        choice.store(1, Ordering::SeqCst);
        bob.send(&ClientMsg::Say {
            text: "修复 Rust 生命周期".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: false,
                cwd: None,
                context: None,
            })
            .await;
        until(&mut bob, |m| matches!(m, ServerMsg::Presence { agents, .. } if !agents.iter().any(|a| a == "coder"))).await;
        release.notify_one();
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(&job, ServerMsg::Job { rumi: true, .. }));
        complete(&mut owner, &mut bob, job).await;
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        until(&mut bob, |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder"))).await;

        bob.send(&ClientMsg::Say {
            text: "清空前尚未分派的 Rust 请求".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        owner.send(&ClientMsg::Clear { to: None }).await;
        until(&mut owner, |m| {
            matches!(
                m,
                ServerMsg::Cleared {
                    scope: Scope::Room,
                    ..
                }
            )
        })
        .await;
        release.notify_one();
        bob.send(&ClientMsg::Say {
            text: "清空后的同步点".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
        loop {
            let msg = owner.recv().await;
            assert!(!matches!(msg, ServerMsg::Job { .. }), "{msg:?}");
            if matches!(msg, ServerMsg::Msg { text, .. } if text == "清空后的同步点") {
                break;
            }
        }
        std::fs::write(
            &config,
            serde_json::json!({"model":"test","address":address,"timeout_ms":100}).to_string(),
        )
        .unwrap();
        bob.send(&ClientMsg::Say {
            text: "修复 Rust 超时问题".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(&job, ServerMsg::Job { rumi: true, .. }));
        release.notify_one();
        complete(&mut owner, &mut bob, job).await;
        let errors = std::fs::read_to_string(dir.join("error.log")).unwrap();
        assert!(errors.contains("本地 agent 分派回退 rumi"));
        assert!(errors.contains("候选或任务状态已变化"));
        server.abort();
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn mounted_agent_persists_across_restart() {
        let dir = scratch();
        write_duty(&dir, "coder", "修代码");
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
        let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        let _ = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 coder")),
        )
        .await;
        drop(owner);
        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut bob = Conn::join(hub.addr, "bob").await;
        let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            seen,
            ServerMsg::Ok { agents, .. } if agents.iter().any(|a| a == "coder")
        ));
        let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
        let back = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            back,
            ServerMsg::Ok { owned, .. } if owned == vec!["coder".to_string()]
        ));
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: false,
                cwd: None,
                context: None,
            })
            .await;
        let _ = until(
            &mut bob,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已卸下")),
        )
        .await;
        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
        let mut bob = Conn::join(hub.addr, "bob").await;
        let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            seen,
            ServerMsg::Ok { agents, .. } if !agents.iter().any(|a| a == "coder")
        ));
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn agent_counts_only_when_json_and_md_match() {
        let dir = scratch();
        write_duty(&dir, "stray", "没在清单里");
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
        let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        let _ = until(
            &mut bob,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 coder")),
        )
        .await;
        let seen = until(&mut bob, |m| matches!(m, ServerMsg::Presence { .. })).await;
        assert!(matches!(
            seen,
            ServerMsg::Presence { agents, .. }
                if !agents.iter().any(|a| a == "coder" || a == "stray")
        ));
        let saved = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(saved.contains("coder"), "{saved}");
        hub.shutdown().await;

        write_duty(&dir, "coder", "修代码");
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
        let back = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            back,
            ServerMsg::Ok { agents, owned, .. }
                if agents.iter().any(|a| a == "coder") && owned == vec!["coder".to_string()]
        ));
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        bob.send(&ClientMsg::Say {
            text: "@coder 看一下".into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
        let job = until(
            &mut owner,
            |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
        )
        .await;
        assert!(matches!(job, ServerMsg::Job { duty, .. } if duty == "修代码"));
        hub.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    fn backend_state(msg: &ServerMsg, name: &str) -> Option<String> {
        let rows = match msg {
            ServerMsg::Ok { backends, .. } | ServerMsg::Presence { backends, .. } => backends,
            _ => return None,
        };
        rows.iter()
            .find(|row| row.name == name)
            .map(|row| row.state.clone())
    }

    #[tokio::test]
    async fn named_backends_report_ready_and_skip_away_owners() {
        let dir = scratch();
        write_duty(&dir, "coder", "看代码");
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut alice = Conn::enter(hub.addr, "alice", true, false).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Mount {
                name: "coder".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        let mounted = until(&mut bob, |m| {
            backend_state(m, "coder").as_deref() == Some("online")
        })
        .await;
        assert_eq!(backend_state(&mounted, "coder").as_deref(), Some("online"));
        assert!(matches!(
            &mounted,
            ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder")
        ));
        alice
            .send(&ClientMsg::Ready {
                name: "coder".into(),
                on: true,
            })
            .await;
        let ready = until(&mut bob, |m| {
            backend_state(m, "coder").as_deref() == Some("ready")
        })
        .await;
        assert_eq!(backend_state(&ready, "alice").as_deref(), Some("ready"));

        bob.send(&ClientMsg::Ready {
            name: "coder".into(),
            on: false,
        })
        .await;
        let denied = until(&mut bob, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(denied, ServerMsg::Err { message } if message == "不是你挂的"));

        let mut ghost = Conn::ghost(hub.addr).await;
        let seen = until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let ServerMsg::Ok { agents, .. } = &seen else {
            panic!("{seen:?}");
        };
        assert!(agents.iter().any(|a| a == "alice"));
        assert!(agents.iter().any(|a| a == "coder"));
        ghost
            .send(&ClientMsg::Assign {
                text: "看一下".into(),
                runner: None,
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(err, ServerMsg::Err { message } if message.contains("多个 runner")));

        drop(alice);
        let away = until(&mut bob, |m| {
            backend_state(m, "coder").as_deref() == Some("mounted")
        })
        .await;
        assert!(matches!(
            &away,
            ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder")
        ));
        let mut ghost = Conn::ghost(hub.addr).await;
        let _ = until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
        ghost
            .send(&ClientMsg::Assign {
                text: "看一下".into(),
                runner: Some("coder".into()),
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(err, ServerMsg::Err { message } if message == "coder 已挂，主人不在"));
        ghost
            .send(&ClientMsg::Assign {
                text: "看一下".into(),
                runner: None,
                from: Some("Grok Bot".into()),
                to: None,
                loop_on: None,
                loop_max: None,
            })
            .await;
        let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
        assert!(matches!(err, ServerMsg::Err { message } if message == "coder 已挂，主人不在"));
        hub.shutdown().await;

        let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
        let mut bob = Conn::join(hub.addr, "bob").await;
        let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert_eq!(backend_state(&seen, "coder").as_deref(), Some("mounted"));
        let mut alice = Conn::enter(hub.addr, "alice", true, false).await;
        let back = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            back,
            ServerMsg::Ok { ref owned, .. } if owned.as_slice() == ["coder".to_string()]
        ));
        assert_eq!(backend_state(&back, "coder").as_deref(), Some("online"));
        hub.shutdown().await;
    }

    fn place_of(msg: &ServerMsg, name: &str) -> Option<(String, String)> {
        let rows = match msg {
            ServerMsg::Ok { backends, .. } | ServerMsg::Presence { backends, .. } => backends,
            _ => return None,
        };
        rows.iter()
            .find(|row| row.name == name)
            .map(|row| (row.cwd.clone(), row.context.clone()))
    }

    #[tokio::test]
    async fn mounted_place_survives_restart_and_stays_out_of_the_room() {
        let dir = scratch();
        let work = dir.join("max-restaurant");
        let role = dir.join("role.md");
        std::fs::create_dir_all(&work).unwrap();
        let secret = "SECRET_ROLE_BODY 餐厅角色正文";
        std::fs::write(&role, secret).unwrap();
        std::fs::write(
            dir.join("agents.json"),
            r#"[{"name":"max-bridge","owner":"alice"}]"#,
        )
        .unwrap();
        write_duty(&dir, "max-bridge", "桥");
        write_duty(&dir, "max-restaurant", "餐厅");
        let cwd = std::fs::canonicalize(&work).unwrap().display().to_string();
        let context = std::fs::canonicalize(&role).unwrap().display().to_string();

        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut alice = Conn::enter(hub.addr, "alice", false, false).await;
        let seen = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            &seen,
            ServerMsg::Ok { owned, .. } if owned.as_slice() == ["max-bridge".to_string()]
        ));
        assert_eq!(
            place_of(&seen, "max-bridge"),
            Some((String::new(), String::new()))
        );
        alice
            .send(&ClientMsg::Mount {
                name: "max-restaurant".into(),
                on: true,
                cwd: Some(cwd.clone()),
                context: Some(context.clone()),
            })
            .await;
        let note = until(
            &mut alice,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 max-restaurant")),
        )
        .await;
        let ServerMsg::Sys { text, .. } = &note else {
            panic!("{note:?}");
        };
        assert!(
            text.contains(&crate::short_path(std::path::Path::new(&cwd))),
            "{text}"
        );
        assert!(text.contains("上下文"), "{text}");
        assert!(!text.contains(secret), "{text}");
        drop(alice);
        hub.shutdown().await;

        let saved = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(saved.contains("max-bridge"), "{saved}");
        assert!(saved.contains("max-restaurant"), "{saved}");
        assert!(saved.contains(&cwd), "{saved}");
        assert!(saved.contains(&context), "{saved}");
        assert!(!saved.contains(secret), "{saved}");

        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut alice = Conn::enter(hub.addr, "alice", false, false).await;
        let back = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(
            &back,
            ServerMsg::Ok { owned, .. } if owned.iter().any(|n| n == "max-bridge")
                && owned.iter().any(|n| n == "max-restaurant")
        ));
        assert_eq!(
            place_of(&back, "max-restaurant"),
            Some((cwd.clone(), context.clone()))
        );
        assert_eq!(
            place_of(&back, "max-bridge"),
            Some((String::new(), String::new()))
        );
        if let ServerMsg::Ok { room, .. } = &back {
            assert!(room.iter().all(|item| match item {
                Hist::Sys { text, .. } | Hist::Msg { text, .. } => !text.contains(secret),
                Hist::Prog { text, .. } => !text.contains(secret),
            }));
        }
        alice
            .send(&ClientMsg::Mount {
                name: "max-restaurant".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        alice
            .send(&ClientMsg::Ready {
                name: "max-restaurant".into(),
                on: true,
            })
            .await;
        let _ = until(&mut alice, |m| {
            backend_state(m, "max-restaurant").as_deref() == Some("ready")
        })
        .await;
        let still = std::fs::read_to_string(dir.join("agents.json")).unwrap();
        assert!(still.contains(&cwd), "{still}");
        assert!(still.contains(&context), "{still}");
        assert!(!still.contains(secret), "{still}");
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn corrupt_hist_does_not_stick() {
        let dir = scratch();
        std::fs::write(dir.join("hist.json"), b"not-json").unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let ok = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        assert!(matches!(ok, ServerMsg::Ok { room, .. } if room.is_empty()));
        assert!(dir.join("hist.json.bak").is_file());
        hub.shutdown().await;
    }

    #[test]
    fn abnormal_leave_names_the_log() {
        let dir = scratch();
        let text = leave_text(&dir, "bob", Some("写出失败 (reset)"));
        assert!(text.starts_with("bob 离开: 写出失败 (reset) · "), "{text}");
        assert!(text.contains("error.log"), "{text}");
        assert_eq!(leave_text(&dir, "bob", None), "bob 离开");
        let log = std::fs::read_to_string(dir.join("error.log")).unwrap();
        assert!(log.contains("bob 离开: 写出失败 (reset)"), "{log}");
    }

    #[test]
    fn outbox_drops_old_prog_not_the_peer() {
        let out = Outbox::new();
        for i in 0..1000 {
            out.push(
                bytes::Bytes::from(vec![1u8; 8]),
                Some(format!("j{i}")),
                true,
            )
            .unwrap();
        }
        out.push(bytes::Bytes::from_static(b"durable"), None, false)
            .unwrap();
        assert!(out
            .push(bytes::Bytes::from_static(b"still"), None, false)
            .is_ok());
        let n = out.inner.lock().unwrap().q.len();
        assert!(n <= PROG_KEEP + 2, "queued {n}");
    }

    #[test]
    fn outbox_soft_cap_drops_notes_keeps_durable() {
        let out = Outbox::new();
        out.push(bytes::Bytes::from_static(b"sys"), None, false)
            .unwrap();
        for i in 0..200u16 {
            out.push(bytes::Bytes::from(i.to_le_bytes().to_vec()), None, true)
                .unwrap();
        }
        out.push(bytes::Bytes::from_static(b"msg"), None, false)
            .unwrap();
        let q = &out.inner.lock().unwrap().q;
        let notes = q.iter().filter(|i| i.droppable).count();
        assert!(notes <= OUT_SOFT, "{notes}");
        assert!(q.iter().any(|i| i.frame.as_ref() == b"sys"));
        assert!(q.iter().any(|i| i.frame.as_ref() == b"msg"));
    }

    #[test]
    fn transient_write_is_retried_not_fatal() {
        assert!(write_transient(&std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "x"
        )));
        assert!(write_transient(&std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "x"
        )));
        assert!(write_transient(&std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "x"
        )));
        assert!(!write_transient(&std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "x"
        )));
        assert!(!write_transient(&std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "x"
        )));
    }

    #[tokio::test]
    async fn prog_flood_does_not_drop_peer() {
        let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
            .await
            .unwrap();
        let mut alice = Conn::join(hub.addr, "alice").await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Say {
                runner: None,
                text: "hi".into(),
                ask: true,
                id: String::new(),
            })
            .await;
        let job = until(&mut alice, |m| matches!(m, ServerMsg::Job { .. })).await;
        let ServerMsg::Job { job_id, .. } = job else {
            unreachable!()
        };
        let blob = "x".repeat(4096);
        for _ in 0..300 {
            alice
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Streaming,
                    text: blob.clone(),
                })
                .await;
        }
        let mut carol = Conn::join(hub.addr, "carol").await;
        let ok = until(&mut carol, |m| matches!(m, ServerMsg::Ok { .. })).await;
        match ok {
            ServerMsg::Ok { peers, .. } => {
                assert!(peers.iter().any(|p| p == "bob"), "{peers:?}");
                assert!(peers.iter().any(|p| p == "alice"), "{peers:?}");
            }
            _ => unreachable!(),
        }
        alice
            .send(&ClientMsg::Say {
                runner: None,
                text: "还在".into(),
                ask: false,
                id: String::new(),
            })
            .await;
        let saw = timeout(Duration::from_secs(3), async {
            loop {
                let msg: ServerMsg = read_msg(&mut bob.r).await.expect("bob dropped");
                if matches!(msg, ServerMsg::Msg { text, .. } if text == "还在") {
                    return true;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(saw, "durable msg dropped");
        hub.shutdown().await;
    }
}
