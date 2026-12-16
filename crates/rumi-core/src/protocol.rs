use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};

pub const MAX_FRAME: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const IMAGE_SIZE_ERROR: &str = "图片总大小不能超过 10 MiB";
pub const RUMI: &str = "rumi";

pub fn is_rumi(name: &str) -> bool {
    let name = if is_device_agent_target(name) {
        name.rsplit('/').next().unwrap_or(name)
    } else {
        name
    };
    matches!(name, RUMI | "llm")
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
        validate_png(bytes, MAX_IMAGE_BYTES)?;
        Ok(Self {
            data: STANDARD.encode(bytes),
            mime_type: "image/png".into(),
        })
    }
}

pub fn validate_images(images: &[Image]) -> Result<(), String> {
    let mut remaining = MAX_IMAGE_BYTES;
    for image in images {
        if image.mime_type != "image/png" {
            return Err("只支持 PNG 图片".into());
        }
        if image.data.len() > remaining.div_ceil(3) * 4 {
            return Err(IMAGE_SIZE_ERROR.into());
        }
        let bytes = STANDARD
            .decode(&image.data)
            .map_err(|_| "图片 Base64 数据无效")?;
        validate_png(&bytes, remaining)?;
        remaining -= bytes.len();
    }
    Ok(())
}

fn validate_png(bytes: &[u8], remaining: usize) -> Result<(), String> {
    if bytes.len() > remaining {
        return Err(IMAGE_SIZE_ERROR.into());
    }
    if valid_png_chunks(bytes) {
        Ok(())
    } else {
        Err("图片不是有效的 PNG 格式".into())
    }
}

fn valid_png_chunks(bytes: &[u8]) -> bool {
    let Some(mut rest) = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n") else {
        return false;
    };
    if !rest.starts_with(b"\0\0\0\x0dIHDR") {
        return false;
    }
    // Check the container without inflating untrusted pixel or metadata payloads.
    let mut saw_data = false;
    while let Some((length, body)) = rest.split_first_chunk::<4>() {
        let len = u32::from_be_bytes(*length) as usize;
        if body.len() < 8 || len > body.len() - 8 {
            return false;
        }
        let (chunk, tail) = body.split_at(4 + len);
        let Some((crc, next)) = tail.split_first_chunk::<4>() else {
            return false;
        };
        if crc32fast::hash(chunk) != u32::from_be_bytes(*crc) {
            return false;
        }
        match &chunk[..4] {
            b"IDAT" => saw_data = true,
            b"IEND" => return saw_data && len == 0 && next.is_empty(),
            b"IHDR" if rest.len() != bytes.len() - 8 => return false,
            _ => {}
        }
        rest = next;
    }
    false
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

/// Compare a full Git SHA with another full or abbreviated SHA; blanks never match.
pub fn sha_prefix_matches(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && (a.starts_with(b) || b.starts_with(a))
}

impl DeploymentState {
    pub fn needs_restart(&self, process: &ProcessState) -> Option<bool> {
        let target = self.release.sha.as_deref()?.trim();
        let running = process.sha.trim();
        if target.is_empty() || running.is_empty() || running == "unknown" {
            return None;
        }
        let same = sha_prefix_matches(running, target);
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
        let binary = self
            .release
            .sha
            .as_deref()
            .filter(|sha| !sha.trim().is_empty());
        if let (Some(head), Some(binary)) = (&self.repository.head, binary) {
            if !sha_prefix_matches(head, binary) {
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
            || binary.is_none()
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MullTerm {
    pub label: String,
    pub source: String,
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "MullKind::is_keyword")]
    pub kind: MullKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MullKind {
    #[default]
    Keyword,
    Conversation,
    Note,
    Task,
    Executor,
    Reflection,
}

impl MullKind {
    fn is_keyword(&self) -> bool {
        *self == Self::Keyword
    }

    pub fn is_object(self) -> bool {
        matches!(
            self,
            Self::Conversation | Self::Note | Self::Task | Self::Executor
        )
    }
}

/// 琢磨产物的可回读依据类别：账本卡、笔记、git 提交。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MullEvidenceKind {
    Task,
    Note,
    Git,
}

/// 一条可回读依据。reference 是稳定标识（卡号／笔记名／提交 sha），excerpt 由 Hub
/// 检索时读取填充，不取模型自述，保证「可回读」按真实落盘内容核对。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MullEvidence {
    pub kind: MullEvidenceKind,
    pub reference: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MullLink {
    pub label: String,
    pub insight: String,
    /// 强制检索型：产物挂接的可回读依据。为空表示无依据，须按推断对待，不得当作已核实。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<MullEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopIntent {
    pub id: String,
    pub title: String,
    pub trigger: String,
    pub goal: String,
    pub source_id: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    #[serde(rename = "session_write_confirm")]
    ExecutorActionConfirm {
        confirmation_id: String,
    },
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
    TasksPacked,
    /// 单张卡的完整记录。列表快照对已结束的卡只带摘要，打开详情时再取一次。
    TaskDetail {
        id: String,
    },
    RoomResult {
        id: String,
        offset: u64,
    },
    LoopIntents,
    ReviewLoopIntent {
        id: String,
        approve: bool,
    },
    #[serde(rename = "ruminate")]
    Mull {
        id: String,
        #[serde(default)]
        prompt_template: String,
        pair: Box<[MullTerm; 2]>,
    },
    /// 笔记工具请求（list/get/write/edit/rename/merge/delete），由 hub 侧统一落盘。
    Note {
        id: String,
        action: String,
        #[serde(default)]
        args: serde_json::Value,
    },
    /// 最近删除：只在用户翻「最近删除」这一档时按需取，不随常规任务快照推送。
    /// 软删卡有百来条，放进每次快照会把推送撑大一个量级。
    DeletedTasks,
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
    TaskCreate {
        text: String,
        runner: String,
        to: Option<String>,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        acceptance: Vec<String>,
        #[serde(default)]
        dispatch: Option<TaskDispatchSpec>,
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
        /// 只给 stop 用：结案理由，写进任务结果的说明；不传就保持原结果。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// 只给静默连接（`rumi task`）用：以谁的身份操作。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// 把任务改派给另一个执行者。进行中的任务须先停止。
    TaskReassign {
        id: String,
        runner: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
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
        /// 给已存在的卡补写验收项：只对 paused 卡生效，其它状态 hub 侧一律拒。
        /// 旧 hub 读不到这个字段，按 serde 默认值忽略。
        #[serde(default)]
        acceptance: Option<Vec<String>>,
        #[serde(default)]
        from: Option<String>,
    },
    /// 写入任务的官方验收结论，供完成门禁使用。
    TaskVerify {
        id: String,
        acceptance_result: Vec<AcceptanceResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<TaskReceiptRef>,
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
    /// Old clients may still send this; the Hub rejects it without creating a card.
    PromoteTask {},
    TaskEvent {
        job_id: String,
        action: String,
        target: String,
        result: String,
    },
    Join {
        name: String,
        token: String,
        /// Joining makes the client's agent addressable.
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
    /// Sync the login user's LLM MCP configuration with the hub.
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
    },
    Say {
        text: String,
        ask: bool,
        /// Whose agent answers in the room. Empty means the sender.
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway_diag: Option<GatewayDiag>,
    },
    /// 会话 lane 每轮的执行侧统计：执行侧算好报上来，hub 只在终态用一次。
    TurnStats {
        job_id: String,
        #[serde(default)]
        stats: TurnStats,
    },
    Rename {
        name: String,
    },
    /// Workspace owner grants or revokes who may trigger @rumi edits.
    Grant {
        name: String,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayDiag {
    pub device: String,
    pub role: String,
    pub status: Option<u16>,
    pub reason: String,
    pub public_ip: String,
    pub request_id: String,
}

/// One peer agent or device target in the room. `state` is `online` or `ready`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Backend {
    pub name: String,
    /// Client that runs this process. Same as `name` for a peer that joined as an agent.
    #[serde(default)]
    pub owner: String,
    pub state: String,
}

impl Backend {
    pub const ONLINE: &'static str = "online";
    pub const READY: &'static str = "ready";

    pub fn accepts_jobs(&self) -> bool {
        matches!(self.state.as_str(), Self::ONLINE | Self::READY)
    }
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

/// 同一个执行者的结构化判据：`*/<device>/<agent>` 与裸 `<agent>` 指同一个人。
///
/// 地址里的 owner 段是登录名，`*` 只是通配，都不参与比较——按 owner 比会把
/// 「同一台设备换个登录名就换个人」写进判据；两边都带设备时仍要求设备段相同。
///
/// 只用于显示和历史归属，不用于授权或执行者路由。
pub fn same_agent(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a == b {
        return true;
    }
    match (device_agent_parts(a), device_agent_parts(b)) {
        (Some((_, a_device, a_agent)), Some((_, b_device, b_agent))) => {
            a_device == b_device && a_agent == b_agent
        }
        (Some((_, _, a_agent)), None) => a_agent == b,
        (None, Some((_, _, b_agent))) => a == b_agent,
        (None, None) => false,
    }
}

/// Hub 控制权限：保持历史 Rumi 别名规则，不把 owner 通配符当作授权。
pub fn same_requester_identity(expected: &str, actual: &str) -> bool {
    let expected = expected.trim();
    let actual = actual.trim();
    !expected.is_empty()
        && !actual.is_empty()
        && (expected == actual
            || (is_rumi(expected) && is_rumi(actual))
            || same_runner_address(expected, actual, str::eq_ignore_ascii_case, false))
}

/// 客户端等待执行回执：只允许目标地址的 owner 使用通配符。
pub fn matches_runner_target(expected: &str, actual: &str) -> bool {
    expected == actual
        || same_runner_address(
            expected,
            actual,
            |owner, other| owner == "*" || owner == other,
            true,
        )
}

fn same_runner_address(
    expected: &str,
    actual: &str,
    owner_matches: fn(&str, &str) -> bool,
    allow_unqualified_aliases: bool,
) -> bool {
    fn host(device: &str) -> &str {
        device.split_once('.').map_or(device, |(short, _)| short)
    }
    match (device_agent_parts(expected), device_agent_parts(actual)) {
        (Some((owner, device, agent)), Some((other_owner, other_device, other_agent))) => {
            owner_matches(&owner, &other_owner)
                && host(&device).eq_ignore_ascii_case(host(&other_device))
                && (agent == other_agent || (is_rumi(&agent) && is_rumi(&other_agent)))
        }
        (None, None) => allow_unqualified_aliases && is_rumi(expected) && is_rumi(actual),
        _ => false,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    RoomResult {
        id: String,
        result: Result<ResultPage, String>,
    },
    ChatRejected {
        id: String,
        message: String,
    },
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
    /// 计划没写进任务卡：回执只回执行端，由它在下一次模型调用前插进上下文。
    /// 将计划未保存的原因返回给上报计划的执行端。
    PlanRejected {
        job_id: String,
        reason: String,
    },
    Tasks {
        tasks: Vec<Task>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pool: Option<TaskPool>,
    },
    TasksPacked {
        payload: String,
    },
    /// [`ClientMsg::TaskDetail`] 的应答：完整记录（含 steps、goal、验收）。
    TaskDetail {
        task: Task,
    },
    /// 笔记工具回执：按请求 id 对齐。
    NoteResult {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    LoopIntents {
        result: Result<Vec<LoopIntent>, String>,
    },
    LoopIntentReviewed {
        id: String,
        result: Result<Vec<LoopIntent>, String>,
    },
    #[serde(rename = "rumination_result")]
    MullResult {
        id: String,
        result: Result<MullLink, String>,
    },
    /// 只回给点开「最近删除」的那个客户端，不广播。
    DeletedTasks {
        tasks: Vec<Task>,
    },
    Cancel {
        job_id: String,
    },
    /// 追问：投给正在执行该任务的 job，执行端在下一次模型调用前插入同一轮。
    Followup {
        job_id: String,
        id: String,
        text: String,
    },
    Ok {
        name: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        chat_epoch: String,
        /// Hub-owned queued and inflight jobs. Missing on older hubs, not zero.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_jobs: Option<usize>,
        peers: Vec<String>,
        /// Peer agents that are connected now.
        #[serde(default)]
        agents: Vec<String>,
        room: Vec<Hist>,
        dm: Vec<Hist>,
        /// Live clients. The same `name` may appear more than once. Old hubs omit this.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        devices: Vec<Device>,
        /// online / ready for each peer agent or device target. Empty on older hubs.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backends: Vec<Backend>,
        /// The hub understands compressed task snapshots.
        #[serde(default, skip_serializing_if = "is_false")]
        packed_tasks: bool,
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
        /// 机器可识别标记：空＝人类/旧记录，`executor`＝执行器通知，`dispatch`＝任务派发与建卡回报。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        /// 有任务卡时填卡号。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
        /// 同 `Sys`：标记与卡号缺省为空串，老客户端照旧读。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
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
        /// 执行器职责正文；未登记时为空。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        duty: String,
        /// 执行器规则范围；空时使用运行配置或执行器名。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        rules_scope: String,
        #[serde(default, skip_serializing_if = "is_false")]
        chat: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        task: bool,
        /// Independent conversation lane; execution must be deferred to the task pool.
        #[serde(default, skip_serializing_if = "is_false")]
        foreground: bool,
        /// 定时任务派发的卡：客户端在本地队列等太久要跳过，不跟用户任务堆叠。
        #[serde(default, skip_serializing_if = "is_false")]
        cron: bool,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway_diag: Option<GatewayDiag>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<TurnDetails>,
        /// 同 `Sys`：写入端定的性质。空串＝普通回答，`result`＝任务终态回灌。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        /// 有卡时填卡号，通知行靠它带标题，不必反查 job。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultPage {
    pub content: String,
    pub next_offset: Option<u64>,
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

/// 执行端计划的一步。后四个字段可选，旧格式（id/title/status）照常解析。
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

/// 执行端计划可同时设置的任务内容。全部可选，空的不覆盖。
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

/// Only infer receipt predicates whose evidence can be matched without interpreting prose.
pub fn delivery_check_evidence(check: &str, delivery: &str) -> Option<String> {
    let body = check
        .trim()
        .trim_end_matches(['。', '.'])
        .strip_prefix("回执")?;
    let body = body.strip_prefix('中').unwrap_or(body);
    let body = body
        .strip_prefix("包含")
        .or_else(|| body.strip_prefix('含'))?
        .trim();
    if let Some(body) = body.strip_prefix("改动后第 ") {
        let (line, diff) = body.split_once(" 行原文与 `git diff -- ")?;
        let path = diff.strip_suffix("` 输出")?;
        return delivery_diff_line(delivery, path, line.parse().ok()?);
    }
    let (left, rest) = delivery_check_literal(body)?;
    let rest = rest.trim_start().strip_prefix(['与', '和', '及'])?;
    let (right, rest) = delivery_check_literal(rest.trim_start())?;
    (rest.trim().is_empty() && delivery.contains(left) && delivery.contains(right))
        .then(|| format!("回执中实见 {left:?} 与 {right:?}"))
}

fn delivery_check_literal(text: &str) -> Option<(&str, &str)> {
    let (value, rest) = if let Some(text) = text.strip_prefix('`') {
        text.split_once('`')?
    } else if let Some(text) = text.strip_prefix('「') {
        text.split_once('」')?
    } else {
        let end = text
            .find(|c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c)))
            .unwrap_or(text.len());
        text.split_at(end)
    };
    (!value.trim().is_empty()).then_some((value, rest))
}

fn delivery_diff_line(delivery: &str, path: &str, line: usize) -> Option<String> {
    let header = format!("diff --git a/{path} b/{path}");
    let source = format!("--- a/{path}");
    let target = format!("+++ b/{path}");
    let (before, patch) = delivery.split_once(&format!("{header}\n"))?;
    if !before.is_empty() && !before.ends_with('\n') {
        return None;
    }
    let (patch, after) = patch.split_once("\n```").unwrap_or((patch, ""));
    let mut hunk = "";
    let mut position = None;
    let mut source_matches = false;
    let mut file_matches = false;
    for row in patch.lines() {
        if row.starts_with("diff --git ") || row.starts_with("```") {
            break;
        }
        if row.starts_with("--- ") && hunk.is_empty() {
            source_matches = row == source;
        } else if row.starts_with("+++ ") && hunk.is_empty() {
            file_matches = source_matches && row == target;
        } else if file_matches && row.starts_with("@@ ") {
            hunk = row;
            position = row
                .split_whitespace()
                .nth(2)
                .and_then(|range| range.strip_prefix('+'))
                .and_then(|range| range.split(',').next())
                .and_then(|start| start.parse::<usize>().ok());
        } else if let Some(n) = position {
            if let Some(added) = row.strip_prefix('+').filter(|added| {
                n == line
                    && !added.trim().is_empty()
                    && before
                        .lines()
                        .chain(after.lines().skip(1))
                        .any(|raw| raw == *added)
            }) {
                return Some(format!(
                    "{header}\n{source}\n{target}\n{hunk}\n{row}\n回执另列原文：{added}"
                ));
            }
            if row.starts_with(['+', ' ']) {
                position = n.checked_add(1);
            } else if !row.starts_with(['-', '\\']) {
                position = None;
            }
        }
    }
    None
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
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

fn is_pending_step(value: &StepStatus) -> bool {
    *value == StepStatus::Pending
}

/// 任务的一个步骤。字段全有默认值，旧数据可读。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskStep {
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub n: u32,
    pub title: String,
    #[serde(skip_serializing_if = "is_pending_step")]
    pub status: StepStatus,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent: String,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub started_ms: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub ended_ms: u64,
    pub summary: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    /// 空数组是绝大多数事件的状态，落盘时省掉：卡片体积大头在事件流里。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
#[serde(deny_unknown_fields)]
pub struct TaskDispatchSpec {
    pub input: TaskInputBaseline,
    pub output: TaskOutputLocation,
    /// Opaque retired adapter marker. Preserved for old cards; not accepted for new tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskInputBaseline {
    pub reference: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskOutputLocation {
    pub reference: String,
    pub subject: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskReceiptRef {
    pub dispatch_id: String,
    pub receipt_id: String,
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

impl TaskConfirmation {
    pub fn is_pending(&self) -> bool {
        !self.withdrawn && self.answer.is_none()
    }

    pub fn has_active_answer(&self) -> bool {
        !self.withdrawn && self.answer.is_some()
    }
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delivery_result: String,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskExternalLink {
    /// Link category, e.g. pr / branch / other.
    pub kind: String,
    /// External id, e.g. submission/session/PR number/branch name.
    pub r#ref: String,
    /// Openable URL or command.
    pub open: String,
    /// Human-friendly label.
    pub label: String,
}

/// 后台执行位的缺省上限：**配置缺席时的兜底**，不是可调上限。
/// 真正的数值走 `{data}/execution-nodes.json`（default / nodes）微调，配置优先。
pub const BACKGROUND_SLOTS: usize = 8;

/// cron 卡在本地队列里的等候上限：到线就跳过等下一轮，不跟用户任务堆叠。
pub const CRON_QUEUE_GRACE_MS: u64 = 30_000;

/// 客户端跳过 cron 卡的终态前缀；hub 据它把卡落成 paused，不记 error。
pub const QUEUE_SKIPPED: &str = "排队超时已跳过";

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
    /// 设备身份 `owner/device`：同一台机器上跑多个 agent 时靠它区分槽位归属。
    /// 旧 hub 不下发，缺省空串。
    #[serde(default)]
    pub node: String,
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
    /// skipped / started / checked / no_change / progress / blocked / failed / stopped;
    /// legacy history can also contain ok or await_confirm.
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
}

/// History entries. Finished answers use Prog; live Note/Pulse are not persisted.
/// 会话 lane 一轮的调用预算。超过就在终态标超线，只观测不中断（R-会话与追问 §六）。
pub const SESSION_CALL_BUDGET: u32 = 2;

/// 一轮的执行侧统计：工具调用数是精确事件，耗时只做参考。
///
/// 秒数会把「一次长生成」误判成问题、又放过「十几次调用的查证」，
/// 所以判据用调用数，耗时只用来报分布。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnStats {
    #[serde(default)]
    pub tool_calls: u32,
    #[serde(default)]
    pub elapsed_ms: u64,
}

impl TurnStats {
    /// 调用数超预算。
    pub fn over_line(&self) -> bool {
        self.tool_calls > SESSION_CALL_BUDGET
    }

    /// 本轮摘要：`⏱ 33s · 1 calls`；超线再接「超线」。
    pub fn suffix(&self) -> String {
        let tail = if self.over_line() { " · 超线" } else { "" };
        format!(
            "⏱ {}s · {} calls{tail}",
            self.elapsed_ms / 1000,
            self.tool_calls
        )
    }

    pub fn without_legacy_suffix(self, text: &str) -> &str {
        text.strip_suffix(&format!("\n{}", self.suffix()))
            .unwrap_or(text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TurnDetails {
    pub stats: Option<TurnStats>,
    pub tool_actions: Vec<String>,
}

impl TurnDetails {
    pub fn new(stats: Option<TurnStats>, tool_actions: Vec<String>) -> Option<Self> {
        (stats.is_some() || !tool_actions.is_empty()).then_some(Self {
            stats,
            tool_actions,
        })
    }
}

pub fn pack_tasks(tasks: &[Task], pool: &Option<TaskPool>) -> Result<Option<String>, String> {
    #[derive(Serialize)]
    #[serde(tag = "t", rename_all = "snake_case")]
    enum Snapshot<'a> {
        Tasks {
            tasks: &'a [Task],
            #[serde(skip_serializing_if = "Option::is_none")]
            pool: &'a Option<TaskPool>,
        },
    }

    let bytes = serde_json::to_vec(&Snapshot::Tasks { tasks, pool })
        .map_err(|error| format!("任务快照序列化失败：{error}"))?;
    if bytes.len() > MAX_FRAME {
        return Ok(None);
    }
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&bytes)
        .map_err(|error| format!("任务快照压缩失败：{error}"))?;
    let payload = STANDARD.encode(
        encoder
            .finish()
            .map_err(|error| format!("任务快照压缩失败：{error}"))?,
    );
    let envelope_len = br#"{"t":"tasks_packed","payload":""#.len() + payload.len() + 2;
    Ok((envelope_len <= MAX_FRAME).then_some(payload))
}

pub fn unpack_tasks(payload: &str) -> Result<ServerMsg, String> {
    let compressed = STANDARD
        .decode(payload)
        .map_err(|error| format!("任务快照编码无效：{error}"))?;
    let decoder = GzDecoder::new(compressed.as_slice());
    let mut bytes = Vec::new();
    decoder
        .take((MAX_FRAME + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("任务快照解压失败：{error}"))?;
    if bytes.len() > MAX_FRAME {
        return Err("任务快照解压后超过帧上限".into());
    }
    let message: ServerMsg =
        serde_json::from_slice(&bytes).map_err(|error| format!("任务快照格式无效：{error}"))?;
    if matches!(message, ServerMsg::Tasks { .. }) {
        Ok(message)
    } else {
        Err("压缩载荷不是任务快照".into())
    }
}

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
        /// 机器可识别标记：空＝人类/旧记录，`executor`＝执行器通知，`dispatch`＝任务派发与建卡回报。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        /// 有任务卡时填卡号。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
    },
    Msg {
        id: String,
        scope: Scope,
        from: String,
        to: Option<String>,
        text: String,
        ts: u64,
        /// 同 `Sys`：标记与卡号缺省为空串，老客户端照旧读。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway_diag: Option<GatewayDiag>,
        /// 这一轮的调用数与耗时。老记录没有，缺省不写进 hist.json。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<TurnStats>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_actions: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        card_status: Option<String>,
        /// 同 `Sys`：空串＝普通回答，`result`＝任务终态回灌。老记录没有，读成空串。
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tag: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        task_id: String,
    },
}

/// 历史条目上的机器可识别标记。空串＝人类发言或旧记录。
pub const TAG_EXECUTOR: &str = "executor";
pub const TAG_EXECUTOR_SESSION: &str = "executor_session";
pub const TAG_EXECUTOR_ACTION_CONFIRM: &str = "session_write_confirm:";
pub const TAG_SESSION_UPDATE: &str = "session_update";
pub const TAG_SESSION_PROGRESS: &str = "session_progress";
pub const TAG_TASK_STATUS: &str = "task_status";
/// 任务派发与建卡回报。
pub const TAG_DISPATCH: &str = "dispatch";
/// 人类发言形成了任务卡：原消息改标成一行系统通知，卡号进 `task_id`。
pub const TAG_ASSIGN: &str = "assign";
/// 代发起人发的那条派发：正文是目标，`from` 是发起人，
/// 但它不是发起人自己打的字，TUI 因此收成一行通知而不是对话气泡。
pub const TAG_RELAY: &str = "relay";
/// 任务终态回灌：这类行由写入端标明是系统提示，不是人发言。
/// 显示端只认这个标记，不再从正文特征反推；地址前缀只是路由，不参与判据。
pub const TAG_RESULT: &str = "result";
pub const TASK_VERIFY_RECEIPT: &str = "task_verify:";
/// 追问回执：卡收到追问后的那行回执（`任务 <卡号> 正在执行：追问会…`）。
/// 写入端不改，显示端按正文特征认；折叠行的类别词是「追问」，与派发分开。
pub const TAG_FOLLOWUP: &str = "followup";

pub fn is_session_update_tag(tag: &str) -> bool {
    matches!(tag, TAG_SESSION_UPDATE | TAG_SESSION_PROGRESS)
}

impl Hist {
    /// 标记；人类发言与旧记录为空串。
    pub fn tag(&self) -> &str {
        match self {
            Hist::Sys { tag, .. } | Hist::Msg { tag, .. } | Hist::Prog { tag, .. } => tag,
            _ => "",
        }
    }

    /// 卡号；没有时为空串。
    pub fn task_id(&self) -> &str {
        match self {
            Hist::Sys { task_id, .. } | Hist::Msg { task_id, .. } | Hist::Prog { task_id, .. } => {
                task_id
            }
            _ => "",
        }
    }
}

impl ServerMsg {
    /// 同 `Hist::tag`。
    pub fn tag(&self) -> &str {
        match self {
            ServerMsg::Sys { tag, .. }
            | ServerMsg::Msg { tag, .. }
            | ServerMsg::Prog { tag, .. } => tag,
            _ => "",
        }
    }

    /// 同 `Hist::task_id`。
    pub fn task_id(&self) -> &str {
        match self {
            ServerMsg::Sys { task_id, .. }
            | ServerMsg::Msg { task_id, .. }
            | ServerMsg::Prog { task_id, .. } => task_id,
            _ => "",
        }
    }
}

/// 回灌正文前的设备目标前缀是路由，不是内容：`*/<device>/<agent>：` 或 `*/<device>/<agent>: `。
/// 只剥认得出的那种：前缀得是设备目标，剥完还得是任务回报的样子，
/// 免得把用户自己打的、正文里恰好含 `*/` 的话当成回灌。
pub fn strip_relay_prefix(text: &str) -> &str {
    let t = text.trim();
    let Some((head, rest)) = t.split_once('：').or_else(|| t.split_once(": ")) else {
        return t;
    };
    if !is_device_agent_target(head) {
        return t;
    }
    let rest = rest.trim();
    if tag_body(rest).is_empty() && task_id_body(rest).is_empty() {
        return t;
    }
    rest
}

/// 旧记录没有 `tag` 时按文本前缀回退归类，读起来与新版一致。
/// `assign` 不参与回退：旧记录里没有它的痕迹，多认一档只会误判。
pub fn legacy_tag(text: &str) -> &'static str {
    tag_body(strip_relay_prefix(text))
}

/// 同 `legacy_tag`，只是自己不再剥前缀，供 `strip_relay_prefix` 判剥后的正文。
fn tag_body(text: &str) -> &'static str {
    let t = text.trim();
    if t.starts_with("从 ") && t.contains(" 收到：") {
        return TAG_DISPATCH;
    }
    if t.starts_with("已建卡 ") || (t.starts_with("任务 ") && t.contains("有结果")) {
        return TAG_DISPATCH;
    }
    if t.starts_with("已并入 ") || t.starts_with("上一件事已转任务 ") {
        return TAG_DISPATCH;
    }
    if followup_receipt(t) {
        return TAG_FOLLOWUP;
    }
    ""
}

/// 追问回执：`任务 <卡号> ` 之后必须正好是 hub 的那句回执尾句。
/// 判窄一点：同一行后面再跟别的话（用户原话被拼进来的旧记录）就不认，
/// 宁可漏折也不把用户说的话折走。
fn followup_receipt(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("任务 ") else {
        return false;
    };
    let Some((id, tail)) = rest.split_once(' ') else {
        return false;
    };
    if !id.contains('-') || id.chars().count() < 6 {
        return false;
    }
    if tail == "正在执行：追问会在它下一次模型调用前插入这一轮"
        || tail == "正在执行，但执行端连接不在；这条追问已记在任务线，这一轮结束时会带进下一轮"
        || tail == "在排队：开始执行时会带上这条追问"
    {
        return true;
    }
    tail.starts_with("已带上这条追问") && tail.ends_with("；未新建卡")
}

/// 旧记录里能认出来的卡号（`已建卡 <id>`、`任务 <id>`、`已并入 <id>`）；没有时为空串。
pub fn legacy_task_id(text: &str) -> String {
    task_id_body(strip_relay_prefix(text))
}

/// 同 `legacy_task_id`，只是自己不再剥前缀，供 `strip_relay_prefix` 判剥后的正文。
fn task_id_body(text: &str) -> String {
    let t = text.trim();
    for prefix in ["已建卡 ", "已并入 ", "上一件事已转任务 "] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return rest
                .split(['，', ' ', '（', '(', '·'])
                .next()
                .unwrap_or("")
                .to_string();
        }
    }
    if let Some(rest) = t.strip_prefix("任务 ") {
        let id = rest.split(['「', ' ']).next().unwrap_or("");
        return id.trim().to_string();
    }
    String::new()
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

/// One quoted line of a reply draft: markdown quote (`> ` / `>`) or the legacy `↩ ` prefix.
/// Quoted text is context, never the routing target of the message.
pub fn is_quote_line(line: &str) -> bool {
    let t = line.trim_start();
    t == ">" || t.starts_with("> ") || t.starts_with("↩ ")
}

/// Drop every quoted line, keeping the rest as the message text.
/// Used where a `@name` inside a quote must not be read as a routing target.
pub fn unquoted(text: &str) -> String {
    text.lines()
        .filter(|line| !is_quote_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Peer or seat name. rumi and its aliases are reserved, so no client can take them.
pub fn valid_name(name: &str) -> bool {
    let n = name.chars().count();
    !is_rumi(name) && (1..=24).contains(&n) && !name.chars().any(|c| c.is_whitespace() || c == '/')
}

/// Name a task can be assigned to: rumi (or an alias) or any valid executor name.
pub fn valid_runner(name: &str) -> bool {
    is_rumi(name) || valid_name(name)
}

/// Label on a dispatched task. Not a peer name: spaces are allowed. `rumi` is allowed.
pub fn valid_source(name: &str) -> bool {
    let n = name.chars().count();
    (1..=24).contains(&n) && !name.chars().any(|c| c == '/' || c.is_control())
}

/// Default `--from` for `rumi send`. A label, not a peer.
pub const DEFAULT_SOURCE: &str = "External";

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

/// `ServerMsg::Followup` IDs with this prefix transfer the turn's write access to a task.
pub const YIELD_ID_PREFIX: &str = "yield:";

/// Runner text for `/stop`. Hub treats this as cancel, not an execution failure.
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

pub fn hhmmss(ts: u64) -> String {
    let secs = (ts / 1000) as i64;
    let mut tm = libc_tm::zero();
    let ptr = unsafe { libc_tm::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "--:--:--".into();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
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
    #[test]
    fn executor_action_confirmation_keeps_the_legacy_wire_tag() {
        let value = serde_json::to_value(super::ClientMsg::ExecutorActionConfirm {
            confirmation_id: "confirmation".into(),
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"t":"session_write_confirm","confirmation_id":"confirmation"})
        );
        assert!(matches!(
            serde_json::from_value::<super::ClientMsg>(value),
            Ok(super::ClientMsg::ExecutorActionConfirm { confirmation_id })
                if confirmation_id == "confirmation"
        ));
    }

    #[test]
    fn deployment_does_not_treat_a_blank_release_commit_as_synced() {
        let mut state = super::DeploymentState {
            repository: super::RepositoryState {
                head: Some("abcdef0123456789".into()),
                behind: Some(0),
                dirty: Some(false),
                ..Default::default()
            },
            release: super::BinaryState {
                sha: Some(" \t".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let process = super::ProcessState {
            sha: "abcdef0".into(),
            ..Default::default()
        };
        assert_eq!(state.summary(), "状态未知");
        assert_eq!(state.needs_restart(&process), None);

        state.release.sha = Some(" abcdef0 ".into());
        assert_eq!(state.summary(), "已同步");
        assert_eq!(state.needs_restart(&process), Some(false));

        state.release.sha = Some("1234567".into());
        assert_eq!(state.summary(), "待构建");
        assert_eq!(state.needs_restart(&process), Some(true));
    }

    use super::*;

    #[test]
    fn png_validation_checks_chunks_at_both_entry_points() {
        let png = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==")
            .unwrap();
        validate_images(&[Image::from_png(&png).unwrap()]).unwrap();

        let mut corrupt = png.clone();
        corrupt[29] ^= 1;
        for invalid in [&png[..8], &png[..png.len() - 1], corrupt.as_slice()] {
            assert!(Image::from_png(invalid).is_err());
            assert!(validate_images(&[Image {
                data: STANDARD.encode(invalid),
                mime_type: "image/png".into(),
            }])
            .is_err());
        }
    }

    #[test]
    fn identity_policies_do_not_inherit_each_others_exceptions() {
        assert!(same_agent("sam", "alice/mac/sam"));
        assert!(!same_requester_identity("sam", "alice/mac/sam"));
        assert!(!matches_runner_target("sam", "alice/mac/sam"));

        assert!(matches_runner_target("*/MAC.local/sam", "alice/mac/sam"));
        assert!(!matches_runner_target("alice/mac/sam", "*/MAC.local/sam"));
        assert!(!same_requester_identity("*/MAC.local/sam", "alice/mac/sam"));
        assert!(same_requester_identity(
            " ALICE/MAC.local/sam ",
            "alice/mac/sam"
        ));
        assert!(!matches_runner_target(
            "ALICE/MAC.local/sam",
            "alice/mac/sam"
        ));
        assert!(same_requester_identity("rumi", "alice/mac/llm"));
        assert!(!matches_runner_target("rumi", "alice/mac/llm"));
        assert!(matches_runner_target("rumi", "llm"));
    }

    const CARD: &str = "1a24b34746a-1cb";

    /// hub 的四句追问回执都认成追问，卡号从正文里取得出来。
    #[test]
    fn followup_receipts_are_recognized() {
        for tail in [
            "正在执行：追问会在它下一次模型调用前插入这一轮",
            "正在执行，但执行端连接不在；这条追问已记在任务线，这一轮结束时会带进下一轮",
            "在排队：开始执行时会带上这条追问",
            "已带上这条追问继续（状态 running）；未新建卡",
        ] {
            let text = format!("任务 {CARD} {tail}");
            assert_eq!(legacy_tag(&text), TAG_FOLLOWUP, "{text}");
            assert_eq!(legacy_task_id(&text), CARD, "{text}");
        }
    }

    /// 回执后面再接别的话（用户原话被拼进同一行的旧记录）不认：宁可漏折，也不折走人的话。
    #[test]
    fn receipt_with_extra_words_is_not_a_followup() {
        let text = format!("任务 {CARD} 已带上这条追问继续（状态 running）；未新建卡 我还想说两句");
        assert_eq!(legacy_tag(&text), "");
        let text = format!("任务 {CARD} 正在执行：追问会在它下一次模型调用前插入这一轮 补一句");
        assert_eq!(legacy_tag(&text), "");
    }

    /// 派发那一档一字不动：旧的派发／建卡回执仍按派发认。
    #[test]
    fn dispatch_tags_stay_as_before() {
        assert_eq!(
            legacy_tag(&format!("已建卡 {CARD}，结论在卡里")),
            TAG_DISPATCH
        );
        assert_eq!(legacy_tag(&format!("任务 {CARD} 有结果")), TAG_DISPATCH);
        assert_eq!(legacy_tag("已并入 1a24baaeb90-38"), TAG_DISPATCH);
    }

    #[test]
    fn mull_round_trips_the_existing_wire_messages() {
        let request = serde_json::json!({
            "t": "ruminate",
            "id": "request",
            "prompt_template": "{{词A}} × {{词B}}",
            "pair": [
                {"label": "甲", "source": "词云", "excerpt": ""},
                {"label": "乙", "source": "笔记", "excerpt": "正文", "kind": "note"}
            ],
        });
        let message: ClientMsg = serde_json::from_value(request.clone()).unwrap();
        assert!(matches!(
            &message,
            ClientMsg::Mull { pair, .. } if pair[0].kind == MullKind::Keyword
                && pair[1].kind == MullKind::Note
        ));
        assert_eq!(serde_json::to_value(message).unwrap(), request);

        let reply = serde_json::json!({
            "t": "rumination_result",
            "id": "request",
            "result": {"Ok": {"label": "联结", "insight": "结果"}},
        });
        let message: ServerMsg = serde_json::from_value(reply.clone()).unwrap();
        assert!(matches!(
            &message,
            ServerMsg::MullResult { result: Ok(link), .. } if link.label == "联结"
        ));
        assert_eq!(serde_json::to_value(message).unwrap(), reply);

        // 当前 TUI 反思流与失败回执的冻结形状。
        let reflection = serde_json::json!({
            "t": "ruminate",
            "id": "request",
            "prompt_template": "给 {{词B}} 换个名字",
            "pair": [
                {"label": "反思", "source": "常驻词", "excerpt": "", "kind": "reflection"},
                {"label": "意图：建立回归", "source": "对话提取的 Loop 意图", "excerpt": "触发：缺陷；目标：回归", "kind": "conversation"}
            ]
        });
        let message: ClientMsg = serde_json::from_value(reflection.clone()).unwrap();
        assert_eq!(serde_json::to_value(message).unwrap(), reflection);
        let failed = serde_json::json!({
            "t": "rumination_result",
            "id": "request",
            "result": {"Err": "模型未返回有效联结"},
        });
        let message: ServerMsg = serde_json::from_value(failed.clone()).unwrap();
        assert!(matches!(
            &message,
            ServerMsg::MullResult { result: Err(reason), .. } if reason == "模型未返回有效联结"
        ));
        assert_eq!(serde_json::to_value(message).unwrap(), failed);
    }

    #[test]
    fn task_steps_omit_default_metadata_and_still_deserialize() {
        let value = serde_json::to_value(TaskStep {
            n: 1,
            title: "step".into(),
            summary: "summary".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"n": 1, "title": "step", "summary": "summary"})
        );
        assert_eq!(
            serde_json::from_value::<TaskStep>(value).unwrap(),
            TaskStep {
                n: 1,
                title: "step".into(),
                summary: "summary".into(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn packed_task_snapshots_round_trip() {
        let payload = pack_tasks(&[], &None).unwrap().unwrap();
        assert!(matches!(
            unpack_tasks(&payload).unwrap(),
            ServerMsg::Tasks { tasks, pool: None } if tasks.is_empty()
        ));
        assert!(unpack_tasks("!").is_err());
    }
}
