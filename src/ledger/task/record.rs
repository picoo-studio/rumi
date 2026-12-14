//! Persisted task model and invariants.

use super::*;
use crate::ledger;

/// Shown when a task's assignee is an archived / deleted bot and work cannot start.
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Planned,
    Queued,
    Running,
    /// 可续跑（含 hub 重启后失联）。
    Paused,
    Blocked,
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
        [
            Self::Planned,
            Self::Queued,
            Self::Running,
            Self::Paused,
            Self::Blocked,
            Self::Done,
            Self::Failed,
            Self::NotExecuted,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|status| status.as_str() == name)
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
            Self::Blocked => "blocked",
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
            "blocked" => Self::Blocked,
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

fn aide_session_ids_from_text(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for token in text.split_whitespace().map(|token| {
        token.trim_matches(|ch: char| matches!(ch, ')' | ']' | '}' | '，' | '。' | '"' | '\''))
    }) {
        if !token.starts_with("https://aide.maxiot.com/") {
            continue;
        }
        let Some((_, query)) = token.split_once('?') else {
            continue;
        };
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if key == "sessionId" && !value.is_empty() && !ids.iter().any(|id| id == value) {
                ids.push(value.to_string());
            }
        }
    }
    ids
}

pub(super) fn bind_aide_session_ids(rec: &mut TaskRecord) {
    for session_id in aide_session_ids_from_text(&rec.goal) {
        if rec
            .aide_sessions
            .iter()
            .any(|session| session.session_id == session_id)
        {
            continue;
        }
        rec.aide_sessions
            .push(crate::integrations::aide::AideSession {
                session_id,
                conclusion: String::new(),
                document_paths: Vec::new(),
            });
    }
}

pub(super) fn maybe_push_external_link(
    links: &mut Vec<rumi_core::protocol::TaskExternalLink>,
    mut link: rumi_core::protocol::TaskExternalLink,
) {
    link.kind = link.kind.trim().to_lowercase();
    link.r#ref = link.r#ref.trim().to_string();
    link.open = link.open.trim().to_string();
    link.label = link.label.trim().to_string();
    if link.kind.is_empty() || link.r#ref.is_empty() || link.open.is_empty() {
        return;
    }
    if !links.iter().any(|existing| {
        existing.kind == link.kind
            && existing.r#ref == link.r#ref
            && existing.open == link.open
            && existing.label == link.label
    }) {
        links.push(link);
    }
}

fn aide_session_jump_links(text: &str) -> std::collections::HashMap<String, String> {
    let mut links = std::collections::HashMap::new();
    for token in text.split_whitespace().map(|token| {
        token.trim_matches(|ch: char| matches!(ch, ')' | ']' | '}' | '，' | '。' | '"' | '\''))
    }) {
        if !token.starts_with("https://aide.maxiot.com/") {
            continue;
        }
        let Some((_, query)) = token.split_once('?') else {
            continue;
        };
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if key == "sessionId" && !value.is_empty() {
                links
                    .entry(value.to_string())
                    .or_insert_with(|| token.to_string());
            }
        }
    }
    links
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
        let (kind, label, r#ref) = if open.starts_with("ws://") || open.starts_with("wss://") {
            (
                "aide".to_string(),
                "AIDE magic-link".to_string(),
                open.clone(),
            )
        } else if let Some((_, id)) = url.split_once("/pull/") {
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
            ("other".to_string(), "外部链接".to_string(), url.to_string())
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
    // 不再为每个 job 自动注册「LLM 续看」外链：列表行只渲染 external_links.first()，
    // 这条总是排第一，会长期挤占 AIDE 会话 / PR 链接的显示位。job 链接仍可由
    // hub 侧按需注册（kind=llm、open=`llm --resume <session>`），那是续接执行器会话的依据。
    let aide_jump = aide_session_jump_links(&rec.goal);
    for session in &rec.aide_sessions {
        let open = aide_jump
            .get(&session.session_id)
            .cloned()
            .unwrap_or_else(|| format!("rumi aide show {} --since 0", session.session_id));
        maybe_push_external_link(
            &mut rec.external_links,
            rumi_core::protocol::TaskExternalLink {
                kind: "aide".into(),
                r#ref: session.session_id.clone(),
                open,
                label: "AIDE 会话".into(),
            },
        );
    }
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aide_sessions: Vec<crate::integrations::aide::AideSession>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) aide_execution_session: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_links: Vec<rumi_core::protocol::TaskExternalLink>,
    pub source: TaskSource,
    pub status: TaskStatus,
    pub kind: TaskKind,
    pub scope: String,
    pub runner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_reassign: Option<ReassignReceipt>,
    pub execution_device: String,
    pub priority: i32,
    pub resources: Vec<String>,
    pub depends_on: Vec<String>,
    pub queue_seq: u64,
    pub result: String,
    /// 范围与落点（rumi_plan.scope）。`scope` 字段是 room/dm。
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
    /// 续跑链路连续空返回（无正文且无工具事件）计数，用于阻断空转。
    pub empty_continue_streak: u32,
    /// 续跑链路连续技术错误（同错误且无新证据）计数，用于阻断重复空转。
    pub technical_continue_streak: u32,
    /// 上一轮技术错误原文（去首尾空白）。
    pub technical_continue_error: String,
    /// 用户删除了：tasks 页 / 列表不再显示。
    pub deleted: bool,
    /// 归档清理后指向归档目录；空 = 未归档。
    pub archived: String,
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
    pub(crate) fn begin_dispatch(&mut self, dispatch_id: String) {
        self.dispatch_id = dispatch_id;
        self.acceptance_result.clear();
        self.acceptance_stale = false;
        self.commit_sha.clear();
        self.commit_files.clear();
        self.commit_message.clear();
        self.artifact_write = None;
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
        self.verification_repair_attempted
            && !self.dispatch_id.is_empty()
            && self.has_current_delivery()
    }

    pub(crate) fn receipt_review_notice(&self) -> String {
        crate::prompts::review::receipt_review_notice(&self.id)
    }

    pub(crate) fn has_verified_failure(&self) -> bool {
        !self.acceptance_stale
            && self
                .acceptance_result
                .iter()
                .any(|result| result.result == "fail" && !result.evidence.trim().is_empty())
    }

    pub(crate) fn current_acceptance_checks(&self) -> Vec<AcceptanceResult> {
        let results = if self.acceptance_stale {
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
        serde_json::json!({
            "artifact_written": self.artifact_write,
            "dispatch_id": (!self.dispatch_id.is_empty()).then_some(&self.dispatch_id),
            "receipt": self.receipt_ref(),
            "execution_delivered": (self.has_current_delivery()
                || self.dispatch_id.is_empty() && !self.delivery_job.is_empty())
                .then_some(&self.delivery_job),
            "acceptance_passed": !self.acceptance_stale
                && (self.dispatch_id.is_empty() || self.has_current_delivery())
                && self.acceptance.iter().any(|check| !normalize_check(check).is_empty())
                && acceptance_error(&self.acceptance, &self.acceptance_result).is_none(),
            "gate_released": self.status == TaskStatus::Done && completion_error(self).is_none(),
        })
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
        let writes_artifact = matches!(event.action.as_str(), "写入文件" | "修改文件")
            || (event.action == "管理笔记"
                && matches!(event.target.split_once(' '), Some(("write" | "edit", name)) if !name.is_empty()));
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

/// 自动收口写进 `archived` 的标记：完成且确实没活干，不再等人 stop + 软删。
///
/// 与 [`archive_clean`](ledger::archive_clean) 写的归档目录路径区分：那种值代表
/// 文件已搬走，这个标记只代表「不用再跟」，记录与日志仍在原处，按 id 照常可读。
pub const AUTO_ARCHIVED: &str = "auto/done";

/// 已取消的卡同样没活干：取消即「不再做」，不需要等人 stop + 软删后再收。
///
/// 与 [`AUTO_ARCHIVED`] 分开取值只为看清标记从哪条路径来；两者都算自动收口。
pub const AUTO_CANCELLED: &str = "auto/cancelled";

impl TaskRecord {
    /// 自动收口：记录还在原处。
    pub fn auto_archived(&self) -> bool {
        self.archived == AUTO_ARCHIVED || self.archived == AUTO_CANCELLED
    }

    /// 文件已搬进归档目录。
    pub fn archive_moved(&self) -> bool {
        !self.archived.is_empty() && !self.auto_archived()
    }
}

/// 「确实没活干」：完成、步骤全 done/skipped、验收为空或逐条通过。
///
/// 完成口径复用 [`completion_error`]：待决问题、逐条验收依据与证据都由它判，
/// 这里不另立一套。判据是完成情况，不看时长。
fn done_no_work_left(rec: &TaskRecord) -> bool {
    rec.status == TaskStatus::Done
        && !rec
            .steps
            .iter()
            .any(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
        && completion_error(rec).is_none()
}

/// 该写哪个收口标记；`None` 表示还有活要跟，不收口。
///
/// 取消的卡不看步骤与验收：剩下的步骤永远不会做，没验收完的事项也不会再有结论。
/// failed / blocked 仍要人看，一律不收口。
fn archive_marker_for(rec: &TaskRecord) -> Option<&'static str> {
    match rec.status {
        TaskStatus::Done if done_no_work_left(rec) => Some(AUTO_ARCHIVED),
        TaskStatus::Cancelled => Some(AUTO_CANCELLED),
        _ => None,
    }
}

/// 保存路径上按完成情况收口：满足条件写标记，条件消失（续跑、追加要求、换终态）就撤标记。
///
/// 只碰自己写的标记；已删除的卡、archive_clean 写的归档路径一律不动。
/// 存量卡不批量迁移：下一次保存自然收口。
pub(super) fn sync_auto_archive(rec: &mut TaskRecord) {
    if rec.deleted || rec.archive_moved() {
        return;
    }
    if let Some(marker) = archive_marker_for(rec) {
        if rec.archived.is_empty() {
            rec.archived = marker.into();
        }
    } else if rec.auto_archived() {
        rec.archived.clear();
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
    pub result: &'a str,
    pub kind: &'a str,
    pub review: bool,
    pub scope: &'a str,
    pub submission_id: &'a str,
    pub dispatch_id: &'a str,
    pub create_spec: Option<&'a rumi_core::protocol::TaskDispatchSpec>,
    pub ts: u64,
}
