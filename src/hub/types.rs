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
    /// 失败或没做完就再派。房间任务默认开。`rumi send` 用派发字段决定。
    pub(super) loop_on: bool,
    pub(super) parent: String,
    /// 这条链已经自动续跑的次数，只用于总体上限。1 表示第一次执行。
    pub(super) iter: u32,
    /// 设了的话，启动前先告诉这个上游的等待方：下一棒的 id。
    pub(super) continue_of: Option<String>,
    pub(super) task: bool,
    pub(super) review_of: String,
    pub(super) goal: Option<String>,
    pub(super) chat: bool,
    pub(super) managed: bool,
    pub(super) submission_id: String,
    pub(super) foreground: bool,
    pub(super) priority: i32,
    pub(super) resources: Vec<String>,
    pub(super) depends_on: Vec<String>,
    pub(super) aide_wait: Option<crate::agent::aide_poll::HubWait>,
}

impl AskFlags {
    pub(super) fn task(watch: Option<String>) -> Self {
        Self {
            edit: false,
            rumi: false,
            images: Vec::new(),
            watch,
            relay_path: Vec::new(),
            loop_on: true,
            parent: String::new(),
            iter: 1,
            continue_of: None,
            task: false,
            review_of: String::new(),
            goal: None,
            chat: false,
            managed: false,
            submission_id: String::new(),
            foreground: false,
            priority: crate::jobs::task::AUTO_PRIORITY,
            resources: Vec::new(),
            depends_on: Vec::new(),
            aide_wait: None,
        }
    }
}

pub(super) const HUB_CHAT_HOST: &str = "__hub_chat__";

pub(super) enum LocalJobEvent {
    AidePoll {
        job_id: String,
        token: String,
        wait: crate::agent::aide_poll::HubWait,
        outcome: Result<crate::agent::aide_poll::HubPollOutcome, String>,
    },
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
    ToolAuthRequest {
        request: crate::agent::tool_auth::Request,
        reply: tokio::sync::oneshot::Sender<crate::agent::tool_auth::UserDecision>,
    },
}

pub(super) struct PendingToolAuth {
    pub(super) tool_name: String,
    pub(super) reply: Option<tokio::sync::oneshot::Sender<crate::agent::tool_auth::UserDecision>>,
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
    pub(super) loop_on: bool,
    pub(super) parent: String,
    /// 这条链已经自动续跑的次数，只用于总体上限。
    pub(super) iter: u32,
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
    #[serde(default)]
    pub(super) aide_wait: Option<crate::agent::aide_poll::HubWait>,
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

pub(super) struct CompactPending {
    pub(super) owner: String,
    pub(super) key: String,
    pub(super) covered: HashSet<String>,
}

#[derive(PartialEq, Eq)]
pub(super) struct AgentRouteRequest {
    pub(super) data: PathBuf,
    pub(super) text: String,
    pub(super) agents: Vec<crate::agent::local_intent::Agent>,
    pub(super) hosts: Vec<String>,
    pub(super) epoch: u64,
}
