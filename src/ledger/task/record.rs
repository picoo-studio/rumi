//! Persisted task model and invariants.

use super::*;
use crate::ledger;

/// Shown when a task's assignee is an archived executor and work cannot start.
pub const RETIRED_ADAPTER: &str =
    "旧版执行适配器已退出，未启动任务；请用独立执行器新建任务，原回执保留";

pub const MISSING_ASSIGNEE: &str = "执行者已不存在，等待重新指派";
pub(super) const VERIFY_MISSING_REASON: &str = "验收依据未逐条回报，不能标记完成";
pub(super) const VERIFY_ESCALATE_THRESHOLD: u32 = 2;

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

/// 任务生命周期状态。
///
/// 状态收敛：旧 `blocked` 与 `paused` 语义重复（都是「已停止、可续跑、等待外部条件」），
/// 合并为 `Paused`。阻塞细分（待决问题／回执补验／编排升级）不再各占一个状态，
/// 改由上下文字段派生（见 [`TaskRecord::is_blocked`]／[`TaskRecord::display_status`]）。
/// 旧账本里的 `"blocked"` 经 serde alias 迁移读成 `Paused`，原文不丢、可读不变。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Planned,
    Queued,
    Running,
    /// 可续跑（含 hub 重启后失联、验收补验、旧 blocked 迁移）。
    #[serde(alias = "blocked")]
    Paused,
    Done,
    Failed,
    NotExecuted,
    /// 用户停止，不可续跑。
    Cancelled,
}

pub fn audit_submission(submission_id: &str) -> bool {
    submission_id.starts_with(AUDIT_SUBMISSION)
}

impl TaskStatus {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        // 旧状态名 blocked 作为 paused 的别名仍可筛选，便于既有调用方平滑迁移。
        if name == "blocked" {
            return Some(Self::Paused);
        }
        [
            Self::Planned,
            Self::Queued,
            Self::Running,
            Self::Paused,
            Self::Done,
            Self::Failed,
            Self::NotExecuted,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|status| status.as_str() == name)
    }

    /// 全部规范状态名（收敛后 8 个），供只读枚举与 schema 使用。
    pub fn all() -> [Self; 8] {
        [
            Self::Planned,
            Self::Queued,
            Self::Running,
            Self::Paused,
            Self::Done,
            Self::Failed,
            Self::NotExecuted,
            Self::Cancelled,
        ]
    }

    /// 已结案，不再进默认任务视图。执行失败或未执行的卡仍需处理。
    pub(crate) fn is_closed(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    /// 执行已结束，不等于任务已结案。
    pub(crate) fn is_execution_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::NotExecuted | Self::Cancelled
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::NotExecuted => "not_executed",
            Self::Cancelled => "cancelled",
        }
    }

    /// job 阶段 → 任务状态；清理执行不等于删除任务。
    pub fn from_phase(phase: &str, result: &str) -> Option<Self> {
        Some(match phase {
            "queued" => Self::Queued,
            "inflight" | "running" | "continue" | "handoff" => Self::Running,
            // 旧 blocked 阶段并入 paused；阻塞细分由上下文派生。
            "blocked" => Self::Paused,
            "done" | "accepted" => Self::Done,
            "error" if result == rumi_core::protocol::STOPPED => Self::Cancelled,
            "error" if result == "断线取消" => Self::Paused,
            "paused" | "cleared" => Self::Paused,
            "cancelled" => Self::Cancelled,
            "planned" => Self::Planned,
            "error" | "failed" => Self::Failed,
            "not_executed" => Self::NotExecuted,
            _ => return None,
        })
    }
}

/// 客户端未显式指定优先级时使用的线协议哨兵值。
pub const AUTO_PRIORITY: i32 = i32::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityTier {
    /// 阻塞问题，需优先处理。
    P0,
    /// 功能问题，影响业务能力。
    P1,
    /// 体验优化，非阻塞改进。
    P2,
}

impl PriorityTier {
    pub fn code(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Self::P0 => "阻塞问题",
            Self::P1 => "功能问题",
            Self::P2 => "体验优化",
        }
    }

    /// Internal scheduler rank; the user-facing number is the tier suffix.
    pub fn scheduler_value(self) -> i32 {
        match self {
            Self::P0 => 2,
            Self::P1 => 1,
            Self::P2 => 0,
        }
    }
}

pub fn tier_from_priority(priority: i32) -> PriorityTier {
    if priority >= PriorityTier::P0.scheduler_value() {
        PriorityTier::P0
    } else if priority == PriorityTier::P1.scheduler_value() {
        PriorityTier::P1
    } else {
        PriorityTier::P2
    }
}

pub fn infer_priority(text: &str) -> i32 {
    let lower = text.to_lowercase();
    let blocker = [
        "阻塞",
        "blocker",
        "无法继续",
        "不能继续",
        "中断发布",
        "中断上线",
        "服务不可用",
        "宕机",
        "崩溃",
        "panic",
        "卡住",
    ];
    if blocker.iter().any(|token| lower.contains(token)) {
        return PriorityTier::P0.scheduler_value();
    }
    let optimize = [
        "体验", "优化", "文案", "样式", "ui", "交互", "易用", "排版", "美化",
    ];
    if optimize.iter().any(|token| lower.contains(token)) {
        return PriorityTier::P2.scheduler_value();
    }
    PriorityTier::P1.scheduler_value()
}

pub(super) fn maybe_push_external_link(
    links: &mut Vec<rumi_core::protocol::TaskExternalLink>,
    mut link: rumi_core::protocol::TaskExternalLink,
) -> Option<&rumi_core::protocol::TaskExternalLink> {
    link.kind = link.kind.trim().to_lowercase();
    link.r#ref = link.r#ref.trim().to_string();
    link.open = link.open.trim().to_string();
    link.label = link.label.trim().to_string();
    if link.kind.is_empty() || link.r#ref.is_empty() || link.open.is_empty() {
        return None;
    }
    if let Some(index) = links.iter().position(|existing| {
        existing.kind == link.kind
            && existing.r#ref == link.r#ref
            && existing.open == link.open
            && existing.label == link.label
    }) {
        return Some(&links[index]);
    }
    links.push(link);
    links.last()
}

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
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RequirementUpdate {
    pub source: String,
    pub text: String,
    pub acceptance: String,
}

pub use rumi_core::protocol::AcceptanceResult;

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
    pub review_of: String,
    pub submission_id: String,
    pub to: Option<String>,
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
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filing: Option<ledger::filing::Filing>,
    pub title: String,
    pub goal: String,
    pub original_request: String,
    pub requirement_updates: Vec<RequirementUpdate>,
    pub pending: Vec<PendingContinuation>,
    pub confirmation: Option<rumi_core::protocol::TaskConfirmation>,
    #[serde(default, deserialize_with = "checkpoint_or_default")]
    pub(crate) checkpoint: TaskCheckpoint,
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
    /// 旧自由整数优先级的原值。迁移到合法档位后留底备查，不再静默塌成 P0。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_priority: Option<i32>,
    pub resources: Vec<String>,
    pub depends_on: Vec<String>,
    pub result: String,
    /// 范围与落点（计划元数据）。`scope` 字段是 room/dm。
    pub scope_note: String,
    pub no_go: Vec<String>,
    pub acceptance: Vec<String>,
    pub acceptance_result: Vec<AcceptanceResult>,
    /// 塞种子后旧结论仍保留可核对，但已不覆盖新要求：标 stale，下一次 verify 清掉。
    pub acceptance_stale: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_saved_dispatch",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) dispatch_spec: Option<rumi_core::protocol::TaskDispatchSpec>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) dispatch_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) delivery_dispatch_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) artifact_write: Option<ArtifactWrite>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) delivery_job: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) delivery_result: String,
    /// Commit sha reported by executor output (RUMI_COMMIT marker).
    pub commit_sha: String,
    /// Files reported with commit sha.
    pub commit_files: Vec<String>,
    /// Commit message/title reported with the commit marker.
    pub commit_message: String,
    /// A missing/malformed verification report gets one repair per execution chain.
    pub verification_repair_attempted: bool,
    /// Last job id that triggered verification-repair downgrade/escalation.
    pub verification_repair_job: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub verification_rejected_ms: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) verification_rejected_checks: Vec<String>,
    /// Consecutive completion-gate failures in current repair loop.
    pub verification_repair_failures: u32,
    /// Escalated to orchestrator after repeated missing verification.
    pub needs_orchestrator: bool,
    /// 只读投影标记：前置任务终态失败导致本卡停止等待。不落盘，仅由
    /// [`crate::ledger::task::projection`] 在投影视图上置位，使派生显示归入 blocked。
    #[serde(skip)]
    pub(crate) dependency_blocked: bool,
    /// 提出人人工确认结案：由人工拍板，不再卡在逐项证据或当前回执门禁。
    #[serde(default)]
    pub owner_closed: bool,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ArtifactWrite {
    job_id: String,
    action: String,
    target: String,
    ts: u64,
}

impl TaskRecord {
    pub(crate) fn has_retired_adapter(&self) -> bool {
        self.dispatch_spec
            .as_ref()
            .is_some_and(|spec| spec.executor.is_some())
    }

    pub(crate) fn begin_dispatch(&mut self, dispatch_id: String) {
        self.dispatch_id = dispatch_id;
        self.acceptance_result.clear();
        self.acceptance_stale = false;
        self.commit_sha.clear();
        self.commit_files.clear();
        self.commit_message.clear();
        self.artifact_write = None;
        self.owner_closed = false;
        reset_verification_repair(self);
    }

    pub(crate) fn has_current_delivery(&self) -> bool {
        !self.delivery_job.is_empty()
            && !self.delivery_result.trim().is_empty()
            && self.delivery_dispatch_id == self.dispatch_id
    }

    pub(crate) fn receipt_ref(&self) -> Option<rumi_core::protocol::TaskReceiptRef> {
        (!self.dispatch_id.is_empty() && self.has_current_delivery()).then(|| {
            rumi_core::protocol::TaskReceiptRef {
                dispatch_id: self.dispatch_id.clone(),
                receipt_id: self.delivery_job.clone(),
            }
        })
    }

    pub(crate) fn awaiting_receipt_review(&self) -> bool {
        keep_verification_repair_context(self)
            && !self.dispatch_id.is_empty()
            && self.has_current_delivery()
    }

    pub(crate) fn receipt_review_notice(&self) -> String {
        crate::prompts::review::receipt_review_notice(&self.id)
    }

    /// 派生「阻塞」判定：账本状态收敛后只存 `Paused`，阻塞细分由上下文字段推导——
    /// 待决问题、回执补验、编排升级、前置终态失败四者任一成立即为阻塞。终态卡不派生阻塞。
    pub(crate) fn is_blocked(&self) -> bool {
        !self.status.is_execution_terminal()
            && (crate::ledger::control::pending_confirmation(self).is_some()
                || self.awaiting_receipt_review()
                || self.needs_orchestrator
                || self.dependency_blocked)
    }

    /// 展示／线协议状态：阻塞上下文派生为 `blocked` 标签（TUI 分组、通知沿用），
    /// 其余直接用账本状态。账本落盘仍是收敛后的 8 态，不写 `blocked`。
    pub(crate) fn display_status(&self) -> &'static str {
        if self.is_blocked() {
            "blocked"
        } else {
            self.status.as_str()
        }
    }

    /// 机器完成定论：复用单一完成判据 [`completion_error`]，给出「完成／未完成＋原因」，
    /// 未完成时附终止条件，不做无限 blocked 循环。只读，不改快照。
    pub(crate) fn completion_verdict(&self) -> CompletionVerdict {
        completion_verdict(self)
    }

    /// 单一完成判据里「结论过期」的唯一定义：塞种子/续派把旧结论标 stale，
    /// 但已结案（Done）卡以快照为权威，残留 stale 不再推翻结案（见 completion_error）。
    pub(crate) fn acceptance_outdated(&self) -> bool {
        self.acceptance_stale && self.status != TaskStatus::Done
    }

    /// 完成判据的证据视图：未结案卡的过期结论按未核验计（保留原文以便检出未约定项），
    /// 其余原样保留。门禁只认这一份证据，不再各自读 stale/repair 标记。
    pub(crate) fn completion_evidence(&self) -> Vec<AcceptanceResult> {
        if self.acceptance_outdated() {
            self.acceptance_result
                .iter()
                .map(|result| AcceptanceResult {
                    text: result.text.clone(),
                    result: "unverified".into(),
                    evidence: String::new(),
                    step: result.step,
                })
                .collect()
        } else {
            self.acceptance_result.clone()
        }
    }

    pub(crate) fn has_verified_failure(&self) -> bool {
        !self.acceptance_outdated()
            && self
                .acceptance_result
                .iter()
                .any(|result| result.result == "fail" && !result.evidence.trim().is_empty())
    }

    pub(crate) fn current_acceptance_checks(&self) -> Vec<AcceptanceResult> {
        let results = if self.acceptance_outdated() {
            &[][..]
        } else {
            &self.acceptance_result
        };
        rumi_core::protocol::acceptance_checks(&self.acceptance, results)
    }

    pub(crate) fn verification_gap_summary(&self) -> String {
        let gaps = self
            .current_acceptance_checks()
            .iter()
            .filter(|result| result.result != "pass")
            .map(AcceptanceResult::display)
            .collect::<Vec<_>>();
        if gaps.is_empty() {
            completion_error(self)
                .unwrap_or("验收项已通过，但任务仍有未完成步骤")
                .into()
        } else {
            gaps.join("\n")
        }
    }

    pub(crate) fn current_delivery_result(&self) -> &str {
        if self.dispatch_id.is_empty() || self.has_current_delivery() {
            &self.delivery_result
        } else {
            ""
        }
    }

    pub(crate) fn delivery_state(&self) -> serde_json::Value {
        let verdict = self.completion_verdict();
        serde_json::json!({
            "artifact_written": self.artifact_write,
            "dispatch_id": (!self.dispatch_id.is_empty()).then_some(&self.dispatch_id),
            "receipt": self.receipt_ref(),
            "execution_delivered": (self.has_current_delivery()
                || self.dispatch_id.is_empty() && !self.delivery_job.is_empty())
                .then_some(&self.delivery_job),
            // 交付状态枚举（只读筛选口径）：none=未派单 / awaiting=已派单待回执 / delivered=已有当前回执。
            "delivery": self.delivery_label(),
            // 权威完成定论（完成／未完成＋原因＋终止条件）。下面两个布尔是它的兼容投影。
            "completion": verdict.to_json(),
            "acceptance_passed": self
                .acceptance
                .iter()
                .any(|check| !normalize_check(check).is_empty())
                && verdict.complete,
            "gate_released": self.status == TaskStatus::Done && verdict.complete,
            // 未约定依据只提示不关门：点名回报里多出来的项，供提出人核对或补写验收项。
            "undeclared_results": self
                .acceptance_result
                .iter()
                .filter(|result| {
                    !self
                        .acceptance
                        .iter()
                        .any(|check| normalize_check(check) == normalize_check(&result.text))
                })
                .map(|result| result.text.clone())
                .collect::<Vec<_>>(),
        })
    }

    /// 交付状态三态枚举，供只读枚举按交付状态筛任务。
    pub(crate) fn delivery_label(&self) -> &'static str {
        if self.has_current_delivery()
            || (self.dispatch_id.is_empty() && !self.delivery_job.is_empty())
        {
            "delivered"
        } else if !self.dispatch_id.is_empty() {
            "awaiting"
        } else {
            "none"
        }
    }

    pub(crate) fn verification_return(&self) -> Option<serde_json::Value> {
        (!self.verification_repair_job.is_empty()).then(|| {
            serde_json::json!({
                "id": format!("verify:{}", self.verification_repair_job),
                "job_id": self.verification_repair_job,
                "checks": self.verification_rejected_checks,
                "receipt": self.receipt_ref(),
                "details": self.current_acceptance_checks()
                    .into_iter()
                    .filter(|result| result.result != "pass")
                    .collect::<Vec<_>>(),
            })
        })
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

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct TaskCheckpoint {
    pub acceptance: String,
    pub verified: Vec<String>,
    pub pending: Vec<String>,
    pub evidence: Vec<String>,
}

fn checkpoint_or_default<'de, D>(deserializer: D) -> Result<TaskCheckpoint, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct CommitReceipt {
    sha: String,
    files: Vec<String>,
    message: String,
}

pub(super) const WRITEBACK_ERROR_NOTE_PREFIX: &str = "证据回写失败：";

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

pub fn confirmation_step(rec: &TaskRecord) -> u32 {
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

pub fn bind_confirmation(rec: &mut TaskRecord) {
    let step = confirmation_step(rec);
    if rec.steps.is_empty() {
        rec.steps.push(TaskStep {
            n: step,
            title: rec.title.clone(),
            status: StepStatus::Running,
            ..Default::default()
        });
        rec.cursor = step;
    }
    if let Some(confirmation) = &mut rec.confirmation {
        if confirmation.step == 0 {
            confirmation.step = step;
        }
    }
}

/// 与回答、续接待办在同一快照提交，后续问题不能覆盖原步骤的决策。
pub fn archive_confirmation(rec: &mut TaskRecord) {
    if !rec
        .confirmation
        .as_ref()
        .is_some_and(|c| c.answer.is_some())
    {
        return;
    }
    bind_confirmation(rec);
    let confirmation = rec.confirmation.as_ref().unwrap();
    if let Some(step) = rec.steps.iter_mut().find(|s| s.n == confirmation.step) {
        if !step
            .confirmations
            .iter()
            .any(|c| c.question.id == confirmation.question.id)
        {
            step.confirmations.push(confirmation.clone());
        }
    }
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

/// 「确实没活干」：完成、步骤全 done/skipped、验收为空或逐条通过。
///
/// 完成口径复用单一判据的前瞻视图 [`completion_gate_error`]：待决问题、逐条验收
/// 依据与证据都由它判，这里不另立一套。收口看的是「证据是否真的齐了」，不是快照
/// 是否已 Done——否则残留补验标记/缺证据的 Done 卡会被误收口。判据是完成情况，不看时长。
fn done_no_work_left(rec: &TaskRecord) -> bool {
    rec.status == TaskStatus::Done
        && !rec
            .steps
            .iter()
            .any(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
        && completion_gate_error(rec).is_none()
}

/// 是否该自动收口：完成且确实没活干，或已取消。
///
/// 取消的卡不看步骤与验收：剩下的步骤永远不会做，没验收完的事项也不会再有结论。
/// failed / blocked 仍要人看，一律不收口。
fn should_auto_close(rec: &TaskRecord) -> bool {
    match rec.status {
        TaskStatus::Done => done_no_work_left(rec),
        TaskStatus::Cancelled => true,
        _ => false,
    }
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
/// 执行器注入的业务键（aide_sessions、workflow_id、iteration、aide_execution_session 等）
/// 不在此列——内核不固化也不删除执行器业务字段，一律原样保留。
const RETIRED_KERNEL_FIELDS: [&str; 4] = [
    "queue_seq",
    "empty_continue_streak",
    "technical_continue_streak",
    "technical_continue_error",
];

/// 旧自由整数 `priority` 是否已经「不再排期」：已删除、已收口/归档搬走，或执行已终态。
///
/// 只有这种卡才做归一：调度器按原始整数值排序，活跃卡（planned/queued/running/paused）
/// 的自由整数仍是有意义的排队权重，改写会动到真实调度顺序。
fn priority_at_rest(rec: &TaskRecord) -> bool {
    rec.deleted || rec.closed_off() || rec.status.is_execution_terminal()
}

/// 读盘/落盘边界的一次性收口迁移（幂等）。存量卡不批量改写，下一次读写自然收口：
///
/// 1. `archived` 里的自动收口标记（auto/done、auto/cancelled）搬进独立的 `auto_closed`
///    布尔，`archived` 从此只存归档目录路径。`deleted` 与终态一律不动，可见状态不变。
/// 2. 已不再排期的卡（[`priority_at_rest`]）若 `priority` 是不在 {0,1,2} 且非
///    [`AUTO_PRIORITY`] 哨兵的旧自由整数，显式归一到 P1，原值存 `legacy_priority` 备查，
///    不再静默塌成 P0。活跃卡的自由整数照旧保留，调度顺序不受影响。
/// 3. 清掉 [`RETIRED_KERNEL_FIELDS`] 这 4 个只写内核键。
pub(crate) fn migrate_legacy(rec: &mut TaskRecord) {
    if is_auto_marker(&rec.archived) {
        rec.auto_closed = true;
        rec.archived.clear();
    }
    if priority_at_rest(rec)
        && rec.priority != AUTO_PRIORITY
        && !matches!(rec.priority, 0 | 1 | 2)
    {
        // 幂等：已归一过的卡 priority 已合法，不会再进来覆盖原值。
        rec.legacy_priority.get_or_insert(rec.priority);
        rec.priority = PriorityTier::P1.scheduler_value();
    }
    for key in RETIRED_KERNEL_FIELDS {
        rec.historical_fields.remove(key);
    }
}

pub fn answer_withdrawn(rec: &TaskRecord, submission_id: &str) -> bool {
    !submission_id.is_empty()
        && rec
            .confirmation
            .iter()
            .chain(rec.steps.iter().flat_map(|step| &step.confirmations))
            .any(|confirmation| {
                confirmation.withdrawn
                    && confirmation
                        .answer
                        .as_ref()
                        .is_some_and(|answer| answer.submission_id == submission_id)
            })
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
    pub review: bool,
    pub scope: &'a str,
    pub submission_id: &'a str,
    pub dispatch_id: &'a str,
    pub create_spec: Option<&'a rumi_core::protocol::TaskDispatchSpec>,
    pub ts: u64,
}
