//! Hub-owned data types shared across responsibility modules.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Life {
    Queued,
    Inflight,
}

pub(super) struct AskFlags {
    pub(super) edit: bool,
    pub(super) rumi: bool,
    pub(super) images: Vec<Image>,
    /// Silent dispatcher that should also receive DM progress.
    pub(super) watch: Option<String>,
    pub(super) relay_path: Vec<String>,
    pub(super) parent: String,
    pub(super) task: bool,
    pub(super) review_of: String,
    pub(super) goal: Option<String>,
    pub(super) chat: bool,
    pub(super) managed: bool,
    /// 定时任务派发的卡：占专用槽位，不与用户任务抢。
    pub(super) cron: bool,
    pub(super) submission_id: String,
    pub(super) foreground: bool,
    pub(super) priority: i32,
    pub(super) resources: Vec<String>,
    pub(super) depends_on: Vec<String>,
}

impl AskFlags {
    pub(super) fn task(watch: Option<String>) -> Self {
        Self {
            edit: false,
            rumi: false,
            images: Vec::new(),
            watch,
            relay_path: Vec::new(),
            parent: String::new(),
            task: false,
            review_of: String::new(),
            goal: None,
            chat: false,
            managed: false,
            cron: false,
            submission_id: String::new(),
            foreground: false,
            priority: crate::dispatch_log::task::AUTO_PRIORITY,
            resources: Vec::new(),
            depends_on: Vec::new(),
        }
    }
}

pub(super) const HUB_CHAT_HOST: &str = "__hub_chat__";

pub(super) enum LocalJobEvent {
    Prog {
        job_id: String,
        phase: Phase,
        text: String,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
    },
    TaskEvent {
        job_id: String,
        action: String,
        target: String,
        result: String,
    },
    /// 本进程执行任务时回传的客户端消息，按 HUB_CHAT_HOST 入站处理。
    Client(ClientMsg),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) id: String,
    pub(super) scope: Scope,
    pub(super) asker: String,
    pub(super) runner: String,
    /// Client that actually runs the job. Empty means runner is that client.
    pub(super) host: String,
    #[serde(default)]
    pub(super) execution_device: String,
    pub(super) to: Option<String>,
    pub(super) text: String,
    #[serde(skip)]
    pub(super) sent_text: String,
    pub(super) goal: String,
    pub(super) images: Vec<Image>,
    pub(super) answer: String,
    pub(super) status: String,
    #[serde(skip)]
    pub(super) execution: rumi_core::protocol::ExecutionState,
    pub(super) life: Life,
    pub(super) seq: u64,
    pub(super) edit: bool,
    pub(super) rumi: bool,
    /// Silent session to also receive this job's DM progress. Not a peer.
    pub(super) watch: Option<String>,
    pub(super) relay_path: Vec<String>,
    pub(super) parent: String,
    pub(super) task: bool,
    pub(super) review_of: String,
    pub(super) chat: bool,
    pub(super) isolated_stop: bool,
    pub(super) managed: bool,
    pub(super) submission_id: String,
    #[serde(default)]
    pub(super) accepted_ms: u64,
    #[serde(default)]
    pub(super) offline_since_ms: Option<u64>,
    #[serde(default)]
    pub(super) heartbeat_ms: u64,
    /// 定时任务派发的卡：占专用槽位，不与用户任务抢。
    #[serde(default)]
    pub(super) cron: bool,
    #[serde(default)]
    pub(super) foreground: bool,
    #[serde(default)]
    pub(super) priority: i32,
    #[serde(default)]
    pub(super) resources: Vec<String>,
    #[serde(default)]
    pub(super) depends_on: Vec<String>,
    #[serde(default)]
    pub(super) held: bool,
}

impl Job {
    /// 后台 lane：定时、任务执行、agent 派发。独立会话，输出不进聊天历史。
    /// 交互 lane（chat / foreground）只接用户消息触发的那一轮。
    pub(super) fn background(&self) -> bool {
        !self.chat && !self.foreground
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ReviewEvent {
    pub(super) asker: String,
    pub(super) runner: String,
    pub(super) goal: String,
    pub(super) result: String,
    pub(super) phase: String,
    #[serde(default)]
    pub(super) review_id: String,
}

/// One live socket. The map key is the person's name for the seat that holds it,
/// or `/{name}/{device}` for another device of that person.
pub(super) struct Seat {
    pub(super) person: String,
    pub(super) device: String,
    pub(super) kind: ClientKind,
    pub(super) sha: String,
    pub(super) update_state: String,
    pub(super) update_error: String,
    pub(super) deployment: Option<rumi_core::protocol::DeploymentState>,
    pub(super) agent: bool,
    pub(super) editor: bool,
    pub(super) gen: u64,
    /// Empty for old clients. Same person + device + session is one socket.
    pub(super) session: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Context {
    #[serde(default)]
    pub(super) summary: String,
    #[serde(default)]
    pub(super) covered: HashSet<String>,
}
