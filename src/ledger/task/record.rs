//! Persisted task model and invariants.

use super::*;
use crate::ledger;

pub const MISSING_ASSIGNEE: &str = "执行者已不存在，等待重新指派";

// Ignore retired data in saved records without accepting it on new requests.
fn deserialize_saved_dispatch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<rumi_core::protocol::TaskDispatchSpec>, D::Error> {
    let mut value = serde_json::Value::deserialize(deserializer)?;
    if let Some(output) = value
        .get_mut("output")
        .and_then(serde_json::Value::as_object_mut)
    {
        output.remove("store_session");
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

/// 对外三态口径：在办 / 等你决定 / 已结束。待提出人决定标记优先；
/// 账本 todo 与 doing 都归「在办」，具体是排队、正在做、自动复查还是卡住由展示层写明。
pub fn public_state_label(status: TaskStatus, await_owner: bool) -> &'static str {
    if await_owner {
        "等你决定"
    } else {
        match status {
            TaskStatus::Todo | TaskStatus::Doing => "在办",
            TaskStatus::Done => "已结束",
        }
    }
}

/// 任务生命周期状态：卡 ＝ 目标 ＋ TODO，只有三态。
///
/// `todo` 待派发／待处理，`doing` 执行中（含崩溃失联停留），`done` 已收尾结案。
/// 旧 8 态按设计映射读入：planned/queued→todo，running→doing，done→done，
/// paused/failed/not_executed/cancelled→todo 并附一行原因（见 [`parse_saved`]）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Todo,
    Doing,
    Done,
}

pub fn audit_submission(submission_id: &str) -> bool {
    submission_id.starts_with(AUDIT_SUBMISSION)
}

impl TaskStatus {
    /// 规范名与旧状态名都收：旧名按设计映射到三态，便于既有筛选与依赖注记平滑迁移。
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "todo" | "planned" | "queued" | "paused" | "blocked" | "failed" | "not_executed"
            | "cancelled" => Self::Todo,
            "doing" | "running" | "inflight" => Self::Doing,
            "done" | "accepted" => Self::Done,
            _ => return None,
        })
    }

    /// 全部规范状态名（三态），供只读枚举与 schema 使用。
    pub fn all() -> [Self; 3] {
        [Self::Todo, Self::Doing, Self::Done]
    }

    /// 已结案，不再进默认任务视图。
    pub(crate) fn is_closed(self) -> bool {
        matches!(self, Self::Done)
    }

    /// 执行已结束且任务结案；todo/doing 都仍待处理。
    pub(crate) fn is_execution_terminal(self) -> bool {
        matches!(self, Self::Done)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Doing => "doing",
            Self::Done => "done",
        }
    }

    /// job 阶段 → 任务状态；清理执行不等于删除任务。
    /// 崩溃失联（断线取消）停留在 doing，由重派或人工处理；其余停止回 todo。
    pub fn from_phase(phase: &str, result: &str) -> Option<Self> {
        Some(match phase {
            "queued" | "planned" => Self::Todo,
            "inflight" | "running" | "continue" | "handoff" => Self::Doing,
            "done" | "accepted" => Self::Done,
            "error" if result == "断线取消" => Self::Doing,
            "blocked" | "paused" | "cleared" | "cancelled" | "error" | "failed"
            | "not_executed" => Self::Todo,
            _ => return None,
        })
    }
}

/// 客户端未显式指定优先级时使用的线协议哨兵值。
pub const AUTO_PRIORITY: i32 = i32::MIN;

fn detect_url_links(text: &str) -> Vec<rumi_core::protocol::TaskExternalLink> {
    let mut links = Vec::new();
    for token in text.split_whitespace() {
        let url =
            token.trim_matches(|ch: char| matches!(ch, ')' | ']' | '}' | '，' | '。' | '"' | '\''));
        if !(url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("ws://")
            || url.starts_with("wss://"))
        {
            continue;
        }
        let open = crate::links::without_sensitive_query(url).to_string();
        let (kind, label, r#ref) = if let Some((_, id)) = url.split_once("/pull/") {
            (
                "pr".to_string(),
                "PR".to_string(),
                id.split(['/', '?', '#']).next().unwrap_or(url).to_string(),
            )
        } else if url.contains("/tree/") || url.contains("/compare/") {
            let branch = url
                .rsplit('/')
                .next()
                .unwrap_or(url)
                .split(['?', '#'])
                .next()
                .unwrap_or(url)
                .to_string();
            ("branch".to_string(), "分支".to_string(), branch)
        } else {
            ("other".to_string(), "外部链接".to_string(), open.clone())
        };
        maybe_push_external_link(
            &mut links,
            rumi_core::protocol::TaskExternalLink {
                kind,
                r#ref,
                open,
                label,
            },
        );
    }
    links
}

pub(super) fn auto_register_external_links(rec: &mut TaskRecord, ev: &JobEvent) {
    for link in detect_url_links(ev.text)
        .into_iter()
        .chain(detect_url_links(ev.result))
    {
        maybe_push_external_link(&mut rec.external_links, link);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    #[default]
    Simple,
    Planned,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Chat,
    Send,
    Slash,
    Audit,
    Agent,
    Api,
    /// 定时任务到点建的任务（submission_id 以 `cron:` 开头）。
    Cron,
}

/// 定时任务派发的 submission_id 前缀：`cron:<cron_id>:<run_id>`。
pub const CRON_SUBMISSION: &str = "cron:";
pub const AUDIT_SUBMISSION: &str = "audit:";

/// 从 submission_id 取定时任务 id。
pub fn cron_of(submission_id: &str) -> Option<&str> {
    let rest = submission_id.strip_prefix(CRON_SUBMISSION)?;
    rest.split(':').next().filter(|id| !id.is_empty())
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Send => "send",
            Self::Slash => "slash",
            Self::Audit => "audit",
            Self::Agent => "agent",
            Self::Api => "api",
            Self::Cron => "cron",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSource {
    pub kind: SourceKind,
    pub from: String,
    pub submission_id: String,
    /// 开出这张卡的来源会话（对话 lane 的记忆键：房间或某场私信）。
    /// 任务开场按它回读原会话上下文，不再把工具事件提炼成交接文字。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// 来源会话里开出这张卡的那一轮 job id。回程也按它把结果关联回原会话。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub anchor_job: String,
}

/// 会话 lane → 任务 lane 的交接来源标识。
///
/// `session` 是对话 lane 的记忆键（`room` / `dm-<a>-<b>`），`anchor_job` 是开出这张卡的
/// 那一轮对话 job id。任务开场按它回读原会话原文，回程按它把结果关联回原会话。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskOrigin {
    pub session: String,
    pub anchor_job: String,
}

impl TaskOrigin {
    pub fn is_empty(&self) -> bool {
        self.session.trim().is_empty() && self.anchor_job.trim().is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RequirementUpdate {
    pub source: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingContinuation {
    pub parent: String,
    pub runner: String,
    pub text: String,
    pub ready_at_ms: u64,
    pub watch: Option<String>,
    pub edit: bool,
    pub rumi: bool,
    pub submission_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReassignReceipt {
    pub(crate) runner: String,
    pub(crate) error: Option<String>,
    pub(crate) at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskRecord {
    pub id: String,
    pub parent_task: String,
    pub project: String,
    /// 建卡时显式指定的口径作用域；空则沿用 `project`，并始终叠加 global 生效口径。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub decision_scope: String,
    /// 建卡时钉到卡上的生效口径快照；后续替代不改写这里，便于核对任务依据哪一版。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<crate::ledger::decision::DecisionPin>,
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filing: Option<ledger::filing::Filing>,
    pub title: String,
    pub goal: String,
    pub original_request: String,
    pub requirement_updates: Vec<RequirementUpdate>,
    pub pending: Vec<PendingContinuation>,
    /// 通用异步复查信息：等待外部结果时挂在同一张卡上，由 Hub 到点续跑；
    /// 不新增任务状态，完成/停止/删除即清除。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredFollowUp>,
    #[serde(flatten)]
    pub(crate) historical_fields: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_links: Vec<rumi_core::protocol::TaskExternalLink>,
    pub source: TaskSource,
    pub status: TaskStatus,
    pub kind: TaskKind,
    pub scope: String,
    /// Persisted assignee (executor ID or qualified device target), not the execution device.
    pub runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_reassign: Option<ReassignReceipt>,
    pub execution_device: String,
    pub priority: i32,
    pub resources: Vec<String>,
    pub depends_on: Vec<String>,
    pub result: String,
    /// 范围与落点（计划元数据）。`scope` 字段是 room/dm。
    pub scope_note: String,
    pub no_go: Vec<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_saved_dispatch",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) dispatch_spec: Option<rumi_core::protocol::TaskDispatchSpec>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) dispatch_id: String,
    /// 内部执行驱动；缺省走 Rumi，不是新执行器或任务状态。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent_driver: Option<rumi_core::protocol::AgentDriverSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_write: Option<ArtifactWrite>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) delivery_job: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) delivery_result: String,
    /// 收尾时执行器单独写出的、给人看的短结论（RUMI_CONCLUSION）。
    /// 回对话与详情首屏只展示它；完整交付仍在 delivery_result / result。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conclusion: String,
    /// Commit sha reported by executor output (RUMI_COMMIT marker).
    pub commit_sha: String,
    /// Files reported with commit sha.
    pub commit_files: Vec<String>,
    /// Commit message/title reported with the commit marker.
    pub commit_message: String,
    /// 交付前自验的结构化结果（RUMI_SELFCHECK marker）：实测测试/基线、差异、交付物。
    /// 每轮回执覆盖；no_change 存在即执行器结构化声明本轮无事可做。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_check: Option<DeliverySelfCheck>,
    /// 连续收尾判断「未完成」次数：第 4 次仍判未完成时强制收尾，剩余差距写进 result。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub finalize_failures: u32,
    /// 交付结果判定（独立于三态，不是第四个状态）：办成了 / 确认无需改动 /
    /// 没办成待决定 / 已停止。判「办成了」必须带证据，见 [`DeliveryVerdict`]。
    #[serde(default, skip_serializing_if = "verdict_is_unknown")]
    pub delivery_verdict: DeliveryVerdict,
    /// 收尾收敛后的待提出人拍板标记（可机读）：close＝stop 结案，
    /// continue＝start/resume/改派/追加要求续跑；默认 close。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_decision: Option<OwnerDecision>,
    pub refs: Vec<String>,
    /// Sources stay executable and readable; only their list projection is superseded.
    pub merged_from: Vec<String>,
    pub steps: Vec<TaskStep>,
    /// 卡内事件窗口。超过预算的早期事件整条移到 `log/task/event/<id>.json`，不丢。
    #[serde(default)]
    pub events: Vec<TaskStep>,
    /// 已移到侧车文件的早期事件条数；卡内 `events` 是其后的窗口。
    #[serde(default)]
    pub events_archived: u32,
    /// 下一个要跑（或正在跑）的步骤序号；0 表示没有步骤或全部完成。
    pub cursor: u32,
    pub jobs: Vec<String>,
    /// 用户按了暂停：当前 job 的「已停止」终态记成 paused 而不是 cancelled。
    pub pause_req: bool,
    /// 用户删除了：tasks 页 / 列表不再显示。只决定可见性，与归档/收口正交。
    pub deleted: bool,
    /// 归档清理后指向归档目录；空 = 记录仍在原处。只存路径，不再塞自动收口标记。
    pub archived: String,
    /// 自动收口（完成且没活干 / 已取消）：记录仍在原处，只是不用再跟。
    /// 旧数据塞在 `archived` 里的 auto/* 标记由 [`migrate_legacy`] 搬到这里。
    #[serde(default)]
    pub auto_closed: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// 最近一次真实进展的时间：由落盘时的进展指纹变化触发，记账/去重这类写不刷新。
    /// 停住判定里的「在跑却多久没进展」拿它算，不再拿会被任意写刷新的 `updated_ms` 猜。
    #[serde(default)]
    pub last_progress_ms: u64,
    /// 首次声明受阻（`self_check.blocked`）的时间；受阻清掉即清空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_since_ms: Option<u64>,
    /// 停住报警去重状态：规则号 → 上一次报警（时间/次数/状态签名）。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alarms: std::collections::BTreeMap<String, AlarmMark>,
    /// 上次落盘时的进展指纹（内部比较用）：只有指纹变了才推进 `last_progress_ms`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) progress_key: String,
}

/// 单张卡某条停住规则的上一次报警记录，只用于去重与升级，不是第二个状态机。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlarmMark {
    /// 上一次真正发出去的时间。
    pub last_ms: u64,
    /// 这条规则累计报过几次。
    pub count: u32,
    /// 报警当时的违规状态签名：变了就立刻再报，不用等间隔。
    pub sig: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArtifactWrite {
    job_id: String,
    action: String,
    target: String,
    ts: u64,
}

impl TaskRecord {
    /// 有可回读的回执：回执落盘不为复核，为出问题时能翻。
    pub(crate) fn has_delivery(&self) -> bool {
        !self.delivery_job.is_empty() && !self.delivery_result.trim().is_empty()
    }

    pub(crate) fn receipt_ref(&self) -> Option<rumi_core::protocol::TaskReceiptRef> {
        (!self.dispatch_id.is_empty() && self.has_delivery()).then(|| {
            rumi_core::protocol::TaskReceiptRef {
                dispatch_id: self.dispatch_id.clone(),
                receipt_id: self.delivery_job.clone(),
            }
        })
    }

    pub(crate) fn current_delivery_result(&self) -> &str {
        &self.delivery_result
    }

    pub(crate) fn delivery_state(&self) -> serde_json::Value {
        serde_json::json!({
            "artifact_written": self.artifact_write,
            "dispatch_id": (!self.dispatch_id.is_empty()).then_some(&self.dispatch_id),
            "receipt": self.receipt_ref(),
            "execution_delivered": self.has_delivery().then_some(&self.delivery_job),
            "self_check": self.self_check,
            "agent_driver": self.agent_driver,
            // 通用异步复查：存在即表示这张卡在等待外部结果，下一次何时复查；无则 null。
            "deferred": self.deferred,
            // 待提出人拍板（结案或继续）的结构化标记；无则 null。
            "owner_decision": self.owner_decision,
            // 交付状态枚举（只读筛选口径）：none=未派单 / awaiting=已派单待回执 / delivered=已有回执。
            "delivery": self.delivery_label(),
            // 完成定论来自收尾判断：done 即完成，其余仍在 todo/doing。
            "completion": { "complete": self.status == TaskStatus::Done },
            // 交付结果判定（独立于三态）：succeeded / no_change / unfinished / stopped / unknown。
            "verdict": self.delivery_verdict.as_str(),
        })
    }

    /// 进展指纹：把「推进了这件事」的字段归一成一段文本，落盘时比对。
    /// 刻意不含 `updated_ms`、`alarms`、`progress_key`、受阻起点、复查派发失败计数——
    /// 这些写只是记账，不代表有人在推进，不能把「多久没进展」的时钟清零。
    pub(crate) fn progress_signature(&self) -> String {
        let deferred = self.deferred.as_ref().map(|d| {
            (
                d.work_id.clone(),
                d.attempts,
                d.next_check_at_ms,
                d.deadline_ms,
                d.last_probe_at_ms,
            )
        });
        let steps: Vec<_> = self
            .steps
            .iter()
            .map(|step| (step.n, step.status, step.summary.clone()))
            .collect();
        let payload = serde_json::json!({
            "status": self.status,
            "cursor": self.cursor,
            "steps": steps,
            "result": self.result,
            "pending": self.pending.len(),
            "deferred": deferred,
            "owner": self.owner_decision.as_ref().map(|owner| owner.raised_ms),
            "blocked": self
                .self_check
                .as_ref()
                .and_then(|check| check.blocked.as_ref().map(|note| note.reason.clone())),
            "runner": self.runner,
            "pause_req": self.pause_req,
            "deleted": self.deleted,
            "auto_closed": self.auto_closed,
            "conclusion": self.conclusion,
            "delivery": self.delivery_result,
            "verdict": self.delivery_verdict.as_str(),
        });
        crate::sha256_hex(payload.to_string().as_bytes())
    }

    /// 是否已退出默认会话活跃视图：已完成、已删除、已归档、自动收口。
    pub(crate) fn is_inactive_for_session(&self) -> bool {
        self.deleted
            || self.archive_moved()
            || self.auto_closed
            || self.status.is_closed()
    }

    /// 交付状态三态枚举，供只读枚举按交付状态筛任务。
    pub(crate) fn delivery_label(&self) -> &'static str {
        if self.has_delivery() {
            "delivered"
        } else if !self.dispatch_id.is_empty() {
            "awaiting"
        } else {
            "none"
        }
    }

    pub(super) fn observe_artifact_write(&mut self, event: &ToolEvent) {
        let writes_artifact = event.is_write_action();
        if writes_artifact
            && event.succeeded()
            && !event.target.is_empty()
            && self
                .artifact_write
                .as_ref()
                .is_none_or(|write| write.ts < event.ts)
        {
            self.artifact_write = Some(ArtifactWrite {
                job_id: event.job_id.clone(),
                action: event.action.clone(),
                target: event.target.clone(),
                ts: event.ts,
            });
        }
    }
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

fn verdict_is_unknown(value: &DeliveryVerdict) -> bool {
    value.is_unknown()
}

/// 待提出人拍板的结构化标记：收尾判断连续判未完成且执行器声明无事可做时落卡，
/// 停止自动续派。提出人 stop＝结案（close），start/resume/改派/追加要求＝继续（continue）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OwnerDecision {
    /// 收敛原因（为什么交提出人）。
    pub reason: String,
    /// 收敛时剩余的差距清单。
    pub gaps: Vec<String>,
    /// 提出人不明确选择时的默认动作：close。
    pub default: String,
    pub raised_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct CommitReceipt {
    sha: String,
    files: Vec<String>,
    message: String,
}

/// 交付前自验的结构化回执（RUMI_SELFCHECK marker）。基线以实测为准，
/// 不引用历史报告里的测试总数。no_change 是本轮无事可做的一等声明（理由＋依据）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeliverySelfCheck {
    /// 本轮相关测试通过数（实测）。
    pub tests_passed: u32,
    /// 实测基线通过数（git stash 或等价方式当场测得）。
    pub baseline_passed: u32,
    /// 改后与基线的差异说明（新增/回归）。
    pub diff_note: String,
    /// 交付物路径（相对 worktree）。
    pub artifacts: Vec<String>,
    /// 交付 commit。
    pub commit: String,
    /// 可复跑的验证命令。
    pub command: String,
    /// 本轮无事可做的声明（理由＋依据）；存在即视为执行器声明无新改动。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_change: Option<NoChangeNote>,
    /// 本轮受阻、无法按目标完成的声明（理由＋依据）；存在即禁止自动结案。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<NoChangeNote>,
    /// 收工 TODO 写回（命令式执行器无计划上报工具时的写回通道）：
    /// 只更新已有步骤的状态/摘要/no_change 登记，不新建、不删除步骤。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<rumi_core::protocol::Todo>,
}

fn parse_commit_receipt(result: &str) -> Option<CommitReceipt> {
    let marker = result
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix("RUMI_COMMIT "))?;
    let receipt: CommitReceipt = serde_json::from_str(marker).ok()?;
    let sha = receipt.sha.trim();
    if !(7..=40).contains(&sha.len()) || !sha.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let files: Vec<String> = receipt
        .files
        .iter()
        .map(|file| file.trim().to_string())
        .filter(|file| !file.is_empty())
        .collect();
    if files.is_empty() {
        return None;
    }
    Some(CommitReceipt {
        sha: sha.to_string(),
        files,
        message: receipt.message.trim().to_string(),
    })
}

pub(crate) fn apply_commit_receipt_from_result(rec: &mut TaskRecord, result: &str) {
    if let Some(receipt) = parse_commit_receipt(result) {
        rec.commit_sha = receipt.sha;
        rec.commit_files = receipt.files;
        rec.commit_message = receipt.message;
    }
}

/// 结构化标记后面的间隔：空白、半角/全角冒号、代码围栏与 `json` 语言标签。
/// 只跳过间隔，不在间隔里推断语义。
fn skip_marker_gap(mut text: &str) -> &str {
    loop {
        let trimmed = text
            .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '：' | '`'));
        let tagged = if let Some(rest) = trimmed.strip_prefix("json") {
            if rest.starts_with([' ', '\n', '\t', '\r', '`', '{', '[']) {
                rest
            } else {
                trimmed
            }
        } else {
            trimmed
        };
        let next = tagged
            .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '：' | '`'));
        if next.len() == text.len() {
            return next;
        }
        text = next;
    }
}

/// 按括号配对截一段 JSON：忽略字符串字面量与转义，允许跨行。
/// 围栏代码块、跨行打印、JSON 后跟一句中文说明都能截出完整负载。
fn balanced_slice(src: &str, open: char, close: char) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in src.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            continue;
        }
        if ch == open {
            depth += 1;
            continue;
        }
        if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&src[..index + ch.len_utf8()]);
            }
        }
    }
    None
}

/// 标记负载：同一份回执里最后一处 `marker` 起算能拿到的结构化对象，从后往前试。
/// 只认显式标记；容忍围栏、冒号、跨行 JSON、JSON 后的补充说明，以及只写
/// `todos: [...]` 的写法（包成 `{"todos": ...}`）。仍不做自然语言推断。
fn marker_payloads(text: &str, marker: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let hits: Vec<usize> = text.match_indices(marker).map(|(idx, _)| idx).collect();
    for idx in hits.into_iter().rev() {
        let rest = skip_marker_gap(&text[idx + marker.len()..]);
        let value = if rest.starts_with('{') {
            balanced_slice(rest, '{', '}')
                .and_then(|slice| serde_json::from_str::<serde_json::Value>(slice).ok())
        } else if let Some(after) = rest.strip_prefix("todos") {
            balanced_slice(skip_marker_gap(after), '[', ']')
                .and_then(|slice| serde_json::from_str::<serde_json::Value>(slice).ok())
                .map(|todos| serde_json::json!({ "todos": todos }))
        } else {
            None
        };
        if let Some(value) = value {
            out.push(value);
        }
    }
    out
}

fn parse_self_check(result: &str) -> Option<DeliverySelfCheck> {
    let mut check: DeliverySelfCheck = marker_payloads(result, "RUMI_SELFCHECK")
        .into_iter()
        .find_map(|value| serde_json::from_value::<DeliverySelfCheck>(value).ok())?;
    check.diff_note = check.diff_note.trim().to_string();
    check.commit = check.commit.trim().to_string();
    check.command = check.command.trim().to_string();
    check.artifacts = check
        .artifacts
        .iter()
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect();
    if let Some(note) = check.no_change.as_mut() {
        note.reason = note.reason.trim().to_string();
        note.evidence = note.evidence.trim().to_string();
    }
    for todo in &mut check.todos {
        todo.summary = todo.summary.trim().to_string();
        if let Some(note) = todo.no_change.as_mut() {
            note.reason = note.reason.trim().to_string();
            note.evidence = note.evidence.trim().to_string();
        }
    }
    Some(check)
}

/// 解析执行器单独写出的结论：RUMI_CONCLUSION {"text":"..."}。只认这条结构化标记；
/// 标记后直接跟一段文字（`RUMI_CONCLUSION: ...`）时取同一行那段文字。
pub(crate) fn parse_conclusion(result: &str) -> Option<String> {
    for value in marker_payloads(result, "RUMI_CONCLUSION") {
        if let Some(text) = value.get("text").and_then(|text| text.as_str()) {
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    let hits: Vec<usize> = result
        .match_indices("RUMI_CONCLUSION")
        .map(|(idx, _)| idx)
        .collect();
    for idx in hits.into_iter().rev() {
        let rest = skip_marker_gap(&result[idx + "RUMI_CONCLUSION".len()..]);
        let line = rest
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches('`')
            .trim();
        if !line.is_empty() && !line.starts_with('{') {
            return Some(line.to_string());
        }
    }
    None
}

pub(crate) fn apply_conclusion_from_result(rec: &mut TaskRecord, result: &str) {
    // 短结论随本轮回执更新；本轮没写就不沿用上一轮的成功/受阻结论。
    rec.conclusion = parse_conclusion(result).unwrap_or_default();
}

pub(crate) fn apply_self_check_from_result(rec: &mut TaskRecord, result: &str) {
    // 每轮回执覆盖：上一轮的「无事可做」声明不带到做了新改动的一轮。
    rec.self_check = parse_self_check(result);
}

/// 当前活动步骤序号：cursor 指向的步骤，或第一个运行中／待跑步骤，兜底最后一步。
pub fn active_step_n(rec: &TaskRecord) -> u32 {
    rec.steps
        .iter()
        .find(|step| step.n == rec.cursor)
        .or_else(|| {
            rec.steps
                .iter()
                .find(|step| step.status == StepStatus::Running)
        })
        .or_else(|| {
            rec.steps
                .iter()
                .find(|step| step.status == StepStatus::Pending)
        })
        .or_else(|| rec.steps.last())
        .map_or(1, |step| step.n)
}

/// 旧自动收口标记：完成且确实没活干。历史上塞在 `archived` 里，现在仅用于
/// [`migrate_legacy`] 识别存量卡并搬进独立的 `auto_closed` 布尔；新代码不再写它。
///
/// 与 [`archive_clean`](ledger::archive_clean) 写的归档目录路径区分：那种值代表
/// 文件已搬走，这个标记只代表「不用再跟」，记录与日志仍在原处，按 id 照常可读。
pub const AUTO_ARCHIVED: &str = "auto/done";

/// 旧自动收口标记：已取消的卡同样没活干。同 [`AUTO_ARCHIVED`]，仅供迁移识别。
pub const AUTO_CANCELLED: &str = "auto/cancelled";

/// `archived` 是否仍是旧自动收口标记（而非归档目录路径）。
fn is_auto_marker(archived: &str) -> bool {
    archived == AUTO_ARCHIVED || archived == AUTO_CANCELLED
}

impl TaskRecord {
    /// 自动收口：记录还在原处，只是不用再跟。兼容尚未迁移的旧标记。
    pub fn auto_closed(&self) -> bool {
        self.auto_closed || is_auto_marker(&self.archived)
    }

    /// 文件已搬进归档目录（`archived` 现在只存路径）。
    pub fn archive_moved(&self) -> bool {
        !self.archived.is_empty() && !is_auto_marker(&self.archived)
    }

    /// 已收口（自动收口或归档搬走）：不再跟进、不上待验收板、不发收口通知。
    /// 统一替代旧代码里散落的 `archived.is_empty()` 判断。
    pub fn closed_off(&self) -> bool {
        self.auto_closed() || self.archive_moved()
    }
}

/// 「确实没活干」：收尾判断通过（Done）且步骤全 done/skipped/无需改动。
fn done_no_work_left(rec: &TaskRecord) -> bool {
    rec.status == TaskStatus::Done
        && !rec.steps.iter().any(|step| {
            !matches!(
                step.status,
                StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
            )
        })
}

/// 是否该自动收口：完成且确实没活干。todo/doing 仍要人看，一律不收口。
fn should_auto_close(rec: &TaskRecord) -> bool {
    rec.status == TaskStatus::Done && done_no_work_left(rec)
}

/// 保存路径上按完成情况收口：满足条件置 `auto_closed`，条件消失（续跑、追加要求、换终态）就撤。
///
/// 只碰自动收口布尔；已删除的卡、archive_clean 写的归档路径一律不动。
/// 存量卡不批量迁移：下一次保存自然收口。
pub(super) fn sync_auto_archive(rec: &mut TaskRecord) {
    if rec.deleted || rec.archive_moved() {
        return;
    }
    rec.auto_closed = should_auto_close(rec);
}

/// 上一轮字段清理 retired 的只写内核键：读盘/落盘时清掉，不再随保存原样保留。
/// 执行器注入的业务键（如 `executor_sessions`、`workflow_id`、`iteration` 等）
/// 不在此列——内核不固化也不删除执行器业务字段，一律原样保留。
const RETIRED_KERNEL_FIELDS: [&str; 4] = [
    "queue_seq",
    "empty_continue_streak",
    "technical_continue_streak",
    "technical_continue_error",
];

/// 读盘/落盘边界的一次性收口迁移（幂等）。存量卡不批量改写，下一次读写自然收口：
///
/// 1. `archived` 里的自动收口标记（auto/done、auto/cancelled）搬进独立的 `auto_closed`
///    布尔，`archived` 从此只存归档目录路径。`deleted` 与终态一律不动，可见状态不变。
/// 2. 清掉 [`RETIRED_KERNEL_FIELDS`] 这 4 个只写内核键。
pub(crate) fn migrate_legacy(rec: &mut TaskRecord) {
    if is_auto_marker(&rec.archived) {
        rec.auto_closed = true;
        rec.archived.clear();
    }
    for key in RETIRED_KERNEL_FIELDS {
        rec.historical_fields.remove(key);
    }
}

/// 读盘入口：新格式直接解析；旧 8 态快照按设计第六节映射到三态，
/// paused/failed/not_executed/cancelled 附一行原因。历史快照（版本存档）不经过这里，不删不改。
/// 已移除的顶层字段由 `historical_fields` flatten 原样留底。
pub(crate) fn parse_saved(bytes: &[u8]) -> Option<TaskRecord> {
    if let Ok(mut rec) = serde_json::from_slice::<TaskRecord>(bytes) {
        migrate_legacy(&mut rec);
        return Some(rec);
    }
    let mut value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    migrate_status_value(&mut value)?;
    let mut rec: TaskRecord = serde_json::from_value(value).ok()?;
    migrate_legacy(&mut rec);
    Some(rec)
}

/// 旧状态名 → 三态（设计第六节）。返回旧名供附注原因；已是三态返回 None。
fn legacy_status_mapped(old: &str) -> Option<(&'static str, Option<&'static str>)> {
    match old {
        "planned" | "queued" => Some(("todo", None)),
        "running" => Some(("doing", None)),
        "done" => Some(("done", None)),
        "paused" | "blocked" => Some((
            "todo",
            Some("原状态 paused：执行已停止，回到 todo 待重派或人工处理"),
        )),
        "failed" => Some(("todo", Some("原状态 failed：上次执行失败，回到 todo 待重派"))),
        "not_executed" => Some((
            "todo",
            Some("原状态 not_executed：未执行，回到 todo 待重新派发"),
        )),
        "cancelled" => Some((
            "todo",
            Some("原状态 cancelled：已停止，回到 todo 待重派或人工处理"),
        )),
        _ => None,
    }
}

fn migrate_status_value(value: &mut serde_json::Value) -> Option<()> {
    let old = value.get("status")?.as_str()?.to_string();
    let (new, reason) = legacy_status_mapped(&old)?;
    value["status"] = serde_json::Value::String(new.to_string());
    // 旧需求更新里的验收文字并入需求正文，不丢内容。
    if let Some(updates) = value
        .get_mut("requirement_updates")
        .and_then(serde_json::Value::as_array_mut)
    {
        for update in updates {
            let acceptance = update
                .get("acceptance")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if !acceptance.is_empty() {
                let text = update
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if !text.contains(&acceptance) {
                    update["text"] = serde_json::Value::String(format!(
                        "{text}\n（原验收要求：{acceptance}）"
                    ));
                }
            }
        }
    }
    if let Some(reason) = reason {
        let result = value
            .get("result")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        // 幂等：同一原因只附一次。
        if !result.contains(reason) {
            let merged = if result.trim().is_empty() {
                reason.to_string()
            } else {
                format!("{result}\n{reason}")
            };
            value["result"] = serde_json::Value::String(merged);
        }
    }
    Some(())
}

/// hub 留档时的一次 job 快照。
#[derive(Debug, Clone, Default)]
pub struct JobEvent<'a> {
    pub id: &'a str,
    pub parent: &'a str,
    pub from: &'a str,
    pub runner: &'a str,
    pub execution_device: &'a str,
    pub phase: &'a str,
    pub text: &'a str,
    pub goal: Option<&'a str>,
    pub result: &'a str,
    pub kind: &'a str,
    pub scope: &'a str,
    pub submission_id: &'a str,
    pub dispatch_id: &'a str,
    pub create_spec: Option<&'a rumi_core::protocol::TaskDispatchSpec>,
    pub agent_driver: Option<&'a rumi_core::protocol::AgentDriverSpec>,
    pub origin: Option<&'a TaskOrigin>,
    pub ts: u64,
}
