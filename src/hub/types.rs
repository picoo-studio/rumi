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
    pub(super) parent: String,
    pub(super) task: bool,
    pub(super) goal: Option<String>,
    pub(super) room_context: Option<String>,
    pub(super) chat: bool,
    /// 点名对话：正常会话的基础上着重被点名执行器的 duty/usage 与工具。
    pub(super) mention: bool,
    pub(super) managed: bool,
    /// 定时运行：占专用槽位，不与用户任务抢。
    pub(super) cron: bool,
    pub(super) submission_id: String,
    pub(super) foreground: bool,
    pub(super) priority: i32,
    pub(super) resources: Vec<String>,
    pub(super) depends_on: Vec<String>,
    pub(super) create_spec: Option<rumi_core::protocol::TaskDispatchSpec>,
    /// 会话 lane 交接来的来源标识（来源会话 + 开卡那一轮）；后台派发不带。
    pub(super) origin: crate::ledger::task::TaskOrigin,
    /// 本次 assign 须建/更新任务卡（建卡入口）；普通续派不带。
    pub(super) create_card: bool,
    pub(super) require_new_card: bool,
    /// The current settlement will schedule after all of its writes.
    pub(super) defer_schedule: bool,
}

impl AskFlags {
    pub(super) fn task(watch: Option<String>) -> Self {
        Self {
            edit: false,
            rumi: false,
            images: Vec::new(),
            watch,
            parent: String::new(),
            task: false,
            goal: None,
            room_context: None,
            chat: false,
            mention: false,
            managed: false,
            cron: false,
            submission_id: String::new(),
            foreground: false,
            priority: crate::ledger::task::AUTO_PRIORITY,
            resources: Vec::new(),
            depends_on: Vec::new(),
            create_spec: None,
            origin: crate::ledger::task::TaskOrigin::default(),
            create_card: false,
            require_new_card: false,
            defer_schedule: false,
        }
    }
}

pub(super) const HUB_CHAT_HOST: &str = "__hub_chat__";

pub(super) enum LocalJobEvent {
    RoomMention {
        decision_id: String,
        mention: super::dispatch::mention::RoomMention,
        route: Result<crate::agent::llm::RoomMentionRoute, String>,
    },
    SessionUpdate {
        job_id: String,
        text: String,
    },
    ExecutorTasks {
        job_id: String,
        channel: Option<String>,
        reply: tokio::sync::oneshot::Sender<Vec<crate::agent::tools::task_read::ExecutorTask>>,
    },
    /// 点名会话请求准备执行器写动作草稿；reply 回即时校验回执，草稿另经确认码流程。
    ExecutorActionPrepare {
        job_id: String,
        action: String,
        arguments: serde_json::Map<String, serde_json::Value>,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    Prog {
        job_id: String,
        phase: Phase,
        text: String,
    },
    TaskEvent {
        job_id: String,
        action: String,
        target: String,
        result: String,
    },
    /// 定时运行经 Rig typed prompt 抽取结论后的异步回执。
    CronSettled {
        cron_id: String,
        run_id: String,
        result: Result<crate::integrations::cron::progress::Settlement, String>,
    },
    /// 本进程执行任务时回传的客户端消息，按 HUB_CHAT_HOST 入站处理。
    Client(ClientMsg),
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Job {
    pub(super) id: String,
    pub(super) scope: Scope,
    pub(super) asker: String,
    /// Assigned executor or explicitly qualified device target.
    pub(super) runner: String,
    /// Client that actually runs the job. Empty means runner is that client.
    pub(super) host: String,
    #[serde(default)]
    pub(super) execution_device: String,
    pub(super) to: Option<String>,
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) room_context: Option<String>,
    #[serde(skip)]
    pub(super) sent_text: String,
    pub(super) goal: String,
    pub(super) images: Vec<Image>,
    pub(super) answer: String,
    pub(super) status: String,
    #[serde(skip)]
    pub(super) execution: rumi_core::protocol::ExecutionState,
    #[serde(skip)]
    pub(super) session_id: String,
    pub(super) life: Life,
    pub(super) seq: u64,
    pub(super) edit: bool,
    pub(super) rumi: bool,
    /// Silent session to also receive this job's DM progress. Not a peer.
    pub(super) watch: Option<String>,
    pub(super) parent: String,
    pub(super) task: bool,
    pub(super) chat: bool,
    /// 点名对话：会话仍走正常 chat 循环，另着重被点名执行器的 duty/usage 与工具。
    #[serde(default)]
    pub(super) mention: bool,
    pub(super) isolated_stop: bool,
    /// 停止确认「job <id> 已停止」已回给对话里的用户：终态「已停止」不再进对话。
    #[serde(default)]
    pub(super) stop_acked: bool,
    pub(super) managed: bool,
    pub(super) submission_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) dispatch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) create_spec: Option<rumi_core::protocol::TaskDispatchSpec>,
    /// 来源会话与开卡那一轮（会话 lane 交接）；后台派发为空。
    #[serde(default, skip_serializing_if = "crate::ledger::task::TaskOrigin::is_empty")]
    pub(super) origin: crate::ledger::task::TaskOrigin,
    #[serde(default)]
    pub(super) accepted_ms: u64,
    /// 本轮实际开始执行的时间（ms）：定时单轮时间预算按它起算，排队等待不计入。
    #[serde(default)]
    pub(super) started_ms: u64,
    #[serde(default)]
    pub(super) heartbeat_ms: u64,
    /// 定时运行：占专用槽位，不与用户任务抢。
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
    /// 这一轮的调用数与耗时：终态用一次，缺省不落盘。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) turn: Option<rumi_core::protocol::TurnStats>,
    /// 上次把 inflight 进度行写进 log/jobs 的时间（只在内存里节流）。
    #[serde(skip)]
    pub(super) progress_archived_ms: u64,
    /// 已跑的轮数：任务线长任务进展播报的阈值与内容只看这个结构化字段。
    #[serde(skip)]
    pub(super) turns: u32,
    /// 上次向来源会话播报进展的时间（只在内存里，用于频率上限）。
    #[serde(skip)]
    pub(super) progress_ms: u64,
}

impl Job {
    pub(super) fn cron_only(&self) -> bool {
        // Legacy Cron jobs were managed task cards and still settle through that path.
        self.cron && !self.managed
    }

    /// 后台 lane：定时、任务执行、agent 派发。独立会话，输出不进聊天历史。
    /// 交互 lane（chat / foreground）只接用户消息触发的那一轮。
    pub(super) fn background(&self) -> bool {
        !self.chat && !self.foreground
    }
}

/// 这条快照行属于哪一种：卡上三种算后台，其余（对话、agent 派发）走聊天线。
pub(super) fn job_kind(job: &Job) -> &'static str {
    if job.managed {
        "managed_task"
    } else if job.task {
        "task"
    } else {
        ""
    }
}

/// 定时任务的终态只进任务线和执行日志；普通派单与对话的回答仍进聊天历史。
pub(super) fn hidden_report(job: &Job) -> bool {
    job.cron
}

/// 这张 job 挂在哪张任务卡上：自己按任务计，或已经登记了归属卡。
pub(super) fn card_owner(data: &Path, job: &Job) -> Option<String> {
    crate::ledger::task::owner(data, &job.id)
        .or_else(|| (job.task || job.managed).then(|| job.id.clone()))
}

/// 先读同名卡，再读登记的归属卡；不复制整张快照。
pub(super) fn inspect_job_card<T>(
    data: &Path,
    job: &Job,
    project: impl Fn(&crate::ledger::task::TaskRecord) -> T,
) -> Option<T> {
    use crate::ledger::task::inspect;
    inspect(data, &job.id, &project).or_else(|| {
        let card = card_owner(data, job)?;
        inspect(data, &card, project)
    })
}

/// 有没有卡。
///
/// 三种算有：自己按任务计、卡就是这条 job 自己（id 同名）、已经收进某张卡的名单。
/// 只是某张卡的前序（`parent`）不算——那种 job 还等在对话 lane 上，等着被退役。
///
/// 排队中的老 job 如果卡上已经有更晚的一条，就是被接替了，不算「排的是卡」：
/// 它照旧按对话排队，等退役；把它推去后台槽会跟新的一条抢着跑同一件事。
pub(super) fn carded(data: &Path, job: &Job) -> bool {
    if job.task || job.managed {
        return true;
    }
    inspect_job_card(data, job, |record| {
        job.life == Life::Inflight || record.jobs.last().is_none_or(|last| last == &job.id)
    })
    .unwrap_or(false)
}

/// 交互 lane（chat / foreground）只接没有卡的那一轮问答。
///
/// 落到哪条线看有没有卡，不看到来渠道：房间/私信进来的一句话一旦建了卡，
/// 排队的实体就是那张卡，必须让出对话 lane 去后台槽。否则一张长对话会把
/// 后面所有卡都堵在「等待对话任务」上，而后台槽位全是空的。
pub(super) fn interactive(data: &Path, job: &Job) -> bool {
    (job.chat || job.foreground) && !carded(data, job)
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
    /// 设备上报的执行器摘要（只存内存，断线即失）。
    pub(super) executors: Vec<rumi_core::protocol::ExecutorCard>,
    /// 设备上报的 MCP server 名（只存内存，供链接/身份提示）。
    pub(super) mcp_servers: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Context {
    #[serde(default)]
    pub(super) summary: String,
    #[serde(default)]
    pub(super) covered: HashSet<String>,
}
