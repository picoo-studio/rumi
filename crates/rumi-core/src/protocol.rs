use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const RUMI: &str = "rumi-bot";

pub fn is_rumi(name: &str) -> bool {
    let name = if is_device_agent_target(name) {
        name.rsplit('/').next().unwrap_or(name)
    } else {
        name
    };
    matches!(name, RUMI | "rumi" | "copilot")
}

/// Old desktop retry captions are presentation, not a new task body.
/// Multiline replies are not retry captions: keep their quoted context intact.
pub fn replayed_text(text: &str) -> Option<&str> {
    let caption = text.strip_prefix("↩ ")?;
    if caption.contains('\n') {
        return None;
    }
    let (speaker, body) = caption
        .split_once('：')
        .or_else(|| caption.split_once(": "))?;
    if speaker.trim().is_empty() || speaker.chars().count() > 64 {
        return None;
    }
    Some(body)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Image {
    pub data: String,
    pub mime_type: String,
}

impl Image {
    pub fn from_png(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err("图片总大小不能超过 10 MiB".into());
        }
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("图片不是 PNG 格式".into());
        }
        Ok(Self {
            data: STANDARD.encode(bytes),
            mime_type: "image/png".into(),
        })
    }
}

pub fn validate_images(images: &[Image]) -> Result<(), String> {
    let mut total = 0usize;
    for image in images {
        if image.mime_type != "image/png" {
            return Err("只支持 PNG 图片".into());
        }
        if image.data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err("图片总大小不能超过 10 MiB".into());
        }
        let bytes = STANDARD
            .decode(&image.data)
            .map_err(|_| "图片 Base64 数据无效")?;
        total += bytes.len();
        if total > MAX_IMAGE_BYTES {
            return Err("图片总大小不能超过 10 MiB".into());
        }
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("图片不是 PNG 格式".into());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Room,
    Dm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Thinking,
    Streaming,
    Replace,
    /// Runner progress and plan. Updates the live task, never a chat/history line.
    Note,
    /// Legacy. The hub does not fan this out. Not a minute beat and not a chat line.
    Pulse,
    Done,
    Error,
    /// 闭环验收。只给等待的派发方，不进房间正文。
    Accepted,
    /// 闭环停下，等人。
    Blocked,
    /// 交给另一个 agent。本任务结束。
    Handoff,
    /// 同一条链的下一棒。`text` 是新 job id。只给等待的派发方。
    Continue,
    /// 这版不认识的阶段。忽略，不断线。
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Line {
    pub from: String,
    pub text: String,
}

/// Which kind of client is joining. Old peers omit this and decode as [`ClientKind::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Desktop,
    Phone,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepositoryState {
    pub path: String,
    pub head: Option<String>,
    pub dirty: Option<bool>,
    pub origin_main: Option<String>,
    pub behind: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BinaryState {
    pub path: String,
    pub version: Option<String>,
    pub sha: Option<String>,
    pub mtime_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessState {
    pub role: String,
    pub pid: u32,
    pub version: String,
    pub sha: String,
    pub started_at: String,
    pub started_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeploymentState {
    pub observed_at_ms: u64,
    pub repository: RepositoryState,
    pub release: BinaryState,
    pub processes: Vec<ProcessState>,
    pub errors: Vec<String>,
}

impl DeploymentState {
    pub fn needs_restart(&self, process: &ProcessState) -> Option<bool> {
        let target = self.release.sha.as_deref().filter(|sha| !sha.is_empty())?;
        if process.sha.is_empty() || process.sha == "unknown" {
            return None;
        }
        let same = process.sha.starts_with(target) || target.starts_with(&process.sha);
        Some(
            !same
                || self.release.mtime_ms.is_some_and(|mtime| {
                    process.started_at_ms > 0 && mtime > process.started_at_ms
                }),
        )
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        match self.repository.behind {
            Some(n) if n > 0 => parts.push(format!("落后 {n}")),
            None => parts.push("落后未知".into()),
            _ => {}
        }
        match self.repository.dirty {
            Some(true) => parts.push("脏".into()),
            None => parts.push("工作区未知".into()),
            _ => {}
        }
        if let (Some(head), Some(binary)) = (&self.repository.head, &self.release.sha) {
            if !head.starts_with(binary) && !binary.starts_with(head) {
                parts.push("待构建".into());
            }
        }
        let mut restart: Vec<_> = self
            .processes
            .iter()
            .filter(|process| self.needs_restart(process) == Some(true))
            .map(|process| process.role.as_str())
            .collect();
        restart.sort_unstable();
        restart.dedup();
        if !restart.is_empty() {
            parts.push(format!("需重启 {}", restart.join("/")));
        }
        if !self.errors.is_empty()
            || self.release.sha.is_none()
            || self
                .processes
                .iter()
                .any(|process| self.needs_restart(process).is_none())
        {
            parts.push("状态未知".into());
        }
        if parts.is_empty() {
            "已同步".into()
        } else {
            parts.join(" · ")
        }
    }
}

#[cfg(test)]
mod deployment_tests {
    use super::*;

    #[test]
    fn deployment_backward_compat_and_unknown_are_not_healthy() {
        let msg: ClientMsg =
            serde_json::from_str(r#"{"t":"device_status","sha":"abcdef1","update_state":"idle"}"#)
                .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::DeviceStatus {
                deployment: None,
                ..
            }
        ));
        let device: Device = serde_json::from_str(r#"{"name":"old"}"#).unwrap();
        assert!(device.deployment.is_none());
        let unknown = DeploymentState::default();
        assert_eq!(unknown.needs_restart(&ProcessState::default()), None);
        assert_eq!(unknown.summary(), "落后未知 · 工作区未知 · 状态未知");
    }

    #[test]
    fn deployment_restart_compares_running_sha_and_rebuild_time() {
        let mut state = DeploymentState {
            release: BinaryState {
                sha: Some("abcdef12345".into()),
                mtime_ms: Some(50),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut process = ProcessState {
            role: "tui".into(),
            sha: "abcdef1".into(),
            started_at_ms: 100,
            ..Default::default()
        };
        assert_eq!(state.needs_restart(&process), Some(false));
        state.release.mtime_ms = Some(101);
        assert_eq!(state.needs_restart(&process), Some(true));
        state.release.mtime_ms = Some(50);
        process.sha = "1234567".into();
        assert_eq!(state.needs_restart(&process), Some(true));
        process.sha = "unknown".into();
        assert_eq!(state.needs_restart(&process), None);
    }

    #[test]
    fn deployment_source_not_built_is_not_reported_as_synchronized() {
        let state = DeploymentState {
            repository: RepositoryState {
                head: Some("abcdef1".into()),
                dirty: Some(false),
                behind: Some(0),
                ..Default::default()
            },
            release: BinaryState {
                sha: Some("1234567".into()),
                ..Default::default()
            },
            processes: vec![ProcessState {
                role: "runner".into(),
                sha: "1234567".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(state.summary(), "待构建");
        assert_eq!(state.needs_restart(&state.processes[0]), Some(false));
    }
}

/// One live client in presence. `device` is a stable label such as `MacBook` or `Pixel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Device {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device: String,
    #[serde(default, skip_serializing_if = "is_unknown_kind")]
    pub kind: ClientKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub update_state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub update_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    RunnerDrain {
        id: String,
    },
    /// Device-scoped operations. The target is an opaque directory entry, not a user broadcast.
    Devices {
        id: String,
        action: DeviceAction,
        #[serde(default)]
        target: String,
        #[serde(default)]
        text: String,
        /// Display attribution for silent tool connections; never an edit grant.
        #[serde(default)]
        from: String,
    },
    DevicePong {
        id: String,
    },
    /// Presence-only update status for this live device seat.
    DeviceStatus {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        sha: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        update_state: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        update_error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deployment: Option<DeploymentState>,
    },
    Tasks,
    TaskAnswer {
        answer: TaskAnswer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    TaskAnswerWithdraw {
        answer: TaskAnswer,
    },
    Task {
        text: String,
        runner: String,
        to: Option<String>,
        #[serde(default)]
        priority: i32,
        #[serde(default)]
        resources: Vec<String>,
        #[serde(default)]
        depends_on: Vec<String>,
    },
    TaskMerge {
        goal: String,
        sources: Vec<String>,
        runner: String,
        to: Option<String>,
    },
    Talk {
        text: String,
        runner: String,
        to: Option<String>,
    },
    JobCancel {
        id: String,
        #[serde(default)]
        from: Option<String>,
    },
    TaskControl {
        id: String,
        action: TaskAction,
        /// 只给静默连接（`rumi task`）用：以谁的身份操作。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    TaskUpdate {
        id: String,
        #[serde(default)]
        priority: Option<i32>,
        #[serde(default)]
        resources: Option<Vec<String>>,
        #[serde(default)]
        depends_on: Option<Vec<String>>,
        #[serde(default)]
        from: Option<String>,
    },
    Plan {
        job_id: String,
        items: Vec<Todo>,
        /// 任务内容（目标/范围/禁区/验收）。旧客户端不发。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<PlanMeta>,
        /// 只更新内容、不碰步骤（简单任务）。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        meta_only: bool,
    },
    TaskEvent {
        job_id: String,
        action: String,
        target: String,
        result: String,
    },
    Join {
        name: String,
        token: String,
        /// Joining means this client's copilot can be @'d.
        #[serde(default)]
        agent: bool,
        /// This process owns the one rumi workspace and can apply @rumi edits.
        #[serde(default)]
        editor: bool,
        /// Invisible dispatcher. Not a peer, no enter/leave. May only [`ClientMsg::Assign`].
        #[serde(default, skip_serializing_if = "is_false")]
        silent: bool,
        /// Stable device label. Empty on old clients; qualified routing requires a unique match.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        device: String,
        /// Desktop, phone, or unknown. Omitted by old clients.
        #[serde(default, skip_serializing_if = "is_unknown_kind")]
        client_kind: ClientKind,
        /// Per-process seat. Empty on old clients: the same name and device
        /// still replace that one socket. A non-empty value is its own seat,
        /// so a second process with the same display name does not kick the first.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session: String,
    },
    /// Sync the login user's Copilot MCP configuration with the hub.
    /// The config is never written to chat or task logs.
    McpConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<String>,
    },
    /// Start a job without a chat line. `from` is the asker label, not a peer.
    Assign {
        text: String,
        #[serde(default)]
        runner: Option<String>,
        #[serde(default)]
        from: Option<String>,
        /// Optional scheduler priority; defaults to hub policy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority: Option<i32>,
        /// Scheduler resource keys (for example `file:src/lib.rs`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        resources: Vec<String>,
        /// Exact task ids that must finish before this dispatch can start.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        depends_on: Vec<String>,
        /// DM peer. Empty means the room.
        #[serde(default)]
        to: Option<String>,
        /// `Some(true)` 开闭环：失败或没做完会再派，直到验收、交接或卡住。
        /// 省略表示这一次派发不开，房间里 @ 出来的任务另算。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loop_on: Option<bool>,
        /// Legacy field accepted for wire compatibility; no longer limits execution.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loop_max: Option<u32>,
    },
    Say {
        text: String,
        ask: bool,
        /// Whose copilot answers in the room. Empty means the sender.
        #[serde(default)]
        runner: Option<String>,
        /// Client id for this line. Empty means the hub assigns one.
        /// The same id is the same line: no second history row and no second job.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        id: String,
    },
    Dm {
        to: String,
        text: String,
        ask: bool,
        /// See [`ClientMsg::Say`]'s `id`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        id: String,
    },
    /// Image-bearing model request. Image data is sent only to the runner.
    Ask {
        text: String,
        to: Option<String>,
        runner: Option<String>,
        images: Vec<Image>,
        /// See [`ClientMsg::Say`]'s `id`. Carried onto the room or DM line.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        id: String,
    },
    /// Resume an interrupted execution, not a new human submission.
    /// Old clients may continue to use Say/Dm; new clients preserve the job link.
    Retry {
        job_id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        to: Option<String>,
        phase: Phase,
        text: String,
    },
    Rename {
        name: String,
    },
    /// Workspace owner grants or revokes who may trigger @rumi edits.
    Grant {
        name: String,
        on: bool,
    },
    /// This client owns a named agent. Each name is its own copilot process.
    /// Kept across disconnect. Removed only by `/agent -名字`.
    /// `cwd` and `context` are optional paths on the owner machine. Omit them
    /// to leave a saved place unchanged. The context value is a file path,
    /// never the file body.
    Mount {
        name: String,
        on: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
    },
    /// Owner reports whether that mounted copilot process can take work.
    /// Not written to agents.json. Cleared when the owner disconnects.
    Ready {
        name: String,
        #[serde(default)]
        on: bool,
    },
    /// Editor speaking as rumi. `to` is the asker being answered or notified.
    Rumi {
        to: String,
        text: String,
    },
    /// Drop the current column. `to` empty means the room; otherwise that DM.
    Clear {
        #[serde(default)]
        to: Option<String>,
    },
    /// Compress only the model context of the current column.
    Compact {
        #[serde(default)]
        to: Option<String>,
    },
    CompactResult {
        id: String,
        summary: String,
        #[serde(default)]
        error: String,
    },
    /// 订阅 Cron 列表（回 `ServerMsg::Crons`，之后有变化就推）。旧 hub 当坏帧丢掉。
    Crons,
    CronControl {
        id: String,
        action: CronAction,
        /// 只给静默连接（`rumi cron`）用：以谁的身份操作。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// 新建或覆盖一条定时任务。`def` 是 `log/cron/<id>.json` 同格式的 JSON。
    CronSave {
        def: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
}

/// One named copilot in the room. `state` is `mounted`, `online`, or `ready`.
/// `ready` and `online` can take Assign and `@name`. `mounted` is saved, owner away.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Backend {
    pub name: String,
    /// Client that runs this process. Same as `name` for a peer that joined as an agent.
    #[serde(default)]
    pub owner: String,
    pub state: String,
    /// Working directory on the owner machine. Empty means the owner's current directory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// Path of the role file. Empty means none. The file body is not on the wire.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceAction {
    List,
    Ping,
    Assign,
}

/// Qualified agent address. Escape separators and whitespace without changing display labels.
pub fn device_agent_target(owner: &str, device: &str, agent: &str) -> String {
    fn component(value: &str) -> String {
        let mut out = String::new();
        for ch in value.chars() {
            if ch.is_whitespace() || "/%@".contains(ch) || ch.is_control() {
                let mut bytes = [0; 4];
                for byte in ch.encode_utf8(&mut bytes).bytes() {
                    use std::fmt::Write;
                    write!(out, "%{byte:02X}").unwrap();
                }
            } else {
                out.push(ch);
            }
        }
        out
    }
    let device = format!("{}/{}", component(owner), component(device));
    if agent.is_empty() {
        device
    } else {
        format!("{device}/{}", component(agent))
    }
}

pub fn is_device_agent_target(target: &str) -> bool {
    target.split('/').count() == 3
        && target.split('/').all(|part| {
            !part.is_empty()
                && !part.contains('@')
                && !part.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        })
}

/// Decode a qualified address; `*` as owner selects a device independently of its login.
pub fn device_agent_parts(target: &str) -> Option<(String, String, String)> {
    fn decode(part: &str) -> Option<String> {
        let mut bytes = Vec::new();
        let mut input = part.as_bytes().iter().copied();
        while let Some(byte) = input.next() {
            bytes.push(if byte == b'%' {
                let hi = (input.next()? as char).to_digit(16)?;
                let lo = (input.next()? as char).to_digit(16)?;
                (hi * 16 + lo) as u8
            } else {
                byte
            });
        }
        String::from_utf8(bytes).ok()
    }
    if !is_device_agent_target(target) {
        return None;
    }
    let mut parts = target.split('/');
    Some((
        decode(parts.next()?)?,
        decode(parts.next()?)?,
        decode(parts.next()?)?,
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    DeviceUpdate {
        sha: String,
    },
    RunnerDrainAck {
        id: String,
    },
    TaskMerged {
        scope: Scope,
        asker: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    DevicePing {
        id: String,
    },
    DeviceReply {
        id: String,
        result: Option<serde_json::Value>,
        error: Option<String>,
    },
    TaskAnswerWithdrawReceipt {
        answer: TaskAnswer,
        accepted: bool,
        error: Option<String>,
    },
    TaskAnswerReceipt {
        task_id: String,
        question_id: String,
        submission_id: String,
        accepted: bool,
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejection: Option<TaskAnswerRejection>,
    },
    Plan {
        job_id: String,
        scope: Scope,
        asker: String,
        runner: String,
        to: Option<String>,
        items: Vec<Todo>,
    },
    Tasks {
        tasks: Vec<Task>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool: Option<TaskPool>,
    },
    Cancel {
        job_id: String,
    },
    Ok {
        name: String,
        /// Hub-owned queued and inflight jobs. Missing on older hubs, not zero.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_jobs: Option<usize>,
        peers: Vec<String>,
        /// Peer agents and counted mounts. A mount counts only with `agents/{name}.md`.
        /// A counted name stays listed when its owner is away.
        #[serde(default)]
        agents: Vec<String>,
        room: Vec<Hist>,
        dm: Vec<Hist>,
        /// Counted mounts this client owns. Restored after reconnect.
        #[serde(default)]
        owned: Vec<String>,
        /// Live clients. The same `name` may appear more than once. Old hubs omit this.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<Device>,
        /// mounted / online / ready for each named backend. Empty on older hubs.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backends: Vec<Backend>,
    },
    /// Configuration returned only to the client that requested its own login identity.
    McpConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<String>,
    },
    Err {
        message: String,
    },
    Presence {
        peers: Vec<String>,
        #[serde(default)]
        agents: Vec<String>,
        /// Same order is not required. Old hubs omit this; treat every peer as unknown.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<Device>,
        /// Same directory as `agents`, with whether each name can take Assign / @name.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backends: Vec<Backend>,
    },
    Name {
        name: String,
    },
    Sys {
        text: String,
        ts: u64,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    Job {
        job_id: String,
        scope: Scope,
        asker: String,
        to: Option<String>,
        text: String,
        /// MCP configuration belonging to the task initiator, not the runner.
        /// It is transport-only and never persisted in task or chat records.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mcp_config: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
        transcript: Vec<Line>,
        /// Asker may trigger a code change, only after the text parses as an edit.
        #[serde(default)]
        edit: bool,
        /// This job speaks as rumi, not as the workspace owner.
        #[serde(default)]
        rumi: bool,
        /// A task result for rumi to review, not a new human follow-up.
        #[serde(default, skip_serializing_if = "is_false")]
        review: bool,
        /// Voice to answer as. Empty means the receiving client.
        #[serde(default)]
        voice: String,
        /// Where the other rumi turn is, if this job is the second slot.
        #[serde(default)]
        prior: String,
        /// Duty from `agents/{voice}.md`. Empty when this voice has no paired file.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        duty: String,
        #[serde(default, skip_serializing_if = "is_false")]
        chat: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        task: bool,
        /// Independent conversation lane; execution must be deferred to the task pool.
        #[serde(default, skip_serializing_if = "is_false")]
        foreground: bool,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        runner: String,
        to: Option<String>,
        phase: Phase,
        text: String,
        ts: u64,
    },
    /// Current column is gone. Room: `a` and `b` empty. DM: the two names.
    Cleared {
        scope: Scope,
        a: String,
        b: String,
    },
    /// Private request to the initiating desktop, never a room message.
    Compact {
        id: String,
        prompt: String,
    },
    Compacted {
        chars: usize,
    },
    /// Cron 列表，只发给发过 `ClientMsg::Crons` 的连接。
    Crons {
        crons: Vec<CronItem>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAction {
    Stop,
    Resume,
    /// 取消当前 job，任务可续跑。
    Pause,
    /// 启动待开始或已暂停的任务。
    Start,
    /// 删除已结束或已暂停的任务（链上记 cleared，记录标 deleted）。
    Delete,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    #[serde(alias = "running")]
    InProgress,
    #[serde(alias = "done")]
    Completed,
    Failed,
    Skipped,
}

/// `rumi_plan` 的一步。后四个字段可选，旧格式（id/title/status）照常解析。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Todo {
    pub id: String,
    pub title: String,
    pub status: TodoStatus,
    /// 步骤序号，从 1 起；缺省按列表位置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// 明确要求重做已完成的这一步；否则 hub 不让 done 回退。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redo: bool,
}

/// `rumi_plan` 可同时设置的任务内容。全部可选，空的不覆盖。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlanMeta {
    pub goal: String,
    pub scope: String,
    pub no_go: Vec<String>,
    pub acceptance: Vec<String>,
    /// Omitted preserves results; an empty list clears them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance_result: Option<Vec<AcceptanceResult>>,
}

impl PlanMeta {
    pub fn is_empty(&self) -> bool {
        self.goal.trim().is_empty()
            && self.scope.trim().is_empty()
            && self.no_go.is_empty()
            && self.acceptance.is_empty()
            && self.acceptance_result.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcceptanceResult {
    pub text: String,
    pub result: String,
    pub evidence: String,
    /// Corresponding task step; zero means task-level verification.
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub step: u32,
}

impl AcceptanceResult {
    pub fn label(&self) -> &'static str {
        match self.result.as_str() {
            "pass" => "通过",
            "fail" => "未通过",
            _ => "未验证",
        }
    }

    pub fn display(&self) -> String {
        format!("{} — {}；{}", self.text, self.label(), self.evidence)
    }
}

/// Todos and terminal verification use the same ordered checks, including missing results.
pub fn acceptance_checks(checks: &[String], results: &[AcceptanceResult]) -> Vec<AcceptanceResult> {
    checks
        .iter()
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            let mut matching = results
                .iter()
                .filter(|result| result.text.trim() == text.trim());
            let result = matching.next();
            let valid = matching.next().is_none()
                && result.is_some_and(|result| {
                    validate_acceptance_results(std::slice::from_ref(result)).is_ok()
                });
            if valid {
                let mut result = result.unwrap().clone();
                result.text = text.clone();
                if result.evidence.trim().is_empty() {
                    result.evidence = "未提供验证证据".into();
                }
                result
            } else {
                AcceptanceResult {
                    text: text.clone(),
                    result: "unverified".into(),
                    evidence: "缺少有效的结构化核对结果".into(),
                    ..Default::default()
                }
            }
        })
        .collect()
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

pub fn validate_acceptance_results(results: &[AcceptanceResult]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for result in results {
        if result.text.trim().is_empty() || !seen.insert(result.text.trim()) {
            return Err("核对结果必须使用非空、不重复的验收项".into());
        }
        if !matches!(result.result.as_str(), "pass" | "fail" | "unverified") {
            return Err("核对结果必须为 pass、fail 或 unverified".into());
        }
        if result.evidence.trim().is_empty() {
            return Err("每条核对必须提供对应证据或未验证原因".into());
        }
    }
    Ok(())
}

/// 任务步骤状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

/// 任务的一个步骤。字段全有默认值，旧数据可读。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskStep {
    pub n: u32,
    pub title: String,
    pub status: StepStatus,
    pub agent: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub summary: String,
    pub job_id: String,
    pub confirmations: Vec<TaskConfirmation>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskQuestion {
    pub id: String,
    pub version: String,
    pub title: String,
    pub prompt: String,
    pub options: Vec<TaskOption>,
    pub default_option: Option<String>,
    pub explanations: Vec<TaskExplanation>,
    pub allow_input: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskOption {
    pub id: String,
    pub label: String,
    pub cost: String,
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskExplanation {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub kind: TaskExplanationKind,
    pub what: String,
    pub why: String,
    pub impact: String,
    pub related: Vec<TaskReference>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskExplanationKind {
    #[default]
    Explanation,
    Exception,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReference {
    pub label: String,
    pub target: TaskReferenceTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskReferenceTarget {
    Explanation { id: String },
    File { path: String },
    Command { command: String },
    Message { job_id: String },
}

impl TaskQuestion {
    pub fn validate(&self) -> Result<(), &'static str> {
        fn short_line(value: &str, max: usize) -> bool {
            !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
        }
        if self.prompt.trim().is_empty() || self.prompt.len() > 16_000 {
            return Err("确认问题不能为空或超过16000字节");
        }
        if self.options.len() > 16 || (self.options.is_empty() && !self.allow_input) {
            return Err("确认问题须提供选项或自由输入，选项最多16项");
        }
        let mut ids = std::collections::HashSet::new();
        for option in &self.options {
            if option.id.trim().is_empty()
                || option.id.len() > 128
                || option.label.trim().is_empty()
                || option.label.len() > 4_000
                || !ids.insert(&option.id)
            {
                return Err("确认选项ID须非空且唯一，标签不能为空或过长");
            }
        }
        // 旧问题仍可读取；一旦声明词条元数据，就必须完整提供可判断的代价。
        let terms = !self.title.is_empty()
            || self.default_option.is_some()
            || !self.explanations.is_empty()
            || self
                .options
                .iter()
                .any(|o| !o.cost.is_empty() || o.explanation.is_some());
        if terms {
            if !short_line(&self.title, 256)
                || !short_line(&self.prompt, 16_000)
                || self.options.iter().any(|o| {
                    !short_line(&o.id, 128)
                        || !short_line(&o.label, 4_000)
                        || !short_line(&o.cost, 1_000)
                })
            {
                return Err("词条问题须提供单行标题、问题及每项独立代价");
            }
            if (!self.options.is_empty() && self.default_option.is_none())
                || self
                    .default_option
                    .as_ref()
                    .is_some_and(|id| !ids.contains(id))
            {
                return Err("默认选项必须属于当前问题");
            }
        }
        if self.explanations.len() > 32 {
            return Err("问题说明最多32项");
        }
        let mut explanation_ids = std::collections::HashSet::new();
        for explanation in &self.explanations {
            if !short_line(&explanation.id, 128)
                || !short_line(&explanation.label, 256)
                || !explanation_ids.insert(&explanation.id)
                || [&explanation.what, &explanation.why, &explanation.impact]
                    .iter()
                    .any(|text| !short_line(text, 4_000))
                || explanation.related.is_empty()
                || explanation.related.len() > 16
            {
                return Err("说明须有唯一ID、标签及四段内容，相关位置为1至16项");
            }
        }
        for option in &self.options {
            if option
                .explanation
                .as_ref()
                .is_some_and(|id| !explanation_ids.contains(id))
            {
                return Err("选项引用的说明不存在");
            }
        }
        for explanation in &self.explanations {
            for reference in &explanation.related {
                if !short_line(&reference.label, 256) {
                    return Err("相关位置须提供单行标签");
                }
                let valid = match &reference.target {
                    TaskReferenceTarget::Explanation { id } => explanation_ids.contains(id),
                    TaskReferenceTarget::File { path } => short_line(path, 4_000),
                    TaskReferenceTarget::Command { command } => short_line(command, 4_000),
                    TaskReferenceTarget::Message { job_id } => short_line(job_id, 128),
                };
                if !valid {
                    return Err("相关位置无效或引用的说明不存在");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAnswer {
    pub task_id: String,
    pub question_id: String,
    #[serde(default)]
    pub version: String,
    pub submission_id: String,
    pub choice: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAnswerRejection {
    Updated,
    Processed,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAnswerError {
    pub kind: TaskAnswerRejection,
    pub message: String,
}

impl From<String> for TaskAnswerError {
    fn from(message: String) -> Self {
        Self {
            kind: TaskAnswerRejection::Rejected,
            message,
        }
    }
}

impl From<&str> for TaskAnswerError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl std::fmt::Display for TaskAnswerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskAnswerError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskConfirmation {
    #[serde(default)]
    pub withdrawn: bool,
    #[serde(default)]
    pub step: u32,
    pub question: TaskQuestion,
    pub answer: Option<TaskAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub job_id: String,
    /// Jobs belonging to this task, including earlier continuation turns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<String>,
    pub scope: Scope,
    pub peer: Option<String>,
    pub from: String,
    pub runner: String,
    /// Device of the execution connection selected by the hub; empty if unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub execution_device: String,
    #[serde(default)]
    pub context_bytes: Option<u64>,
    pub title: String,
    pub status: String,
    pub result: String,
    #[serde(default)]
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub resources: Vec<String>,
    /// Exact task ids that must finish successfully before this task starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Global pending order; zero means not queued.
    #[serde(default)]
    pub queue_order: u64,
    #[serde(default)]
    pub todos: Vec<Todo>,
    /// simple / planned；旧 hub 不发时为空。
    #[serde(default)]
    pub kind: String,
    /// chat / send / slash / agent / api。
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub cursor: u32,
    #[serde(default)]
    pub steps: Vec<TaskStep>,
    #[serde(default)]
    pub goal: String,
    /// 范围与落点。
    #[serde(default)]
    pub scope_note: String,
    #[serde(default)]
    pub no_go: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub acceptance_result: Vec<AcceptanceResult>,
    #[serde(default)]
    pub external_links: Vec<TaskExternalLink>,
    /// 定时任务 id（source=cron 时）；其它来源为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cron: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<TaskConfirmation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<TaskIteration>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskExternalLink {
    /// copilot / aide / pr / branch / other
    pub kind: String,
    /// External id, e.g. submission/session/PR number/branch name.
    pub r#ref: String,
    /// Openable URL or command.
    pub open: String,
    /// Human-friendly label.
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskIteration {
    pub current: u32,
    pub total: Option<u32>,
    /// Legacy stored budget, retained for compatibility only.
    pub budget: u32,
}

impl Default for TaskIteration {
    fn default() -> Self {
        Self {
            current: 1,
            total: None,
            budget: 4,
        }
    }
}

impl TaskIteration {
    pub fn label(self) -> String {
        match self.total {
            Some(total) => format!("第 {}/{} 轮（计划参考）", self.current, total),
            None => format!("第 {} 轮", self.current),
        }
    }
}

pub const BACKGROUND_SLOTS: usize = 3;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExecutionState {
    #[default]
    Running,
    ToolWait {
        tool: String,
        started_ms: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTurn {
    pub job_id: String,
    pub submission_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPoolSlot {
    #[serde(default)]
    pub state: Option<ExecutionState>,
    #[serde(default)]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPoolDevice {
    pub name: String,
    pub online: bool,
    pub capacity: usize,
    #[serde(default)]
    pub slots: Vec<TaskPoolSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPool {
    #[serde(deserialize_with = "deserialize_pool_slots")]
    pub slots: Vec<Option<ExecutionState>>,
    #[serde(default)]
    pub devices: Vec<TaskPoolDevice>,
    pub queued: usize,
    /// Only jobs visible to this subscriber; slot occupancy is global.
    pub turns: Vec<LiveTurn>,
}

fn deserialize_pool_slots<'de, D>(deserializer: D) -> Result<Vec<Option<ExecutionState>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut slots = Vec::<Option<ExecutionState>>::deserialize(deserializer)?;
    // Older hubs publish two slots.
    if slots.len() == 2 {
        slots.push(None);
    }
    Ok(slots)
}

/// Cron 页一条定时任务（hub 下发；全部字段可缺省）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CronItem {
    pub id: String,
    pub name: String,
    /// 人话计划，如「每天 03:00」。
    pub human: String,
    pub expr: String,
    pub tz: String,
    pub machine: String,
    pub runner: String,
    pub owner: String,
    pub enabled: bool,
    pub dry_run: bool,
    pub confirm_first: bool,
    /// 下次运行（UTC ms）；0 = 未排期。Tasks「待开始」的预约行由它生成。
    pub next_run: i64,
    pub fail_streak: u32,
    pub paused_reason: String,
    pub goal: String,
    pub steps: Vec<String>,
    pub acceptance: Vec<String>,
    /// 最近几次运行，最新在后。
    pub runs: Vec<CronRunItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CronRunItem {
    pub run_id: String,
    /// skipped / started / ok / failed / await_confirm / stopped
    pub status: String,
    /// schedule / catchup / manual / dry
    pub trigger: String,
    pub due_at: i64,
    pub fired_at: i64,
    pub task_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronAction {
    Pause,
    Resume,
    /// 立即运行一次。
    Run,
    /// 试跑：只出清单和分析，不动数据。
    Dry,
    Delete,
    /// 放行待确认的首次运行。
    Approve,
}

/// History entries. Finished answers use Prog; live Note/Pulse are not persisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Hist {
    TaskMerged {
        scope: Scope,
        asker: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    Sys {
        text: String,
        ts: u64,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
    },
    Prog {
        job_id: String,
        scope: Scope,
        asker: String,
        runner: String,
        to: Option<String>,
        phase: Phase,
        text: String,
        ts: u64,
    },
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn nid() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    format!("{:x}-{:x}", now_ms(), N.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod task_scheduling_tests {
    use super::*;

    #[test]
    fn iteration_labels_and_snapshots_keep_plan_and_budget_distinct() {
        for (progress, label) in [
            (
                TaskIteration {
                    current: 5,
                    total: Some(6),
                    budget: 4,
                },
                "第 5/6 轮（计划参考）",
            ),
            (
                TaskIteration {
                    current: 4,
                    ..Default::default()
                },
                "第 4 轮",
            ),
            (
                TaskIteration {
                    current: 33,
                    total: Some(6),
                    budget: 4,
                },
                "第 33/6 轮（计划参考）",
            ),
        ] {
            assert_eq!(progress.label(), label);
            assert_eq!(
                serde_json::from_str::<TaskIteration>(&serde_json::to_string(&progress).unwrap())
                    .unwrap(),
                progress
            );
        }
    }

    #[test]
    fn confirmation_protocol_is_optional_and_answers_round_trip() {
        let old: Task = serde_json::from_value(serde_json::json!({
            "id":"root", "job_id":"leaf", "scope":"room", "peer":null,
            "from":"alice", "runner":"worker", "title":"goal",
            "status":"blocked", "result":"question", "updated_ms":1
        }))
        .unwrap();
        assert!(old.confirmation.is_none());
        assert!(old.iteration.is_none());
        let step: TaskStep = serde_json::from_str(r#"{"n":1,"title":"legacy"}"#).unwrap();
        assert!(step.confirmations.is_empty());
        let confirmation: TaskConfirmation = serde_json::from_str(
            r#"{"question":{"id":"q","prompt":"legacy","allow_input":true},"answer":null}"#,
        )
        .unwrap();
        assert_eq!(confirmation.step, 0);
        let answer = TaskAnswer {
            task_id: "root".into(),
            question_id: "leaf".into(),
            version: "generation-2".into(),
            submission_id: "request".into(),
            choice: Some("1".into()),
            text: "补充".into(),
        };
        let decoded: ClientMsg = serde_json::from_str(
            &serde_json::to_string(&ClientMsg::TaskAnswer {
                answer: answer.clone(),
                from: None,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(
            matches!(decoded, ClientMsg::TaskAnswer { answer: actual, .. } if actual == answer)
        );
        let legacy: TaskAnswer = serde_json::from_str(
            r#"{"task_id":"root","question_id":"q","submission_id":"s","choice":"1","text":""}"#,
        )
        .unwrap();
        assert!(legacy.version.is_empty());
        let receipt: ServerMsg = serde_json::from_str(
            r#"{"t":"task_answer_receipt","task_id":"root","question_id":"leaf","submission_id":"request","accepted":false,"error":"过期"}"#,
        ).unwrap();
        assert!(matches!(
            receipt,
            ServerMsg::TaskAnswerReceipt {
                accepted: false,
                rejection: None,
                ..
            }
        ));
    }

    #[test]
    fn confirmation_question_rejects_duplicate_options_and_missing_input() {
        let mut question = TaskQuestion {
            prompt: "选哪种范围？".into(),
            allow_input: true,
            ..Default::default()
        };
        assert!(question.validate().is_ok());
        question.allow_input = false;
        assert!(question.validate().is_err());
        question.options = vec![
            TaskOption {
                id: "1".into(),
                label: "最小范围".into(),
                ..Default::default()
            },
            TaskOption {
                id: "1".into(),
                label: "完整范围".into(),
                ..Default::default()
            },
        ];
        assert!(question.validate().is_err());
        question.options[1].id = "2".into();
        assert!(question.validate().is_ok());
    }

    #[test]
    fn confirmation_terms_require_cost_default_and_valid_four_part_explanations() {
        let question: TaskQuestion = serde_json::from_value(serde_json::json!({
            "title": "计划确认",
            "prompt": "选择改造范围",
            "default_option": "small",
            "options": [
                {"id":"small", "label":"拆分模块", "cost":"多花约10分钟，改动面小", "explanation":"coupling"},
                {"id":"large", "label":"直接改入口", "cost":"快，但会动到3个调用方"}
            ],
            "explanations": [{
                "id":"coupling", "label":"模块耦合度", "kind":"explanation",
                "what":"三个入口共用调度器。",
                "why":"本次需要隔离修改范围。",
                "impact":"拆分可减小回归范围，不拆分则影响三个入口。",
                "related":[
                    {"label":"调度入口", "target":{"kind":"file","path":"src/hub/scheduler.rs"}},
                    {"label":"验证命令", "target":{"kind":"command","command":"cargo test confirmation"}},
                    {"label":"原问题", "target":{"kind":"message","job_id":"origin"}},
                    {"label":"风险", "target":{"kind":"explanation","id":"risk"}}
                ]
            }, {
                "id":"risk", "label":"上次回归失败", "kind":"exception",
                "what":"之前的改造出现回归。",
                "why":"这次修改相同入口。",
                "impact":"先隔离模块可减少受影响范围。",
                "related":[{"label":"失败位置","target":{"kind":"file","path":"src/hub/tests.rs"}}]
            }]
        })).unwrap();
        assert!(question.validate().is_ok());
        let round_trip: TaskQuestion =
            serde_json::from_str(&serde_json::to_string(&question).unwrap()).unwrap();
        assert_eq!(round_trip, question);
        assert_eq!(
            question.explanations[1].kind,
            TaskExplanationKind::Exception
        );

        let mut invalid = question.clone();
        invalid.options[0].cost.clear();
        assert!(invalid.validate().is_err(), "代价不能缺失");
        invalid = question.clone();
        invalid.default_option = None;
        assert!(invalid.validate().is_err(), "默认项须明确");
        invalid.default_option = Some("missing".into());
        assert!(invalid.validate().is_err());
        invalid = question.clone();
        invalid.options[0].explanation = Some("missing".into());
        assert!(invalid.validate().is_err());
        invalid = question.clone();
        invalid.explanations[1].id = "coupling".into();
        assert!(invalid.validate().is_err(), "说明ID不能重复");
        invalid = question.clone();
        invalid.explanations[0].related.clear();
        assert!(invalid.validate().is_err(), "第四段不能缺失");
        invalid = question.clone();
        invalid.explanations[0].related[0].target = TaskReferenceTarget::Explanation {
            id: "missing".into(),
        };
        assert!(invalid.validate().is_err());
        for text in ["两行\n代价", "\u{1b}]8;;unsafe", ""] {
            invalid = question.clone();
            invalid.options[0].cost = text.into();
            assert!(invalid.validate().is_err(), "布局及终端控制符须拒绝");
        }
    }

    #[test]
    fn confirmation_rejection_round_trips_without_relying_on_error_text() {
        for rejection in [
            TaskAnswerRejection::Updated,
            TaskAnswerRejection::Processed,
            TaskAnswerRejection::Rejected,
        ] {
            let receipt = ServerMsg::TaskAnswerReceipt {
                task_id: "root".into(),
                question_id: "q".into(),
                submission_id: "s".into(),
                accepted: false,
                error: Some("说明".into()),
                rejection: Some(rejection),
            };
            let decoded: ServerMsg =
                serde_json::from_str(&serde_json::to_string(&receipt).unwrap()).unwrap();
            assert!(matches!(decoded,
                ServerMsg::TaskAnswerReceipt { rejection: Some(actual), .. } if actual == rejection));
        }
    }

    #[test]
    fn task_pool_extension_accepts_legacy_snapshots_and_round_trips() {
        let legacy: ServerMsg = serde_json::from_str(r#"{"t":"tasks","tasks":[]}"#).unwrap();
        assert!(matches!(legacy, ServerMsg::Tasks { pool: None, .. }));
        let pool = TaskPool {
            slots: vec![
                Some(ExecutionState::Running),
                Some(ExecutionState::ToolWait {
                    tool: "view".into(),
                    started_ms: 42,
                }),
                None,
            ],
            devices: vec![TaskPoolDevice {
                name: "Mac".into(),
                online: true,
                capacity: 3,
                slots: vec![
                    TaskPoolSlot {
                        state: Some(ExecutionState::Running),
                        task_id: Some("job-1".into()),
                    },
                    TaskPoolSlot {
                        state: Some(ExecutionState::ToolWait {
                            tool: "view".into(),
                            started_ms: 42,
                        }),
                        task_id: Some("job-2".into()),
                    },
                    TaskPoolSlot {
                        state: None,
                        task_id: None,
                    },
                ],
            }],
            queued: 4,
            turns: vec![LiveTurn {
                job_id: "continued".into(),
                submission_id: "request".into(),
            }],
        };
        let msg = ServerMsg::Tasks {
            tasks: vec![],
            pool: Some(pool.clone()),
        };
        let decoded: ServerMsg =
            serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
        assert!(matches!(decoded, ServerMsg::Tasks { pool: Some(actual), .. } if actual == pool));
        let legacy: ServerMsg = serde_json::from_str(
            r#"{"t":"tasks","tasks":[],"pool":{"slots":[{"state":"running"},null],"queued":1,"turns":[]}}"#,
        )
        .unwrap();
        assert!(matches!(legacy, ServerMsg::Tasks { pool: Some(actual), .. }
            if actual.slots == vec![Some(ExecutionState::Running), None, None]
                && actual.devices.is_empty()
                && actual.queued == 1));
    }

    #[test]
    fn task_jobs_accept_legacy_snapshots_and_round_trip() {
        let legacy = serde_json::json!({
            "id": "root", "job_id": "next", "scope": "room", "peer": null,
            "from": "alice", "runner": "rumi-bot", "title": "work",
            "status": "done", "result": "", "updated_ms": 1
        });
        let mut task: Task = serde_json::from_value(legacy).unwrap();
        assert!(task.jobs.is_empty());
        task.jobs = vec!["root".into(), "next".into()];
        let snapshot = ServerMsg::Tasks {
            tasks: vec![task.clone()],
            pool: None,
        };
        let decoded: ServerMsg =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert!(matches!(decoded, ServerMsg::Tasks { tasks, .. } if tasks == [task]));
    }

    #[test]
    fn legacy_task_defaults_and_scheduling_updates_round_trip() {
        let old: ClientMsg =
            serde_json::from_str(r#"{"t":"task","text":"work","runner":"a","to":null}"#).unwrap();
        assert!(
            matches!(old, ClientMsg::Task { priority: 0, resources, depends_on, .. }
                if resources.is_empty() && depends_on.is_empty())
        );
        let msg = ClientMsg::TaskUpdate {
            id: "exact".into(),
            priority: Some(-3),
            resources: Some(vec!["shared".into()]),
            depends_on: Some(vec!["upstream".into()]),
            from: None,
        };
        let decoded: ClientMsg =
            serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
        assert!(
            matches!(decoded, ClientMsg::TaskUpdate { id, priority: Some(-3), resources: Some(resources), depends_on: Some(dependencies), .. }
            if id == "exact" && resources == ["shared"] && dependencies == ["upstream"])
        );
        for (json, expected) in [
            (r#"{"t":"task_update","id":"exact","priority":1}"#, None),
            (
                r#"{"t":"task_update","id":"exact","depends_on":[]}"#,
                Some(Vec::<String>::new()),
            ),
        ] {
            let decoded: ClientMsg = serde_json::from_str(json).unwrap();
            assert!(
                matches!(decoded, ClientMsg::TaskUpdate { depends_on, .. } if depends_on == expected)
            );
        }
        let submitted: ClientMsg = serde_json::from_str(
            r#"{"t":"task","text":"work","runner":"a","resources":["file:/repo/src/lib.rs"],"depends_on":["upstream"]}"#,
        ).unwrap();
        let decoded: ClientMsg =
            serde_json::from_str(&serde_json::to_string(&submitted).unwrap()).unwrap();
        assert!(
            matches!(decoded, ClientMsg::Task { resources, depends_on, .. }
            if resources == ["file:/repo/src/lib.rs"] && depends_on == ["upstream"])
        );
    }
}

pub fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    !is_rumi(name) && (1..=24).contains(&n) && !name.chars().any(|c| c.is_whitespace() || c == '/')
}

/// Label on a dispatched task. Not a peer name: spaces are allowed. `rumi` is allowed.
pub fn valid_source(name: &str) -> bool {
    let n = name.chars().count();
    (1..=24).contains(&n) && !name.chars().any(|c| c == '/' || c.is_control())
}

/// Default `--from` for `rumi send`. A label, not a peer.
pub const DEFAULT_SOURCE: &str = "Grok Bot";

/// How many characters of the task appear in the room notice. The job keeps the rest.
pub const NOTICE_CHARS: usize = 80;

pub fn received_prefix(from: &str) -> String {
    format!("从 {from} 收到：")
}

pub fn dispatch_notice(from: &str, text: &str) -> String {
    format!(
        "{}{}",
        received_prefix(from),
        clip_chars(text, NOTICE_CHARS)
    )
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_unknown_kind(kind: &ClientKind) -> bool {
    *kind == ClientKind::Unknown
}

/// Runner text for `/stop`. Hub treats this as cancel, not a copilot failure.
pub const STOPPED: &str = "已停止";

pub fn hhmm(ts: u64) -> String {
    let secs = (ts / 1000) as i64;
    let mut tm = libc_tm::zero();
    let ptr = unsafe { libc_tm::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "--:--".into();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

pub fn stamp() -> String {
    let secs = (now_ms() / 1000) as i64;
    let mut tm = libc_tm::zero();
    let ptr = unsafe { libc_tm::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "--".into();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

mod libc_tm {
    #[repr(C)]
    pub struct Tm {
        pub tm_sec: i32,
        pub tm_min: i32,
        pub tm_hour: i32,
        pub tm_mday: i32,
        pub tm_mon: i32,
        pub tm_year: i32,
        pub tm_wday: i32,
        pub tm_yday: i32,
        pub tm_isdst: i32,
        pub tm_gmtoff: i64,
        pub tm_zone: *const i8,
    }

    pub fn zero() -> Tm {
        Tm {
            tm_sec: 0,
            tm_min: 0,
            tm_hour: 0,
            tm_mday: 0,
            tm_mon: 0,
            tm_year: 0,
            tm_wday: 0,
            tm_yday: 0,
            tm_isdst: 0,
            tm_gmtoff: 0,
            tm_zone: std::ptr::null(),
        }
    }

    extern "C" {
        pub fn localtime_r(clock: *const i64, result: *mut Tm) -> *mut Tm;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_rumi_recognizes_qualified_agents_without_accepting_malformed_targets() {
        for alias in [RUMI, "rumi", "copilot"] {
            assert!(is_rumi(alias));
            for (owner, device) in [
                ("fiction-owner", "fiction-device"),
                ("fiction owner", "fiction/device"),
            ] {
                assert!(is_rumi(&device_agent_target(owner, device, alias)));
            }
        }
        for name in [
            "fiction-worker",
            "fiction-owner/fiction-device/fiction-worker",
            "rumi-bot/fiction-device/fiction-worker",
            "fiction-owner/rumi-bot/fiction-worker",
            "fiction-owner/rumi-bot",
            "/fiction-device/rumi-bot",
            "fiction-owner//rumi-bot",
            "fiction-owner/fiction-device/extra/rumi-bot",
            "fiction owner/fiction-device/rumi-bot",
            "@fiction-owner/fiction-device/rumi-bot",
            "fiction-owner/fiction-device/rumi-bot\n",
        ] {
            assert!(!is_rumi(name), "{name:?}");
        }
    }

    #[test]
    fn acceptance_records_require_text_verdict_and_evidence_without_a_conclusion() {
        for result in ["pass", "fail", "unverified"] {
            let record = AcceptanceResult {
                text: "original check".into(),
                result: result.into(),
                evidence: "fixture:42".into(),
                ..Default::default()
            };
            let encoded = serde_json::to_value(&record).unwrap();
            assert_eq!(encoded.as_object().unwrap().len(), 3);
            for field in ["text", "result", "evidence"] {
                let mut missing = encoded.clone();
                missing.as_object_mut().unwrap().remove(field);
                let decoded: AcceptanceResult = serde_json::from_value(missing).unwrap();
                assert!(validate_acceptance_results(&[decoded]).is_err());
            }
            validate_acceptance_results(&[record]).unwrap();
        }
    }

    #[test]
    fn image_total_limit_is_exact_and_invalid_data_is_rejected() {
        let mut bytes = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=")
            .unwrap();
        bytes.resize(MAX_IMAGE_BYTES / 2, 0);
        let image = Image::from_png(&bytes).unwrap();
        validate_images(&[image.clone(), image.clone()]).unwrap();
        bytes.push(0);
        let over = Image::from_png(&bytes).unwrap();
        assert!(validate_images(&[image, over])
            .unwrap_err()
            .contains("10 MiB"));
        bytes.resize(MAX_IMAGE_BYTES + 1, 0);
        assert!(Image::from_png(&bytes).is_err());
        assert!(Image::from_png(b"not an image").is_err());
        for (data, mime_type) in [
            ("not base64", "image/png"),
            ("aGVsbG8=", "image/png"),
            ("aGVsbG8=", "text/plain"),
        ] {
            assert!(validate_images(&[Image {
                data: data.into(),
                mime_type: mime_type.into(),
            }])
            .is_err());
        }
    }

    #[test]
    fn old_job_without_images_still_decodes() {
        let msg: ServerMsg = serde_json::from_str(
            r#"{"t":"job","job_id":"j","scope":"room","asker":"a","to":null,"text":"hi","transcript":[]}"#,
        )
        .unwrap();
        assert!(
            matches!(msg, ServerMsg::Job { images, foreground: false, .. } if images.is_empty())
        );
    }

    #[test]
    fn foreground_lane_round_trips() {
        let json = r#"{"t":"job","job_id":"j","scope":"room","asker":"a","to":null,"text":"hi","transcript":[],"foreground":true}"#;
        let msg: ServerMsg = serde_json::from_str(json).unwrap();
        let back: ServerMsg = serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap();
        assert!(matches!(
            back,
            ServerMsg::Job {
                foreground: true,
                ..
            }
        ));
    }

    #[test]
    fn name_rules() {
        assert!(valid_name("奇犽"));
        assert!(valid_name("a"));
        assert!(!valid_name(""));
        assert!(!valid_name("a b"));
        assert!(!valid_name("a/b"));
        assert!(valid_source("Grok Bot"));
        assert!(valid_source(DEFAULT_SOURCE));
        assert!(valid_source("rumi"));
        assert!(!valid_source(""));
        assert!(!valid_source("a/b"));
        assert!(!valid_source(&"x".repeat(25)));
    }

    #[test]
    fn join_device_defaults_and_roundtrips() {
        let old: ClientMsg = serde_json::from_str(
            r#"{"t":"join","name":"ada","token":"secret","agent":false,"editor":false}"#,
        )
        .unwrap();
        assert!(matches!(
            old,
            ClientMsg::Join {
                device,
                client_kind: ClientKind::Unknown,
                silent: false,
                ..
            } if device.is_empty()
        ));
        let odd: ClientMsg = serde_json::from_str(
            r#"{"t":"join","name":"ada","token":"x","agent":false,"editor":false,"client_kind":"tablet","device":"Fold"}"#,
        )
        .unwrap();
        assert!(matches!(
            odd,
            ClientMsg::Join {
                ref device,
                client_kind: ClientKind::Unknown,
                ..
            } if device == "Fold"
        ));
        let next = ClientMsg::Join {
            name: "ada".into(),
            token: "secret".into(),
            agent: true,
            editor: false,
            silent: false,
            device: "MacBook".into(),
            client_kind: ClientKind::Desktop,
            session: String::new(),
        };
        let json = serde_json::to_string(&next).unwrap();
        assert!(json.contains("\"device\":\"MacBook\""), "{json}");
        assert!(json.contains("\"client_kind\":\"desktop\""), "{json}");
        assert!(!json.contains("\"silent\""), "{json}");
        let back: ClientMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            back,
            ClientMsg::Join {
                ref device,
                client_kind: ClientKind::Desktop,
                ..
            } if device == "MacBook"
        ));
        let presence: ServerMsg =
            serde_json::from_str(r#"{"t":"presence","peers":["ada"],"agents":[]}"#).unwrap();
        assert!(matches!(
            presence,
            ServerMsg::Presence { devices, .. } if devices.is_empty()
        ));
    }

    #[test]
    fn old_join_without_silent_still_decodes() {
        let msg: ClientMsg = serde_json::from_str(
            r#"{"t":"join","name":"ada","token":"secret","agent":false,"editor":false}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Join {
                silent: false,
                session,
                ..
            } if session.is_empty()
        ));
        let ghost = ClientMsg::Join {
            name: "send".into(),
            token: String::new(),
            agent: false,
            editor: false,
            silent: true,
            device: String::new(),
            client_kind: ClientKind::Unknown,
            session: String::new(),
        };
        let json = serde_json::to_string(&ghost).unwrap();
        assert!(json.contains("\"silent\":true"), "{json}");
        assert_eq!(dispatch_notice("Grok Bot", "短"), "从 Grok Bot 收到：短");
        let long = "啊".repeat(NOTICE_CHARS + 5);
        let note = dispatch_notice("Grok Bot", &long);
        assert!(note.ends_with('…'));
        assert_eq!(
            note.chars().count(),
            received_prefix("Grok Bot").chars().count() + NOTICE_CHARS + 1
        );
    }

    #[test]
    fn unknown_phase_is_other() {
        let phase: Phase = serde_json::from_str("\"nope\"").unwrap();
        assert_eq!(phase, Phase::Other);
        let msg: ClientMsg = serde_json::from_str(
            r#"{"t":"prog","job_id":"x","scope":"room","asker":"a","to":null,"phase":"nope","text":"x"}"#,
        )
        .unwrap();
        assert!(matches!(
            msg,
            ClientMsg::Prog {
                phase: Phase::Other,
                ..
            }
        ));
    }

    #[test]
    fn clock_is_local() {
        let s = hhmm(now_ms());
        assert_eq!(s.len(), 5);
        assert!(s.as_bytes()[2] == b':');
    }

    #[test]
    fn client_msg_json_shape() {
        let join = ClientMsg::Join {
            name: "ada".into(),
            token: "secret".into(),
            agent: false,
            editor: false,
            silent: false,
            device: String::new(),
            client_kind: ClientKind::Unknown,
            session: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&join).unwrap(),
            r#"{"t":"join","name":"ada","token":"secret","agent":false,"editor":false}"#
        );
        let say = ClientMsg::Say {
            text: "hi".into(),
            ask: true,
            runner: None,
            id: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&say).unwrap(),
            r#"{"t":"say","text":"hi","ask":true,"runner":null}"#
        );
        let say_to = ClientMsg::Say {
            text: "hi".into(),
            ask: true,
            runner: Some("mac".into()),
            id: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&say_to).unwrap(),
            r#"{"t":"say","text":"hi","ask":true,"runner":"mac"}"#
        );
        let dm = ClientMsg::Dm {
            to: "bob".into(),
            text: "psst".into(),
            ask: false,
            id: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&dm).unwrap(),
            r#"{"t":"dm","to":"bob","text":"psst","ask":false}"#
        );
        let prog = ServerMsg::Prog {
            job_id: "j".into(),
            scope: Scope::Room,
            asker: "pixel".into(),
            runner: "mac".into(),
            to: None,
            phase: Phase::Thinking,
            text: "正在想".into(),
            ts: 2,
        };
        assert_eq!(
            serde_json::to_string(&prog).unwrap(),
            r#"{"t":"prog","job_id":"j","scope":"room","asker":"pixel","runner":"mac","to":null,"phase":"thinking","text":"正在想","ts":2}"#
        );
    }

    #[test]
    fn old_say_omits_id_and_session_still_decodes() {
        let old: ClientMsg =
            serde_json::from_str(r#"{"t":"say","text":"hi","ask":false,"runner":null}"#).unwrap();
        assert!(matches!(old, ClientMsg::Say { ref id, .. } if id.is_empty()));
        let say = ClientMsg::Say {
            text: "hi".into(),
            ask: false,
            runner: None,
            id: "m1".into(),
        };
        let json = serde_json::to_string(&say).unwrap();
        assert!(json.contains("\"id\":\"m1\""), "{json}");
        let back: ClientMsg = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, ClientMsg::Say { ref id, .. } if id == "m1"));
        let join: ClientMsg = serde_json::from_str(
            r#"{"t":"join","name":"ada","token":"","agent":true,"editor":false,"session":"s1"}"#,
        )
        .unwrap();
        assert!(matches!(join, ClientMsg::Join { ref session, .. } if session == "s1"));
        let legacy: ClientMsg = serde_json::from_str(
            r#"{"t":"join","name":"ada","token":"","agent":true,"editor":false}"#,
        )
        .unwrap();
        assert!(matches!(legacy, ClientMsg::Join { ref session, .. } if session.is_empty()));
    }
}
#[test]
fn retry_caption_is_not_task_text_and_retry_keeps_job_identity() {
    assert_eq!(
        replayed_text("↩ briefguo的MacStudio：建一个餐厅预览"),
        Some("建一个餐厅预览")
    );
    assert_eq!(replayed_text("↩ bob：旧问题\n继续验收"), None);
    assert_eq!(replayed_text("↩ bob: old question\nnew answer"), None);
    assert_eq!(replayed_text("↩ bob: legacy"), Some("legacy"));
    assert_eq!(replayed_text("用户正常重复提交"), None);
    assert_eq!(replayed_text("↩ 没有分隔符"), None);
    let msg: ClientMsg = serde_json::from_str(r#"{"t":"retry","job_id":"run-1"}"#).unwrap();
    assert!(
        matches!(msg, ClientMsg::Retry { job_id, images } if job_id == "run-1" && images.is_empty())
    );
}

#[cfg(test)]
mod cron_wire_tests {
    use super::*;

    #[test]
    fn cron_frames_default_missing_fields_and_old_task_has_empty_cron() {
        let msg: ServerMsg =
            serde_json::from_str(r#"{"t":"crons","crons":[{"id":"c1"}]}"#).unwrap();
        let ServerMsg::Crons { crons } = msg else {
            panic!()
        };
        assert_eq!(crons[0].id, "c1");
        assert!(!crons[0].enabled && crons[0].runs.is_empty());
        let msg: ClientMsg =
            serde_json::from_str(r#"{"t":"cron_control","id":"c1","action":"dry"}"#).unwrap();
        assert!(matches!(
            msg,
            ClientMsg::CronControl {
                action: CronAction::Dry,
                from: None,
                ..
            }
        ));
        let msg: ClientMsg = serde_json::from_str(r#"{"t":"cron_save","def":"{}"}"#).unwrap();
        assert!(matches!(msg, ClientMsg::CronSave { from: None, .. }));
    }

    #[test]
    fn removed_audit_frames_are_rejected() {
        for frame in [
            r#"{"t":"audit_run","dry":true,"task_id":"fiction-1"}"#,
            r#"{"t":"audit_run","dry":true,"task":"fiction-1"}"#,
            r#"{"t":"audit_query","action":"status"}"#,
        ] {
            assert!(serde_json::from_str::<ClientMsg>(frame).is_err());
        }
    }
}
