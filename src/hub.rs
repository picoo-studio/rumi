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
}

impl AskFlags {
    fn task(watch: Option<String>) -> Self {
        Self {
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
        }
    }
}

struct Job {
    id: String,
    scope: Scope,
    asker: String,
    runner: String,
    /// Client that actually runs the job. Empty means runner is that client.
    host: String,
    to: Option<String>,
    text: String,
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
    jobs: HashMap<String, Job>,
    data: PathBuf,
    seq: u64,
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
    let (room, dms) = load_disk(&data);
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
        jobs: HashMap::new(),
        data,
        seq: 1,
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
                    Ok(m) => {
                        let mut h = hub.lock().await;
                        if seat.is_none() {
                            match h.join(&out, m) {
                                Ok(joined) => seat = Some(joined),
                                Err(message) => {
                                    let _ = deliver(&out, &ServerMsg::Err { message });
                                    break;
                                }
                            }
                            continue;
                        }
                        let (who, gen) = seat.clone().unwrap_or_default();
                        let next = h.on_client(&who, m);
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

    fn join(&mut self, tx: &Outbox, msg: ClientMsg) -> Result<(String, u64), String> {
        let ClientMsg::Join {
            name,
            token,
            agent,
            editor,
            silent,
            device,
            client_kind,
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
        if !device.is_empty() {
            if let Some(key) = self.seat_key(&name, &device) {
                return self.takeover(tx, &key, &name, &device, client_kind, agent, editor);
            }
        }
        // The name key is the dispatch address. A second device only branches
        // off when that key is already held. Reclaiming a free name keeps
        // mounts and assign pointed at the same person.
        if self.clients.contains_key(&name) || (device.is_empty() && self.live(&name)) {
            if device.is_empty() {
                return Err("名字已被占用".into());
            }
            return self.join_extra(tx, &name, &device, client_kind, agent, editor);
        }
        self.join_primary(tx, &name, &device, client_kind, agent, editor)
    }

    fn seat_key(&self, person: &str, device: &str) -> Option<String> {
        self.seats.iter().find_map(|(key, seat)| {
            (seat.person == person && seat.device == device).then(|| key.clone())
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
            },
        );
        self.greet(tx, name, name, true, claimed)
    }

    /// Second live client of `name`. The name key stays with the first seat so
    /// dispatch and DMs keep their old address.
    fn join_extra(
        &mut self,
        tx: &Outbox,
        name: &str,
        device: &str,
        kind: ClientKind,
        agent: bool,
        editor: bool,
    ) -> Result<(String, u64), String> {
        let key = format!("/{name}/{device}");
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
            },
        );
        self.greet(tx, &key, name, true, claimed)
    }

    /// Same name and the same device label. Replace the socket. No new "进入".
    fn takeover(
        &mut self,
        tx: &Outbox,
        key: &str,
        name: &str,
        device: &str,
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
                | ClientMsg::Clear { .. } => {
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
                    }
                } else {
                    ClientMsg::Say {
                        text,
                        ask: true,
                        runner,
                    }
                };
                (msg, images)
            }
            msg => (msg, Vec::new()),
        };
        match msg {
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
            ClientMsg::Say { text, ask, runner } => {
                let text = text.trim().to_string();
                if text.is_empty() {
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
                let id = nid();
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
                        id,
                        scope: Scope::Room,
                        from: who.clone(),
                        to: None,
                        text: shown,
                        ts,
                    },
                    None,
                );
                let addressed = ask.then_some(if rumi_edit { RUMI } else { runner.as_str() });
                self.wake_tasks(&who, &text, addressed);
                if rumi_edit {
                    self.start_rumi(&who, text, images);
                } else if ask {
                    let mut flags = AskFlags::task(None);
                    flags.images = images;
                    let text = self.resume_context(&who, &runner, text, &mut flags);
                    self.assign(&runner, Scope::Room, &who, None, text, flags);
                }
            }
            ClientMsg::Dm { to, text, ask } => {
                let to = to.trim().to_string();
                let text = text.trim().to_string();
                if to.is_empty() || text.is_empty() {
                    self.send_to(
                        name,
                        &ServerMsg::Err {
                            message: "用法 /dm 名字 内容".into(),
                        },
                    );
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
                let id = nid();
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
                    id,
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

    fn start_rumi(&mut self, asker: &str, text: String, images: Vec<Image>) {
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
        let text = self.resume_context(asker, RUMI, text, &mut flags);
        self.assign(RUMI, Scope::Room, asker, None, text, flags);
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
        crate::jobs::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &shown_runner(job),
            phase,
            &job.text,
            result,
            now_ms(),
            &job.parent,
            job.iter,
            if job.task { "task" } else { "" },
            if job.scope == Scope::Room {
                "room"
            } else {
                "dm"
            },
        );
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
        crate::job_loop::resume_task(&pending, &text)
    }

    fn wake_tasks(&mut self, asker: &str, update: &str, addressed: Option<&str>) {
        let mut runners = HashSet::new();
        for pending in crate::jobs::pending_tasks(&self.data, Some(asker)) {
            if addressed == Some(pending.runner.as_str())
                || !runners.insert(pending.runner.clone())
                || self.runner_host(&pending.runner).is_none()
            {
                continue;
            }
            let mut flags = AskFlags::task(None);
            flags.parent = pending.id.clone();
            flags.task = true;
            if crate::protocol::is_rumi(&pending.runner) {
                flags.edit = self.editors.contains(asker);
            }
            let text = crate::job_loop::resume_task(&pending, update);
            self.assign(&pending.runner, Scope::Room, asker, None, text, flags);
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
    ) {
        let editor;
        let runner = if crate::protocol::is_rumi(runner) {
            let Some(name) = self.runner_host(RUMI) else {
                self.send_to(
                    asker,
                    &ServerMsg::Err {
                        message: "rumi 的工作空间或 agent 描述不在线".into(),
                    },
                );
                return;
            };
            editor = name;
            flags.rumi = true;
            &editor
        } else {
            runner
        };
        let Some(host) = self.runner_host(runner) else {
            return;
        };
        let launch_now = self.can_launch(runner, flags.rumi);
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let continue_parent = flags.continue_of.clone();
        let continue_watch = flags.watch.clone();
        let rumi_flag = flags.rumi;
        self.jobs.insert(
            job_id.clone(),
            Job {
                id: job_id.clone(),
                scope,
                asker: asker.to_string(),
                runner: runner.to_string(),
                host,
                to,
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
            },
        );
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
    }

    /// rumi inflight, other inflight.
    fn open_slots(&self, runner: &str) -> (usize, usize) {
        let mut rumi = 0;
        let mut other = 0;
        for job in self.jobs.values() {
            if job.runner != runner || job.life != Life::Inflight {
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
        let voice = if host == runner || job.rumi {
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
        let transcript = self.transcript(scope, &asker, &runner);
        if let Some(job) = self.jobs.get_mut(id) {
            job.life = Life::Inflight;
        }
        if queued {
            self.remember_job(id, "inflight", "");
        }
        let prior = if rumi {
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
            text: format!(
                "当前：准备处理 {}",
                crate::copilot::one_line(&text)
            ),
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
                voice,
                prior,
                duty,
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
        let next = self
            .jobs
            .iter()
            .filter(|(_, j)| j.runner == runner && j.life == Life::Queued)
            .min_by_key(|(_, j)| j.seq)
            .map(|(id, j)| (id.clone(), j.rumi));
        let Some((id, rumi)) = next else {
            return;
        };
        if self.can_launch(runner, rumi) {
            self.launch(&id);
        }
    }

    fn emit_terminal(&mut self, job: &Job, phase: Phase, text: String) {
        self.archive(job, crate::jobs::phase_name(phase), &text);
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
        if stop {
            self.emit_terminal(&job, phase, text);
            // 还有一段 rumi 在跑时，不要把排队的也清掉。/stop 会把两段都停掉，最后一段再清。
            if self.open_slots(&runner).0 == 0 {
                self.drop_queued(&runner);
            }
            self.promote(&runner);
            return;
        }
        self.settle(job, phase, text);
    }

    fn settle(&mut self, mut job: Job, phase: Phase, full: String) {
        let marked = crate::job_loop::has_marker(&full);
        let verdict = crate::job_loop::review(&crate::job_loop::Input {
            failed: phase == Phase::Error,
            text: &full,
            loop_on: job.loop_on,
            iter: job.iter,
            max: job.loop_max,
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
                let shown = room_line(&full, "已完成");
                self.emit_terminal(&job, phase, shown);
                if phase == Phase::Done && job.scope == Scope::Room {
                    self.relay_answer(&job, &full);
                }
            }
            crate::job_loop::Verdict::Accept => {
                let shown = room_line(&full, "已验收");
                self.emit_terminal(&job, phase, shown.clone());
                if job.loop_on || job.task {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, &shown);
                }
                if !marked && phase == Phase::Done && job.scope == Scope::Room {
                    self.relay_answer(&job, &full);
                }
            }
            crate::job_loop::Verdict::Continue { task } => {
                let shown = room_line(&full, &task);
                self.emit_terminal(&job, phase, shown);
                self.spawn_continue(&job, &task, &full);
            }
            crate::job_loop::Verdict::Handoff { to, task } => {
                let shown = room_line(&full, &task);
                self.emit_terminal(&job, phase, shown);
                self.handoff(&job, &to, &task);
            }
            crate::job_loop::Verdict::Blocked { reason } => {
                let shown = room_line(&full, &reason);
                self.emit_terminal(&job, phase, shown);
                self.mark_blocked(&job, &reason);
            }
        }
        self.promote(&runner);
    }

    fn spawn_continue(&mut self, job: &Job, task: &str, full: &str) {
        if self.runner_host(&job.runner).is_none() {
            self.mark_blocked(job, "执行者不在，没法继续");
            return;
        }
        self.archive(job, "continue", "");
        let next =
            crate::job_loop::continuation_task(&job.text, task, full, job.iter.saturating_add(1));
        let mut flags = AskFlags::task(job.watch.clone());
        flags.edit = job.edit;
        flags.rumi = job.rumi;
        flags.relay_path = job.relay_path.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.parent = job.id.clone();
        flags.iter = job.iter.saturating_add(1);
        flags.task = job.task;
        flags.continue_of = Some(job.id.clone());
        self.assign(
            &job.runner,
            job.scope,
            &job.asker,
            job.to.clone(),
            next,
            flags,
        );
    }

    fn handoff(&mut self, job: &Job, to: &str, task: &str) {
        let Some(target) = canon_agent(to) else {
            self.mark_blocked(job, "交接目标无效");
            return;
        };
        let sender = shown_runner(job);
        if target == sender || job.relay_path.iter().any(|name| name == &target) {
            self.mark_blocked(job, "同一链路不重复调用 agent");
            return;
        }
        if self.runner_host(&target).is_none() {
            let why = crate::backends::offline_reason(&target, self.counts(&target));
            self.mark_blocked(job, &why);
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
        flags.loop_max = job.loop_max;
        flags.task = job.task;
        self.assign(&target, Scope::Room, &sender, None, task.to_string(), flags);
    }

    fn mark_blocked(&mut self, job: &Job, reason: &str) {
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

    fn relay_answer(&mut self, job: &Job, text: &str) {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return;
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
            return;
        };
        let sender = shown_runner(job);
        if body.is_empty() || target == sender {
            return;
        }
        if job.relay_path.contains(&target) {
            self.note(&format!(
                "{sender} → {target} 未派发：同一链路不重复调用 agent。"
            ));
            return;
        }
        if self.runner_host(&target).is_none() {
            self.note(&format!(
                "{sender} → {target} 未派发：{}",
                crate::backends::offline_reason(&target, self.counts(&target))
            ));
            return;
        }
        let mut relay_path = job.relay_path.clone();
        relay_path.push(sender.clone());
        let mut flags = AskFlags::task(None);
        flags.relay_path = relay_path;
        flags.parent = job.id.clone();
        flags.loop_on = job.loop_on;
        flags.loop_max = job.loop_max;
        flags.task = job.task;
        self.note(&dispatch_notice(&sender, body));
        self.assign(&target, Scope::Room, &sender, None, body.to_string(), flags);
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
        self.room.clear();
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

    fn drop_cleared_jobs(&mut self, scope: Scope, a: &str, b: &str) {
        if scope == Scope::Room {
            for pending in crate::jobs::pending_tasks(&self.data, None) {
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
        let ids: Vec<(String, String)> = self
            .jobs
            .iter()
            .filter(|(_, job)| job_matches_clear(job, scope, a, b))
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
        };
        let Ok(bytes) = serde_json::to_vec_pretty(&disk) else {
            return;
        };
        if std::fs::create_dir_all(&self.data).is_err() {
            return;
        }
        let tmp = self.data.join("hist.json.tmp");
        let path = self.data.join("hist.json");
        if std::fs::write(&tmp, bytes).is_err() {
            return;
        }
        let _ = std::fs::rename(&tmp, &path);
    }

    /// Last 8 settled lines. Live status and mid-flight notes are not fed back.
    fn transcript(&self, scope: Scope, asker: &str, runner: &str) -> Vec<Line> {
        let empty = VecDeque::new();
        let log: &VecDeque<Hist> = if scope == Scope::Room {
            &self.room
        } else {
            self.dms.get(&pair(asker, runner)).unwrap_or(&empty)
        };
        log.iter()
            .rev()
            .filter_map(hist_line)
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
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
}

#[derive(Serialize, Deserialize)]
struct DmLog {
    a: String,
    b: String,
    #[serde(default)]
    log: VecDeque<Hist>,
}

fn load_disk(dir: &Path) -> (VecDeque<Hist>, HashMap<String, VecDeque<Hist>>) {
    let path = dir.join("hist.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (VecDeque::new(), HashMap::new());
    };
    if text.trim().is_empty() {
        return (VecDeque::new(), HashMap::new());
    }
    let disk: Disk = match serde_json::from_str(&text) {
        Ok(disk) => disk,
        Err(_) => {
            let _ = std::fs::rename(&path, dir.join("hist.json.bak"));
            return (VecDeque::new(), HashMap::new());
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
    (room, dms)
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
            })
            .await;
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(job, ServerMsg::Job { voice, images, .. }
            if voice == "vision" && images == vec![image()]));
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pending_task_wakes_on_new_room_information_and_stops_after_acceptance() {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::edit(hub.addr, "coder").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "完成 TV 配置并验收".into(),
                ask: true,
                runner: Some("coder".into()),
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
                text: "缺预览入口\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"缺预览入口\"}"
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
            })
            .await;
        let ServerMsg::Job {
            job_id: resumed,
            text,
            ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(text.contains("完成 TV 配置并验收"), "{text}");
        assert!(text.contains("缺预览入口"), "{text}");
        assert!(text.contains(url), "{text}");
        assert!(text.contains("条件具备就继续执行"), "{text}");
        assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(resumed.clone()),
                limit: 1,
            },
        );
        assert_eq!(rows[0].parent, first);
        assert_eq!(rows[0].kind, "task");
        assert_eq!(rows[0].iter, 1);
        runner
            .send(&ClientMsg::Prog {
                job_id: resumed,
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: "TV 验收通过\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}".into(),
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
        assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
        asker
            .send(&ClientMsg::Say {
                text: "还有新消息".into(),
                ask: false,
                runner: None,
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
        let mut runner = Conn::edit(hub.addr, "coder").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "new address".into(),
                ask: true,
                runner: Some("coder".into()),
            })
            .await;
        let ServerMsg::Job { text, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(text.contains("original acceptance"), "{text}");
        assert!(text.contains("missing address"), "{text}");
        assert!(text.contains("new address"), "{text}");
        asker
            .send(&ClientMsg::Say {
                text: "another update".into(),
                ask: false,
                runner: None,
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
        assert_eq!(rows[0].parent, "prior");
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_wakeup_uses_newest_room_task_and_ignores_other_senders_and_dms() {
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
        let mut runner = Conn::edit(hub.addr, "coder").await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut bob = Conn::join(hub.addr, "bob").await;
        until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
        bob.send(&ClientMsg::Say {
            text: "someone else's update".into(),
            ask: false,
            runner: None,
        })
        .await;
        assert!(!saw_job(&mut runner).await);
        alice
            .send(&ClientMsg::Dm {
                to: "coder".into(),
                text: "private update".into(),
                ask: false,
            })
            .await;
        assert!(!saw_job(&mut runner).await);
        alice
            .send(&ClientMsg::Say {
                text: "new address".into(),
                ask: false,
                runner: None,
            })
            .await;
        let ServerMsg::Job { job_id, text, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(text.contains("newest-room"), "{text}");
        assert!(!text.contains("older"), "{text}");
        assert!(!text.contains("private update"), "{text}");
        assert!(text.contains("new address"), "{text}");
        assert!(!saw_job(&mut runner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id),
                limit: 1,
            },
        );
        assert_eq!(rows[0].parent, "newest-room");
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
            let ServerMsg::Job { job_id, text, .. } =
                until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            if loop_on {
                assert!(text.contains("original acceptance"), "{text}");
                assert!(text.contains("missing address"), "{text}");
                assert!(text.contains("new address"), "{text}");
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
                loop_max: Some(2),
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
            voice,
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
        assert!(text.contains("第 2 次"), "{text}");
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
            matches!(m, ServerMsg::Sys { text, .. } if text.contains("卡住了") && text.contains("迭代上限"))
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
        assert_eq!(last.phase, "blocked");
        assert_eq!(last.iter, 2);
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
        let mut runner = Conn::edit(hub.addr, "bob").await;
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
                    }
                } else {
                    ClientMsg::Dm {
                        to: "bob".into(),
                        text: "test".into(),
                        ask: true,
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
        })
        .await;
        bob.send(&ClientMsg::Say {
            text: "@scribe 记一下".into(),
            ask: true,
            runner: Some("scribe".into()),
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
        rows.iter().find(|row| row.name == name).map(|row| {
            (row.cwd.clone(), row.context.clone())
        })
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
        let note = until(&mut alice, |m| {
            matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 max-restaurant"))
        })
        .await;
        let ServerMsg::Sys { text, .. } = &note else {
            panic!("{note:?}");
        };
        assert!(text.contains(&crate::short_path(std::path::Path::new(&cwd))), "{text}");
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
