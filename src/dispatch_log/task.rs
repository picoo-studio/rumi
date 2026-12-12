//! 任务记录（P1 数据层）。
//!
//! - `log/task/<id>.json`：一条任务的当前快照，原子写（tmp + rename）。
//! - `log/task/<id>.log`：过程记录，JSONL 追加，只放事件和引用，不复制正文（正文在 `log/t`）。
//! - `log/task/job/<job_id>`：job → task 归属索引，续派/交接/评审沿 parent 找回同一条任务。
//! - `log/plan/<job_id>.json` 仍由 `rumi_plan` 写；这里只单向映射成 `steps`/`cursor`，不回写。
//! - 没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。
//!
//! 损坏文件只记错误日志，当作没有，不崩。
//!
//! 依赖方向：`dispatch_log::task`（模型/持久化） <- `task_ops`（读取投影/请求编码） <-
//! `agent::tools::task`（工具调用）；`aide::task_session` 仅消费任务会话上下文。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub use rumi_core::protocol::{StepStatus, TaskStep};
use rumi_core::protocol::{Todo, TodoStatus};

/// Shown when a task's assignee is an archived / deleted bot and work cannot start.
pub const MISSING_ASSIGNEE: &str = "执行者已不存在，等待重新指派";
const VERIFY_MISSING_REASON: &str = "验收依据未逐条回报，不能标记完成";
const VERIFY_REPAIR_INSTRUCTION: &str =
    "修复指令：退回后先用工具补验，再按卡上 acceptance 提交 verify；未通过的验收项必须提供新证据，不能只重抄验收原文";
const VERIFY_ESCALATE_THRESHOLD: u32 = 2;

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

fn bind_aide_session_ids(rec: &mut TaskRecord) {
    for session_id in aide_session_ids_from_text(&rec.goal) {
        if rec
            .aide_sessions
            .iter()
            .any(|session| session.session_id == session_id)
        {
            continue;
        }
        rec.aide_sessions.push(crate::aide::AideSession {
            session_id,
            conclusion: String::new(),
            document_paths: Vec::new(),
        });
    }
}

fn maybe_push_external_link(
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
        let open = redact_sensitive_url(url);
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

fn redact_sensitive_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let sensitive = query.split('&').any(|pair| {
        let key = pair
            .split_once('=')
            .map(|(key, _)| key)
            .unwrap_or(pair)
            .to_ascii_lowercase();
        ["token", "secret", "sig", "signature", "auth", "key"]
            .iter()
            .any(|needle| key.contains(needle))
    });
    if sensitive {
        base.to_string()
    } else {
        url.to_string()
    }
}

fn auto_register_external_links(rec: &mut TaskRecord, ev: &JobEvent) {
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskRecord {
    pub id: String,
    pub parent_task: String,
    pub project: String,
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filing: Option<super::filing::Filing>,
    pub title: String,
    pub goal: String,
    pub original_request: String,
    pub requirement_updates: Vec<RequirementUpdate>,
    pub pending: Vec<PendingContinuation>,
    pub confirmation: Option<rumi_core::protocol::TaskConfirmation>,
    #[serde(default, deserialize_with = "checkpoint_or_default")]
    pub(crate) checkpoint: crate::agent::job_loop::Checkpoint,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aide_sessions: Vec<crate::aide::AideSession>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) aide_execution_session: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_links: Vec<rumi_core::protocol::TaskExternalLink>,
    pub source: TaskSource,
    pub status: TaskStatus,
    pub kind: TaskKind,
    pub scope: String,
    pub runner: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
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

    fn has_current_delivery(&self) -> bool {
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
        self.verification_repair_attempted && self.receipt_ref().is_some()
    }

    pub(crate) fn receipt_review_notice(&self) -> String {
        format!(
            "任务 {} 已交付，原执行不重跑；请只读核对原卡并由独立验收方调用 rumi_task.verify。引用：{}",
            self.id,
            self.verification_return().unwrap_or_default()
        )
    }

    pub(crate) fn has_verified_failure(&self) -> bool {
        self.acceptance_result
            .iter()
            .any(|result| result.result == "fail" && !result.evidence.trim().is_empty())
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
            })
        })
    }

    fn observe_artifact_write(&mut self, event: &ToolEvent) {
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

fn checkpoint_or_default<'de, D>(
    deserializer: D,
) -> Result<crate::agent::job_loop::Checkpoint, D::Error>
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

const WRITEBACK_ERROR_NOTE_PREFIX: &str = "证据回写失败：";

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
/// 与 [`archive_clean`](super::archive_clean) 写的归档目录路径区分：那种值代表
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
fn sync_auto_archive(rec: &mut TaskRecord) {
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

fn dir(data: &Path) -> PathBuf {
    data.join("log/task")
}

pub(crate) fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
}

pub(crate) fn cron_input(data: &Path, id: &str) -> Result<TaskRecord, String> {
    if !safe(id) {
        return Err(format!("任务编号不合法：{id}"));
    }
    let bytes = std::fs::read(dir(data).join(format!("{id}.json")))
        .map_err(|error| format!("读取任务 {id}：{error}"))?;
    let record: TaskRecord =
        serde_json::from_slice(&bytes).map_err(|error| format!("解析任务 {id}：{error}"))?;
    if record.id != id {
        return Err(format!("任务快照编号与 {id} 不一致"));
    }
    Ok(record)
}

fn snapshot_lock(data: &Path, id: &str) -> std::io::Result<std::fs::File> {
    if !safe(id) {
        return Err(std::io::Error::other("任务 id 不合法"));
    }
    let dir = dir(data);
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{id}.lock")))?;
    lock.lock()?;
    Ok(lock)
}

pub fn save(data: &Path, rec: &TaskRecord) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, &rec.id)?;
    let mut rec = rec.clone();
    if let Some(previous) =
        super::cache::fresh_record(data, &rec.id).unwrap_or_else(|| load_disk(data, &rec.id))
    {
        // A stale hub snapshot must not undo a CLI correction or completed model filing.
        rec.filing = previous.filing;
        rec.aide_execution_session = previous.aide_execution_session;
        let incoming = std::mem::replace(&mut rec.aide_sessions, previous.aide_sessions);
        for session in incoming {
            if !rec
                .aide_sessions
                .iter()
                .any(|current| current.session_id == session.session_id)
            {
                rec.aide_sessions.push(session);
            }
        }
        let incoming_links = std::mem::take(&mut rec.external_links);
        rec.external_links = previous.external_links;
        for link in incoming_links {
            maybe_push_external_link(&mut rec.external_links, link);
        }
    }
    save_snapshot(data, rec)
}

pub(crate) fn bind_aide(
    data: &Path,
    id: &str,
    sessions: &[crate::aide::AideSession],
) -> std::io::Result<()> {
    let workflow = aide_workflow(data, id)?;
    let mut records = std::collections::BTreeMap::<String, Vec<&crate::aide::AideSession>>::new();
    for session in sessions {
        if session.session_id.trim().is_empty() || session.session_id.chars().any(char::is_control)
        {
            return Err(std::io::Error::other("AIDE 会话 id 不能为空"));
        }
        let owner = aide_owner(data, &session.session_id)?;
        if owner
            .as_ref()
            .is_some_and(|owner| !workflow.iter().any(|record| &record.id == owner))
        {
            return Err(std::io::Error::other(
                "AIDE 会话已属于其他任务工作流，不能跨任务绑定",
            ));
        }
        let owner = owner.unwrap_or_else(|| id.to_string());
        records.entry(id.into()).or_default().push(session);
        if owner != id {
            records.entry(owner).or_default().push(session);
        }
    }
    for (target, sessions) in records {
        let _lock = snapshot_lock(data, &target)?;
        let mut current = super::cache::fresh_record(data, &target)
            .unwrap_or_else(|| load_disk(data, &target))
            .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{target}")))?;
        for session in sessions {
            crate::aide::task_session::merge(&mut current.aide_sessions, session.clone());
        }
        save_snapshot(data, current)?;
    }
    Ok(())
}

pub(crate) fn bind_aide_execution(data: &Path, id: &str, session_id: &str) -> std::io::Result<()> {
    if session_id.is_empty()
        || session_id.contains(|ch: char| ch.is_whitespace() || ch.is_control())
        || session_id.contains("://")
    {
        return Err(std::io::Error::other("AIDE 执行会话 ID 不合法"));
    }
    let _lock = snapshot_lock(data, id)?;
    let mut record = super::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    if aide_owner(data, session_id)?.is_some_and(|owner| owner != id) {
        return Err(std::io::Error::other("AIDE 执行会话已属于其他任务"));
    }
    record.aide_execution_session = session_id.into();
    crate::aide::task_session::merge(
        &mut record.aide_sessions,
        crate::aide::AideSession {
            session_id: session_id.into(),
            conclusion: String::new(),
            document_paths: Vec::new(),
        },
    );
    maybe_push_external_link(
        &mut record.external_links,
        rumi_core::protocol::TaskExternalLink {
            kind: "aide".into(),
            r#ref: session_id.into(),
            open: format!("rumi aide show {session_id} --since 0"),
            label: "AIDE 会话".into(),
        },
    );
    save_snapshot(data, record)
}

pub(crate) fn runs_on_aide(record: &TaskRecord) -> bool {
    record.dispatch_spec.as_ref().and_then(|spec| spec.executor)
        == Some(rumi_core::protocol::TaskExecutor::Aide)
}

fn aide_workflow(data: &Path, task: &str) -> std::io::Result<Vec<TaskRecord>> {
    let mut records = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut current = task.to_string();
    while !current.is_empty() {
        if !seen.insert(current.clone()) {
            return Err(std::io::Error::other("AIDE 工作流 parent_task 存在循环"));
        }
        let record = load(data, &current)
            .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{current}")))?;
        current = record.parent_task.clone();
        records.push(record);
    }
    Ok(records)
}

/// 若该 AIDE 会话已挂到某个任务，返回任务 id。
pub(crate) fn aide_bound_task(data: &Path, session_id: &str) -> Result<Option<String>, String> {
    aide_owner(data, session_id).map_err(|error| error.to_string())
}

fn aide_owner(data: &Path, session_id: &str) -> std::io::Result<Option<String>> {
    let records: Vec<_> = list(data)
        .into_iter()
        .filter(|record| {
            record
                .aide_sessions
                .iter()
                .any(|session| session.session_id == session_id)
        })
        .collect();
    if records.is_empty() {
        return Ok(None);
    }
    let mut owners = Vec::new();
    for candidate in &records {
        let mut depth = None;
        let mut owns_all = true;
        for record in &records {
            let workflow = aide_workflow(data, &record.id)?;
            if !workflow.iter().any(|ancestor| ancestor.id == candidate.id) {
                owns_all = false;
                break;
            }
            if record.id == candidate.id {
                depth = Some(workflow.len());
            }
        }
        if owns_all {
            owners.push((depth.unwrap_or(usize::MAX), candidate.id.clone()));
        }
    }
    owners.sort_by_key(|(depth, _)| *depth);
    owners
        .into_iter()
        .next()
        .map(|(_, owner)| Some(owner))
        .ok_or_else(|| std::io::Error::other("AIDE 会话存在冲突或无归属历史"))
}

pub(crate) fn add_external_link(
    data: &Path,
    id: &str,
    link: rumi_core::protocol::TaskExternalLink,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, id)?;
    let mut rec = super::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    maybe_push_external_link(&mut rec.external_links, link);
    save_snapshot(data, rec)
}

/// 卡面提示：结论来自会话，前因看链接。不搬对话原文，只多这一句。
pub(crate) const SESSION_ORIGIN_NOTE: &str = "本卡结论来自会话，前因见链接";

/// 「正文短」的上限：过了这个字数，卡面自己交代了事情，不再补链接。
const CONTEXT_MAX_CHARS: usize = 48;

/// 指代词：卡面只有一句结论时，前因都落在这些词后面。
const CONTEXT_PRONOUNS: [&str; 14] = [
    "这个",
    "那个",
    "这件",
    "那件",
    "这条",
    "那条",
    "这句",
    "那句",
    "上面",
    "刚才",
    "前面",
    "上一条",
    "照旧",
    "按这个",
];

/// 自述背景的标记：卡面已经写了缘起或验收，就不算缺上下文。
const CONTEXT_BACKGROUND: [&str; 8] = [
    "背景",
    "原因",
    "缘起",
    "验收",
    "落点",
    "路径",
    "目标",
    "问题：",
];

/// 改派前判定：卡面正文是不是只有一句靠对话解释的结论。
///
/// 只认三条同时成立：正文短（单段、不超过 [`CONTEXT_MAX_CHARS`] 字）、含指代词、
/// 没写背景。缺一条都不补——宁可让接手方追问，也不拿猜测改写任务正文。
pub(crate) fn context_driven_goal(goal: &str) -> bool {
    let text = goal.trim();
    if text.is_empty() || text.chars().count() > CONTEXT_MAX_CHARS {
        return false;
    }
    if text.lines().filter(|line| !line.trim().is_empty()).count() > 1 {
        return false;
    }
    if CONTEXT_BACKGROUND.iter().any(|mark| text.contains(mark)) {
        return false;
    }
    CONTEXT_PRONOUNS.iter().any(|mark| text.contains(mark))
}

/// 上下文驱动的卡：把卡上已绑定的当前会话挂成链接，卡面补一句提示。
///
/// 返回挂上的 session_id；卡面信息充实、卡上没有会话、或已经补过时返回 `None`。
/// 只写链接与一句话，不写入对话原文，也不改写任务本身的要求。
pub(crate) fn attach_session_origin(rec: &mut TaskRecord) -> Option<String> {
    if rec.goal.contains(SESSION_ORIGIN_NOTE) || !context_driven_goal(&rec.goal) {
        return None;
    }
    let session = rec
        .aide_sessions
        .iter()
        .rev()
        .map(|session| session.session_id.trim())
        .find(|id| !id.is_empty())?
        .to_string();
    maybe_push_external_link(
        &mut rec.external_links,
        rumi_core::protocol::TaskExternalLink {
            kind: "aide".into(),
            r#ref: session.clone(),
            open: format!("rumi aide show {session} --since 0"),
            label: "AIDE 会话".into(),
        },
    );
    rec.goal = format!("{}\n\n{}", rec.goal.trim_end(), SESSION_ORIGIN_NOTE);
    Some(session)
}

/// 笔记改名/合并后同步任务卡上的 `kind=note` 链接，免得旧名留在卡上变成死链。
///
/// 只换指向旧名的项：`ref` 保留原来的 `.md` 写法，`label` 里出现的旧名一并替换。
/// 返回被改动的卡片数；读不到或写不进的任务跳过，不打断改名本身。
pub(crate) fn rewrite_note_links(data: &Path, old: &str, new: &str) -> usize {
    if old == new || old.trim().is_empty() || new.trim().is_empty() {
        return 0;
    }
    let mut touched = 0;
    for mut rec in all_disk(data) {
        let mut changed = false;
        for link in &mut rec.external_links {
            if link.kind != "note" || note_stem(&link.r#ref) != old {
                continue;
            }
            let with_md = link.r#ref.trim_end().ends_with(".md");
            link.r#ref = if with_md {
                format!("{new}.md")
            } else {
                new.to_string()
            };
            if link.label.contains(old) {
                link.label = link.label.replace(old, new);
            }
            changed = true;
        }
        if !changed {
            continue;
        }
        rec.updated_ms = rumi_core::protocol::now_ms();
        if save_snapshot(data, rec).is_ok() {
            touched += 1;
        }
    }
    touched
}

/// 单张任务卡落盘上限。超出后把最早的整条事件挪到侧车文件，卡本身降回上限内。
const CARD_LIMIT_BYTES: usize = 48 * 1024;
/// 窗口里至少留这么多条，避免一条超长事件把窗口清空、看不出最近在干什么。
const EVENTS_MIN_KEEP: usize = 3;

fn event_sidecar(data: &Path, id: &str) -> PathBuf {
    dir(data).join("event").join(format!("{id}.json"))
}

fn pretty_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec_pretty(value).map_or(0, |bytes| bytes.len())
}

/// 卡内窗口装满后，把最早的整条事件挪到侧车文件。
///
/// 只移动不删：`events_archived` 记已移出条数，`archived_events` 原样读回，
/// 展示层读的时候拼回去，看到的事件流和压缩前一致。
/// 侧车写失败就保持原样——宁可卡片大一点，也不能凭空少事件。
fn spill_events(data: &Path, rec: &mut TaskRecord) {
    if rec.events.len() <= EVENTS_MIN_KEEP {
        return;
    }
    let total = pretty_len(rec);
    if total <= CARD_LIMIT_BYTES {
        return;
    }
    // 单条事件的落盘宽度：事件在 pretty 里每行缩进两格。
    let widths: Vec<usize> = rec
        .events
        .iter()
        .map(|event| pretty_len(event) + 16)
        .collect();
    let events_bytes: usize = widths.iter().sum();
    let body = total.saturating_sub(events_bytes);
    let budget = CARD_LIMIT_BYTES.saturating_sub(body + 512);
    let mut size = 0usize;
    let mut start = rec.events.len();
    for index in (0..rec.events.len()).rev() {
        let keeps_enough = rec.events.len() - index <= EVENTS_MIN_KEEP;
        if size + widths[index] > budget && !keeps_enough {
            break;
        }
        size += widths[index];
        start = index;
    }
    if start == 0 {
        return;
    }
    let mut spilled: Vec<TaskStep> = rec.events[..start].to_vec();
    // 移出去的就不在卡里了，别让侧车留一条永远 running 的记录。
    for event in &mut spilled {
        if event.status == StepStatus::Running {
            event.status = StepStatus::Done;
            if event.ended_ms == 0 {
                event.ended_ms = event.started_ms;
            }
        }
    }
    let count = spilled.len() as u32;
    if write_sidecar(data, &rec.id, &spilled).is_err() {
        return;
    }
    rec.events.drain(..start);
    rec.events_archived = rec.events_archived.saturating_add(count);
}

fn read_sidecar(data: &Path, id: &str) -> Vec<TaskStep> {
    std::fs::read(event_sidecar(data, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<TaskStep>>(&bytes).ok())
        .unwrap_or_default()
}

fn write_sidecar(data: &Path, id: &str, fresh: &[TaskStep]) -> std::io::Result<()> {
    let path = event_sidecar(data, id);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut all = read_sidecar(data, id);
    all.extend(fresh.iter().cloned());
    let bytes = serde_json::to_vec(&all).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

/// 侧车里已移出的早期事件（按原顺序），接在卡内窗口之前。
pub fn archived_events(data: &Path, id: &str) -> Vec<TaskStep> {
    if !safe(id) {
        return Vec::new();
    }
    read_sidecar(data, id)
}

fn note_stem(name: &str) -> &str {
    let trimmed = name.trim();
    trimmed.strip_suffix(".md").unwrap_or(trimmed)
}

fn save_snapshot(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
    let previous = super::cache::fresh_record(data, &rec.id)
        .unwrap_or_else(|| load_disk(data, &rec.id))
        .and_then(|r| r.filing);
    super::filing::prepare(data, &mut rec);
    if rec.filing != previous {
        if let Some(filing) = &rec.filing {
            super::filing::append(data, &rec.id, filing)?;
        }
    }
    crate::aide::task_session::checkpoint(&mut rec.checkpoint.evidence, &rec.aide_sessions);
    super::step_summary::normalize_steps(&mut rec.steps);
    spill_events(data, &mut rec);
    sync_auto_archive(&mut rec);
    let bytes = serde_json::to_vec_pretty(&rec).map_err(std::io::Error::other)?;
    let dir = dir(data);
    let tmp = dir.join(format!("{}.json.tmp", rec.id));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{}.json", rec.id)))?;
    crate::notify::saved(data, &rec);
    super::cache::saved(data, rec.clone());
    Ok(())
}

pub fn load(data: &Path, id: &str) -> Option<TaskRecord> {
    if !safe(id) {
        return None;
    }
    if let Some(record) = super::cache::with(data, |state| state.records.get(id).cloned()) {
        return record;
    }
    load_disk(data, id)
}

pub(super) fn load_disk(data: &Path, id: &str) -> Option<TaskRecord> {
    let bytes = std::fs::read(dir(data).join(format!("{id}.json"))).ok()?;
    match serde_json::from_slice::<TaskRecord>(&bytes) {
        Ok(mut rec) => {
            super::step_summary::normalize_steps(&mut rec.steps);
            Some(rec)
        }
        Err(error) => {
            crate::log_err(data, &format!("任务记录损坏 {id}: {error}"));
            None
        }
    }
}

/// 展示用步骤：没有计划步骤时回落到工具事件窗口。折写过的卡不回落——
/// 已完成项折进 result 之后，步骤区突然冒出一堆工具事件行反而看不清还差什么。
pub fn display_steps(rec: &TaskRecord) -> &[TaskStep] {
    if rec.steps.is_empty() && !super::task_fold::has_done_section(&rec.result) {
        &rec.events
    } else {
        &rec.steps
    }
}

pub fn merge_sources(data: &Path, id: &str) -> std::collections::HashSet<String> {
    let mut sources = std::collections::HashSet::new();
    let mut pending = vec![id.to_string()];
    while let Some(id) = pending.pop() {
        if let Some(record) = load(data, &id) {
            for source in record.merged_from {
                if sources.insert(source.clone()) {
                    pending.push(source);
                }
            }
        }
    }
    sources
}

/// 全部可读的任务记录（不含已删除），新的在前。损坏的跳过。
/// 终态复用任务视图投影；读取不改写快照。
pub fn list(data: &Path) -> Vec<TaskRecord> {
    list_in_repo(data, None)
}

/// 已关闭：完成或取消。两者都不再需要出现在初始化上下文里。
pub fn is_closed(status: TaskStatus) -> bool {
    matches!(status, TaskStatus::Done | TaskStatus::Cancelled)
}

/// 活跃任务（未删除、未归档、未关闭）。初始化与默认列表只该看到这些。
pub fn list_open(data: &Path) -> Vec<TaskRecord> {
    let records: Vec<TaskRecord> = snapshots(data)
        .into_iter()
        .filter(|record| record.archived.is_empty() && !is_closed(record.status))
        .collect();
    project_records(data, records, None)
}

/// 详情与列表共用事件投影，但不为单卡查询重算所有提出人的视图。
///
/// 单卡读取按盘上时间戳回读：外部进程落终态后同进程的 `show` 立刻能看到，
/// 不必等后台刷新；只读，不回灌缓存。
pub fn projected(data: &Path, id: &str) -> Option<TaskRecord> {
    if !safe(id) {
        return None;
    }
    let record = super::cache::fresh_record(data, id).unwrap_or_else(|| load_disk(data, id))?;
    project_records(data, vec![record], None).pop()
}

fn list_in_repo(data: &Path, repo: Option<&Path>) -> Vec<TaskRecord> {
    project_records(data, snapshots(data), repo)
}

fn project_records(
    data: &Path,
    mut records: Vec<TaskRecord>,
    repo: Option<&Path>,
) -> Vec<TaskRecord> {
    if records.is_empty() {
        return records;
    }
    let rows = super::query(
        data,
        &super::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    for record in &mut records {
        project_accepted(data, record, &rows, repo);
    }
    let people: std::collections::HashSet<_> = records
        .iter()
        .map(|record| record.source.from.as_str())
        .collect();
    let projected_records: std::collections::HashMap<_, _> = records
        .iter()
        .map(|record| (record.id.clone(), record.clone()))
        .collect();
    let projected: std::collections::HashMap<_, _> = people
        .into_iter()
        .flat_map(|person| view_in_repo(data, &rows, person, repo, Some(&projected_records)))
        .map(|task| (task.id.clone(), task))
        .collect();
    for record in &mut records {
        let Some(task) = projected.get(&record.id) else {
            continue;
        };
        if task.status == "blocked" && record.awaiting_receipt_review() {
            record.status = TaskStatus::Blocked;
            continue;
        }
        let Some(row) = rows.iter().find(|row| row.id == task.job_id) else {
            continue;
        };
        if matches!(
            row.phase.as_str(),
            "done"
                | "accepted"
                | "error"
                | "failed"
                | "cleared"
                | "paused"
                | "cancelled"
                | "not_executed"
        ) {
            if let Some(status) = TaskStatus::from_phase(&task.status, &task.result) {
                record.status = status;
            }
            if row.phase == "cleared" {
                record.pending.clear();
            }
        }
    }
    records
}

/// 启动时修复旧快照；列表投影本身不写盘。
/// 已验收的断线暂停仅在提交位于 origin/main 后收口。
pub fn reconcile(data: &Path) -> std::io::Result<()> {
    let repo = crate::client::device::resolved_update_repo(&std::env::current_dir()?);
    reconcile_in_repo(data, &repo)
}

fn reconcile_in_repo(data: &Path, repo: &Path) -> std::io::Result<()> {
    for record in list_in_repo(data, Some(repo)) {
        if load(data, &record.id).as_ref() != Some(&record) {
            save(data, &record)?;
        }
    }
    Ok(())
}

fn consume_started_continuations(record: &mut TaskRecord, rows: &[super::JobRecord]) {
    let _ = rows;
    record.pending.clear();
}

fn project_accepted(
    data: &Path,
    record: &mut TaskRecord,
    rows: &[super::JobRecord],
    repo: Option<&Path>,
) {
    if record.status != TaskStatus::Paused || record.pause_req {
        return;
    }
    let Some(latest) = record
        .jobs
        .last()
        .and_then(|id| rows.iter().find(|row| row.id == *id))
        .filter(|row| row.phase == "accepted" && row.kind != "review")
    else {
        return;
    };
    let mut completed = record.clone();
    consume_started_continuations(&mut completed, rows);
    if completion_error(&completed).is_some()
        || !(7..=64).contains(&completed.commit_sha.len())
        || !completed
            .commit_sha
            .bytes()
            .all(|ch| ch.is_ascii_hexdigit())
    {
        return;
    }
    let resolved;
    let repo = match repo {
        Some(repo) => repo,
        None => match std::env::current_dir() {
            Ok(cwd) => {
                resolved = crate::client::device::resolved_update_repo(&cwd);
                &resolved
            }
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("暂停任务终态核验未通过 {}：{error}", record.id),
                );
                return;
            }
        },
    };
    // 只核对交付分支，不要求本机 HEAD 已追上远端。
    match std::process::Command::new("git")
        .args([
            "merge-base",
            "--is-ancestor",
            &completed.commit_sha,
            "refs/remotes/origin/main",
        ])
        .current_dir(repo)
        .output()
    {
        Ok(output) if output.status.success() => {
            completed.status = TaskStatus::Done;
            if !latest.result.is_empty() {
                completed.result = latest.result.clone();
            }
            *record = completed;
        }
        Ok(output) if output.status.code() == Some(1) => {}
        Ok(output) => {
            crate::log_err(
                data,
                &format!(
                    "暂停任务终态核验未通过 {}：git {}",
                    record.id, output.status
                ),
            );
        }
        Err(error) => {
            crate::log_err(
                data,
                &format!("暂停任务终态核验未通过 {}：{error}", record.id),
            );
        }
    }
}

pub(super) fn snapshots(data: &Path) -> Vec<TaskRecord> {
    matching(data, |record| !record.deleted)
}

pub(crate) fn matching(data: &Path, predicate: impl Fn(&TaskRecord) -> bool) -> Vec<TaskRecord> {
    // 谓词必须在放锁后执行。缓存是 std Mutex，不可重入；谓词里再调
    // owner/load（它们会进入 cache::with）会把当前线程卡死。
    if let Some(mut records) = super::cache::with(data, |state| {
        state.records.values().cloned().collect::<Vec<_>>()
    }) {
        records.retain(|record| predicate(record));
        records.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
        return records;
    }
    all_disk(data).into_iter().filter(predicate).collect()
}

fn all(data: &Path) -> Vec<TaskRecord> {
    if let Some(mut records) = super::cache::with(data, |state| {
        state.records.values().cloned().collect::<Vec<_>>()
    }) {
        records.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
        return records;
    }
    all_disk(data)
}

pub(super) fn all_disk(data: &Path) -> Vec<TaskRecord> {
    let Ok(entries) = std::fs::read_dir(dir(data)) else {
        return Vec::new();
    };
    let mut out: Vec<TaskRecord> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            safe(id).then(|| load_disk(data, id)).flatten()
        })
        .collect();
    out.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    out
}

#[derive(Serialize)]
struct LogLine<'a> {
    ts: u64,
    event: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    step: Option<u32>,
    job_id: &'a str,
    note: &'a str,
}

pub fn append_log(data: &Path, id: &str, event: &str, step: Option<u32>, job_id: &str, note: &str) {
    if !safe(id) {
        return;
    }
    let dir = dir(data);
    let _ = std::fs::create_dir_all(&dir);
    let line = LogLine {
        ts: rumi_core::protocol::now_ms(),
        event,
        step,
        job_id,
        note,
    };
    let Ok(mut text) = serde_json::to_string(&line) else {
        return;
    };
    text.push('\n');
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{id}.log")))
    {
        let _ = file.write_all(text.as_bytes());
    }
}

/// 计划没写进任务卡时留一条记录，别让失败静默。
pub fn reject_plan(data: &Path, job_id: &str, host: &str, reason: &str) {
    match owner(data, job_id) {
        Some(id) => append_log(
            data,
            &id,
            "plan_rejected",
            None,
            job_id,
            &format!("计划未写入：{reason}（host={host}）"),
        ),
        None => {
            let _ = crate::log_err(
                data,
                &format!("计划未写入且无可归属任务卡：{reason}（job={job_id} host={host}）"),
            );
        }
    }
}

/// 读过程记录原文行（测试和回溯用）。
pub fn read_log(data: &Path, id: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir(data).join(format!("{id}.log")))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn owner(data: &Path, job_id: &str) -> Option<String> {
    if !safe(job_id) {
        return None;
    }
    if let Some(owner) = super::cache::with(data, |state| state.owners.get(job_id).cloned()) {
        return owner;
    }
    let id = std::fs::read_to_string(dir(data).join("job").join(job_id)).ok()?;
    let id = id.trim();
    safe(id).then(|| id.to_string())
}

fn link(data: &Path, job_id: &str, task_id: &str) {
    if !safe(job_id) {
        return;
    }
    let jdir = dir(data).join("job");
    let _ = std::fs::create_dir_all(&jdir);
    match std::fs::write(jdir.join(job_id), task_id) {
        Ok(()) => super::cache::linked(data, job_id, task_id),
        Err(error) => {
            crate::log_err(data, &format!("任务归属保存失败 {job_id}: {error}"));
        }
    }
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

/// 验收项比对口径：忽略普通与全角空白、全角半角差异、尾部标点。
///
/// 写入（[`apply_acceptance_results`]）与门禁（[`completion_error`]）必须共用这一口径；
/// 两边各写一套时，措辞差一个标点就会出现「写得进但过不了门」——验收项原文一旦
/// 与回报文本不逐字相等，完成就被静默降级成暂停。
pub(crate) fn normalize_check(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let ch = match ch {
            '\u{3000}' => ' ',
            '。' => '.',
            '，' | '、' => ',',
            '；' => ';',
            '：' => ':',
            other => other,
        };
        let ch = if ('\u{ff01}'..='\u{ff5e}').contains(&ch) {
            char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch)
        } else {
            ch
        };
        if ch.is_whitespace() {
            continue;
        }
        out.push(ch);
    }
    while let Some(last) = out.chars().next_back() {
        if matches!(last, '.' | ',' | ';' | ':') {
            out.pop();
        } else {
            break;
        }
    }
    out
}

fn literal_delivery_results(rec: &TaskRecord, ev: &JobEvent) -> Option<Vec<AcceptanceResult>> {
    if rec.kind != TaskKind::Simple
        || !rec.steps.is_empty()
        || rec.acceptance.is_empty()
        || !rec.acceptance_result.is_empty()
        || rec.acceptance_stale
        || rec.verification_repair_attempted
        || ev.result.trim().is_empty()
    {
        return None;
    }
    rec.acceptance
        .iter()
        .map(|check| {
            literal_delivery_check(
                check,
                if runs_on_aide(rec) { "aide" } else { ev.runner },
                ev.id,
                ev.result,
                !rec.dispatch_id.is_empty(),
            )
        })
        .collect()
}

fn literal_delivery_check(
    check: &str,
    runner: &str,
    job_id: &str,
    delivery: &str,
    strict: bool,
) -> Option<AcceptanceResult> {
    let check_body = check.trim();
    let (needle, correct_runner) =
        if let Some(needle) = check_body.strip_prefix("执行器回执中包含字符串「") {
            (needle, true)
        } else {
            let (name, needle) = check_body.split_once(" 执行器回执中包含字符串「")?;
            let target = rumi_core::protocol::device_agent_parts(runner);
            let actual = target.as_ref().map_or(runner, |(_, _, name)| name);
            (needle, name.eq_ignore_ascii_case(actual))
        };
    let needle = needle.strip_suffix('」')?;
    if needle.trim().is_empty() || needle.contains(['「', '」']) || !strict && !correct_runner {
        return None;
    }
    let (result, observed) = if !correct_runner {
        ("fail", "执行者与验收项指定的执行者不一致，不能核对")
    } else if delivery.contains(needle) {
        ("pass", "包含")
    } else {
        ("fail", "未包含")
    };
    Some(AcceptanceResult {
        text: check.to_string(),
        result: result.into(),
        evidence: format!("Hub 核对执行回执 {job_id}（{runner}）：{observed}字符串 {needle:?}。"),
        step: 0,
    })
}

fn reconcile_literal_checks(rec: &TaskRecord, results: &mut Vec<AcceptanceResult>) -> Vec<String> {
    let mut verified = Vec::new();
    for check in &rec.acceptance {
        let Some(mut observed) = literal_delivery_check(
            check,
            if runs_on_aide(rec) {
                "aide"
            } else {
                &rec.runner
            },
            &rec.delivery_job,
            &rec.delivery_result,
            true,
        ) else {
            continue;
        };
        if observed.result == "pass" {
            verified.push(check.clone());
        }
        if let Some(result) = results.iter_mut().find(|result| result.text == *check) {
            observed.step = result.step;
            *result = observed;
        } else {
            results.push(observed);
        }
    }
    verified
}

fn fill_delivery_checks(rec: &TaskRecord, results: &mut Vec<AcceptanceResult>) -> Vec<String> {
    if rec.acceptance_stale || !rec.has_current_delivery() {
        return Vec::new();
    }
    let mut checked = Vec::new();
    for check in &rec.acceptance {
        let normalized = normalize_check(check);
        let existing = results
            .iter_mut()
            .find(|result| normalize_check(&result.text) == normalized);
        if existing
            .as_ref()
            .is_some_and(|result| result.result != "unverified")
        {
            continue;
        }
        let Some(evidence) =
            rumi_core::protocol::delivery_check_evidence(check, &rec.delivery_result)
        else {
            continue;
        };
        let result = AcceptanceResult {
            text: check.clone(),
            result: "pass".into(),
            evidence: format!("Hub 核对执行回执 {}：{evidence}", rec.delivery_job),
            step: existing.as_ref().map_or(0, |result| result.step),
        };
        if let Some(existing) = existing {
            *existing = result;
        } else {
            results.push(result);
        }
        checked.push(check.clone());
    }
    checked
}

pub(crate) fn validate_observable_checks(checks: &[String]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for (index, check) in checks.iter().enumerate() {
        let normalized = normalize_check(check);
        let text = normalized.trim_matches([
            '.', ',', ';', ':', '!', '?', '"', '\'', '「', '」', '“', '”',
        ]);
        if matches!(
            text.to_ascii_lowercase().as_str(),
            "" | "完成"
                | "已完成"
                | "任务已完成"
                | "符合要求"
                | "满足要求"
                | "按要求完成"
                | "文件已生成"
                | "产物已生成"
                | "验收通过"
                | "通过"
                | "done"
                | "completed"
        ) {
            return Err(format!(
                "第 {} 条 acceptance「{}」不是可观察判据；请写明核对对象和可见的通过条件",
                index + 1,
                check
            ));
        }
        if !seen.insert(normalized) {
            return Err(format!("第 {} 条 acceptance「{}」重复", index + 1, check));
        }
    }
    Ok(())
}

pub(crate) fn validate_dispatch_spec(
    spec: &rumi_core::protocol::TaskDispatchSpec,
) -> Result<(), String> {
    let fields = [
        ("input.reference", &spec.input.reference),
        ("input.version", &spec.input.version),
        ("output.reference", &spec.output.reference),
        ("output.subject", &spec.output.subject),
    ];
    let store_fields = spec.output.store_session.as_ref().map(|target| {
        [
            ("output.store_session.environment", &target.environment),
            ("output.store_session.account_ref", &target.account_ref),
            ("output.store_session.organization", &target.organization),
            ("output.store_session.store_id", &target.store_id),
            ("output.store_session.session_id", &target.session_id),
            ("output.store_session.table_id", &target.table_id),
        ]
    });
    for (field, value) in fields.into_iter().chain(store_fields.into_iter().flatten()) {
        if value.chars().any(char::is_control)
            || matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "-" | "?" | "待定" | "未知" | "同上" | "最新" | "latest" | "tbd" | "n/a"
            )
            || (field == "input.version" && value.trim().eq_ignore_ascii_case("head"))
        {
            return Err(format!(
                "create 的 dispatch.{field} 缺少明确坐标或版本：本次未建卡"
            ));
        }
    }
    Ok(())
}

pub fn completion_error(rec: &TaskRecord) -> Option<&'static str> {
    if rec.status == TaskStatus::NotExecuted {
        return Some("前置条件不成立，原操作未执行，不计为验收通过");
    }
    if !rec.pending.is_empty() || super::control::pending_confirmation(rec).is_some() {
        return Some("任务仍有待执行内容或待决问题，不能标记完成");
    }
    if !rec.dispatch_id.is_empty() && !rec.has_current_delivery() {
        return Some("缺少当前派单批次的有效回执，不能标记完成");
    }
    if !rec.dispatch_id.is_empty()
        && rec
            .acceptance
            .iter()
            .all(|check| normalize_check(check).is_empty())
    {
        return Some("当前派单没有可核对的验收项，不能标记完成");
    }
    if rec.verification_repair_attempted {
        return Some("验收已退回，必须补验并提交新证据");
    }
    if rec.acceptance_stale && !rec.acceptance.is_empty() {
        return Some("验收结论已过期，必须重新核验");
    }
    acceptance_error(&rec.acceptance, &rec.acceptance_result)
}

fn acceptance_error(checks: &[String], results: &[AcceptanceResult]) -> Option<&'static str> {
    let checks: Vec<String> = checks
        .iter()
        .map(|check| normalize_check(check))
        .filter(|check| !check.is_empty())
        .collect();
    if checks.is_empty() {
        return None;
    }
    for check in &checks {
        if let Some(error) = acceptance_item_error(check, results) {
            return Some(error);
        }
    }
    if results
        .iter()
        .any(|result| !checks.contains(&normalize_check(&result.text)))
    {
        return Some("验收回报包含未约定依据，不能标记完成");
    }
    None
}

fn acceptance_item_error(check: &str, results: &[AcceptanceResult]) -> Option<&'static str> {
    let mut hits = results
        .iter()
        .filter(|result| normalize_check(&result.text) == check);
    let Some(result) = hits.next() else {
        return Some(VERIFY_MISSING_REASON);
    };
    if hits.next().is_some() {
        return Some("验收依据重复回报，不能标记完成");
    }
    if result.result != "pass" || result.evidence.trim().is_empty() {
        return Some("验收依据未通过或缺少证据，不能标记完成");
    }
    None
}

fn verification_repair_note(rec: &TaskRecord, reason: &str) -> String {
    if rec.awaiting_receipt_review() {
        return format!(
            "{reason}\n{}\n{}",
            rec.receipt_review_notice(),
            verification_missing_payload(rec, reason)
        );
    }
    let instruction = if rec.dispatch_id.is_empty() {
        VERIFY_REPAIR_INSTRUCTION
    } else {
        "修复指令：逐项回读补证据，提交本轮回执；由独立验收方引用当前回执提交 verify，不要只抄验收原文"
    };
    format!(
        "完成被退回暂停：{reason}\n{instruction}\n{}",
        verification_missing_payload(rec, reason)
    )
}

fn verification_escalation_note(rec: &TaskRecord, reason: &str) -> String {
    format!(
        "验收修复仍缺失，已升级编排席：{reason}\n自动续跑已熔断（needs_orchestrator=true）；请编排席介入后再决定是否 start\n{}",
        verification_missing_payload(rec, reason)
    )
}

pub(crate) fn keep_verification_repair_context(rec: &TaskRecord) -> bool {
    rec.verification_repair_attempted || rec.verification_repair_failures > 0
}

pub(crate) fn reset_verification_repair(rec: &mut TaskRecord) {
    rec.verification_repair_attempted = false;
    rec.verification_repair_job.clear();
    rec.verification_rejected_ms = 0;
    rec.verification_rejected_checks.clear();
    rec.verification_repair_failures = 0;
    rec.needs_orchestrator = false;
}

fn seed_acceptance_draft(rec: &mut TaskRecord) {
    if rec.acceptance.is_empty() {
        return;
    }
    rec.acceptance_result =
        rumi_core::protocol::acceptance_checks(&rec.acceptance, &rec.acceptance_result);
}

fn mark_verification_return(rec: &mut TaskRecord, job_id: &str) {
    rec.verification_repair_attempted = true;
    rec.verification_repair_job = job_id.to_string();
    rec.verification_rejected_ms = next_event_ts();
    rec.verification_repair_failures = rec.verification_repair_failures.saturating_add(1);
    rec.verification_rejected_checks = rec
        .acceptance
        .iter()
        .filter(|check| {
            (!rec.dispatch_id.is_empty() && !rec.has_current_delivery())
                || rec.acceptance_stale
                || acceptance_item_error(&normalize_check(check), &rec.acceptance_result).is_some()
        })
        .cloned()
        .collect();
}

fn verification_missing_payload(rec: &TaskRecord, reason: &str) -> String {
    let payload = serde_json::json!({
        "type": "verify_missing",
        "reason": reason,
        "return_ref": rec.verification_return(),
    });
    format!("验收缺口(JSON)：{}", payload)
}

fn append_step_note(rec: &mut TaskRecord, note: &str) -> Option<u32> {
    let n = confirmation_step(rec);
    let step = rec.steps.iter_mut().find(|step| step.n == n)?;
    if !step.summary.lines().any(|line| line == note) {
        if !step.summary.is_empty() {
            step.summary.push('\n');
        }
        step.summary.push_str(note);
    }
    step.summary = super::step_summary::normalize(&step.summary, step.status);
    Some(n)
}

fn settle_running_events(events: &mut [TaskStep], ts: u64) {
    for step in events {
        if step.status == StepStatus::Running {
            step.status = StepStatus::Done;
            if step.started_ms == 0 {
                step.started_ms = ts;
            }
            if step.ended_ms == 0 {
                step.ended_ms = ts.max(step.started_ms);
            }
        }
    }
}

fn append_progress_event(rec: &mut TaskRecord, job_id: &str, text: &str, ts: u64) -> Option<u32> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let title = lines.next()?;
    let summary = lines.collect::<Vec<_>>().join("\n");
    if rec
        .events
        .last()
        .is_some_and(|step| step.job_id == job_id && step.title == title && step.summary == summary)
    {
        return None;
    }
    settle_running_events(&mut rec.events, ts);
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    rec.events.push(TaskStep {
        n,
        title: title.to_string(),
        status: StepStatus::Running,
        agent: rec.runner.clone(),
        started_ms: ts,
        ended_ms: 0,
        summary,
        job_id: job_id.to_string(),
        ..TaskStep::default()
    });
    Some(n)
}

fn update_step_checks(rec: &mut TaskRecord, now: u64) {
    if rec.acceptance_result.is_empty() {
        return;
    }
    let complete = !rec.acceptance.is_empty() && completion_error(rec).is_none();
    let last = rec.steps.last().map(|step| step.n);
    for step in &mut rec.steps {
        let checks: Vec<_> = rec
            .acceptance_result
            .iter()
            .filter(|result| result.step == step.n || (complete && Some(step.n) == last))
            .collect();
        if checks.is_empty() {
            continue;
        }
        step.status = if checks.iter().any(|result| result.result == "fail") {
            StepStatus::Failed
        } else if checks
            .iter()
            .all(|result| result.result == "pass" && !result.evidence.trim().is_empty())
        {
            StepStatus::Done
        } else {
            StepStatus::Pending
        };
        for result in checks {
            let note = format!("{} · {}", result.text, result.evidence);
            if !step.summary.lines().any(|line| line == note) {
                if !step.summary.is_empty() {
                    step.summary.push('\n');
                }
                step.summary.push_str(&note);
            }
        }
        if step.started_ms == 0 {
            step.started_ms = now;
        }
        step.ended_ms = match step.status {
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped if step.ended_ms == 0 => {
                now
            }
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped => step.ended_ms,
            _ => 0,
        };
    }
    rec.cursor = rec
        .steps
        .iter()
        .find(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
        .map_or(0, |step| step.n);
}

fn is_terminal_task_status(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Done
            | TaskStatus::Failed
            | TaskStatus::Cancelled
            | TaskStatus::Paused
            | TaskStatus::NotExecuted
    )
}

fn settle_step_endings(steps: &mut [TaskStep], task_terminal: bool, ts: u64) {
    for step in steps {
        if step.ended_ms == 0
            && (task_terminal
                || matches!(
                    step.status,
                    StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
                ))
        {
            step.ended_ms = ts;
        }
    }
}

fn settle_unended_steps(rec: &mut TaskRecord, ts: u64) {
    let task_terminal = is_terminal_task_status(rec.status);
    settle_step_endings(&mut rec.steps, task_terminal, ts);
    settle_step_endings(&mut rec.events, task_terminal, ts);
}

pub fn on_progress(data: &Path, job_id: &str, text: &str) {
    let Some(id) = owner(data, job_id) else {
        return;
    };
    let Some(mut rec) = load(data, &id) else {
        return;
    };
    if super::step_summary::progress_text(text).is_empty() {
        return;
    }
    let now = rumi_core::protocol::now_ms();
    let step = append_step_note(&mut rec, text);
    let event = append_progress_event(&mut rec, job_id, text, now);
    if step.is_none() && event.is_none() {
        return;
    }
    rec.updated_ms = now;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务进展保存失败 {id}: {error}"));
        return;
    }
    append_log(data, &id, "progress", step.or(event), job_id, text);
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ToolEvent {
    job_id: String,
    action: String,
    target: String,
    result: String,
    ts: u64,
}

fn event_dir(data: &Path) -> PathBuf {
    dir(data).join("event")
}

fn next_event_ts() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = rumi_core::protocol::now_ms();
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last.saturating_add(1));
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

pub fn record_tool_event(
    data: &Path,
    job_id: &str,
    action: &str,
    target: &str,
    result: &str,
    runner: &str,
) -> Result<(), String> {
    let action = action.trim();
    let target = target.trim();
    let result = result.trim();
    if !safe(job_id)
        || !tool_event_action_valid(action)
        || target.chars().count() > 96
        || target.chars().any(char::is_control)
        || tool_event_result_kind(result).is_none()
    {
        return Err("任务工具事件字段不合法".into());
    }
    let event = ToolEvent {
        job_id: job_id.to_string(),
        action: action.to_string(),
        target: target.to_string(),
        result: result.to_string(),
        ts: next_event_ts(),
    };
    let path = event_dir(data).join(format!("{job_id}.jsonl"));
    let write = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        serde_json::to_writer(&mut file, &event).map_err(std::io::Error::other)?;
        file.write_all(b"\n")
    })();
    if let Err(error) = write {
        return Err(format!("任务工具事件保存失败 {job_id}: {error}"));
    }
    let Some(id) = owner(data, job_id) else {
        return Ok(());
    };
    let Some(mut rec) = load(data, &id) else {
        return Err(format!("任务工具事件关联记录不存在 {id}"));
    };
    rec.observe_artifact_write(&event);
    let summary = event_summary(&event);
    if rec.events.iter().any(|step| {
        step.job_id == job_id
            && step.title == event_title(&event)
            && step.summary == summary
            && step.started_ms == event.ts
    }) {
        return Ok(());
    }
    settle_running_events(&mut rec.events, event.ts);
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    let success = matches!(
        tool_event_result_kind(&event.result),
        Some(ToolEventResultKind::Success)
    );
    let failed = matches!(
        tool_event_result_kind(&event.result),
        Some(ToolEventResultKind::Failed)
    );
    rec.events.push(TaskStep {
        n,
        title: event_title(&event),
        status: if success {
            StepStatus::Done
        } else if failed {
            StepStatus::Failed
        } else {
            StepStatus::Pending
        },
        agent: runner.to_string(),
        started_ms: event.ts,
        ended_ms: event.ts,
        summary: summary.clone(),
        job_id: job_id.to_string(),
        ..TaskStep::default()
    });
    let note = format!("{} · {summary}", event_title(&event));
    let step = append_step_note(&mut rec, &note);
    rec.updated_ms = event.ts;
    save(data, &rec).map_err(|error| format!("任务事件写入任务记录失败 {id}: {error}"))?;
    append_log(data, &id, "tool_event", step, job_id, &note);
    Ok(())
}

fn event_title(event: &ToolEvent) -> String {
    if event.target.is_empty() {
        event.action.clone()
    } else {
        format!("{} {}", event.action, event.target)
    }
}

fn event_summary(event: &ToolEvent) -> String {
    event.result.clone()
}

fn tool_event_action_valid(action: &str) -> bool {
    if action.is_empty() || action.chars().count() > 48 || action.chars().any(char::is_control) {
        return false;
    }
    if matches!(
        action,
        "待办同步"
            | "数据操作"
            | "子代理派发"
            | "子代理状态核对"
            | "子代理协调"
            | "网络取证"
            | "界面检查"
            | "浏览器检查"
            | "测试"
            | "检查/测试"
            | "读取文件"
            | "检索"
            | "修改"
            | "修改文件"
            | "执行"
            | "执行命令"
            | "查询资料"
            | "调用"
            | "工具执行"
    ) {
        return true;
    }
    action.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || ch.is_ascii_punctuation()
            || ('\u{4e00}'..='\u{9fff}').contains(&ch)
            || ch == ' '
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolEventResultKind {
    Success,
    Failed,
    Pending,
}

fn tool_event_result_kind(result: &str) -> Option<ToolEventResultKind> {
    match result {
        "过" | "过，已截断" | "完成" => Some(ToolEventResultKind::Success),
        "失败" => Some(ToolEventResultKind::Failed),
        "未确认" => Some(ToolEventResultKind::Pending),
        _ => {
            let has_ms = result
                .strip_suffix("）")
                .and_then(|text| text.rsplit_once('（'))
                .and_then(|(_, suffix)| suffix.strip_suffix("ms"))
                .is_some_and(|ms| {
                    ms.strip_prefix("已截断，")
                        .unwrap_or(ms)
                        .parse::<u64>()
                        .is_ok()
                });
            if !has_ms {
                return None;
            }
            if result.starts_with("完成（") {
                Some(ToolEventResultKind::Success)
            } else if result.starts_with("失败（") {
                Some(ToolEventResultKind::Failed)
            } else if result.starts_with("未确认（") {
                Some(ToolEventResultKind::Pending)
            } else {
                None
            }
        }
    }
}

impl ToolEvent {
    fn succeeded(&self) -> bool {
        tool_event_result_kind(&self.result) == Some(ToolEventResultKind::Success)
    }

    fn operation(&self) -> &str {
        self.target.split_whitespace().next().unwrap_or_default()
    }

    fn is_readback(&self) -> bool {
        matches!(
            (self.action.as_str(), self.operation()),
            ("管理笔记", "get") | ("管理任务" | "管理定时", "show")
        ) || self.action == "读取文件"
    }
}

pub(crate) fn tool_history(data: &Path, job_id: &str) -> Vec<String> {
    const MAX_ACTIONS: usize = 12;
    let events = read_tool_events(data, job_id);
    events[events.len().saturating_sub(MAX_ACTIONS)..]
        .iter()
        .map(|event| {
            let operation = event.operation();
            if matches!(event.action.as_str(), "管理任务" | "管理笔记" | "管理定时")
                && matches!(
                    operation,
                    "create" | "write" | "edit" | "update" | "verify" | "get" | "show" | "list"
                )
            {
                format!("{} {operation} → {}", event.action, event.result)
            } else {
                format!("{} → {}", event.action, event.result)
            }
        })
        .collect()
}

pub(crate) fn check_not_executed(
    data: &Path,
    card: &TaskRecord,
    job_id: &str,
) -> Result<(), &'static str> {
    if card.has_current_delivery()
        || card.artifact_write.is_some()
        || !card.pending.is_empty()
        || super::control::pending_confirmation(card).is_some()
    {
        return Err("卡上已有交付、写入或待办，不能按未执行结案");
    }
    let events = read_tool_events(data, job_id);
    if events.iter().any(|event| {
        matches!(
            (event.action.as_str(), event.operation()),
            ("写入文件" | "修改文件" | "修改" | "删除文件", _)
                | ("管理笔记", "write" | "edit" | "rename" | "merge" | "delete")
        )
    }) {
        return Err("本轮记录到写操作，不能按未执行结案");
    }
    if !events.iter().any(|event| {
        event.succeeded()
            && (event.is_readback()
                || matches!(
                    event.action.as_str(),
                    "检索" | "检索代码" | "查询资料" | "执行" | "执行命令" | "检查/测试"
                )
                || (event.action == "管理笔记" && event.operation() == "list"))
    }) {
        return Err("未执行回执缺少本轮成功的前置核对工具记录");
    }
    Ok(())
}

pub(crate) fn cron_write_receipt(
    data: &Path,
    job_id: &str,
    task_id: Option<&str>,
    note: Option<&str>,
) -> bool {
    read_tool_events(data, job_id).iter().any(|event| {
        if !event.succeeded() {
            return false;
        }
        match (task_id, note) {
            (Some(id), None) => {
                event.action == "管理任务" && event.target.strip_prefix("create ") == Some(id)
            }
            (None, Some(note)) => {
                event.action == "管理笔记"
                    && matches!(event.operation(), "write" | "edit")
                    && event.target.split_once(' ').is_some_and(|(_, target)| {
                        target.trim().strip_suffix(".md").unwrap_or(target.trim())
                            == note.strip_suffix(".md").unwrap_or(note)
                    })
            }
            _ => false,
        }
    })
}

pub(crate) fn unsupported_completion(
    data: &Path,
    job_id: &str,
    text: &str,
) -> Option<&'static str> {
    let mut claims = Vec::new();
    let mut fenced = false;
    let text = text
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            if line.starts_with("```") || line.starts_with("~~~") {
                fenced = !fenced;
                return false;
            }
            !fenced && !line.starts_with('>')
        })
        .map(without_quoted_text)
        .collect::<Vec<_>>()
        .join("\n");
    for clause in text.split(['\n', '。', '；', '，', ';', ',']) {
        let clause = clause.replace('*', "").replace("已经", "已");
        let has = |phrases: &[&str]| phrases.iter().any(|phrase| clause.contains(phrase));
        let created = has(&[
            "已创建",
            "已建立",
            "已新建",
            "已建 ",
            "创建成功",
            "新建成功",
        ]);
        let wrote = has(&["已写", "已落盘", "已更新", "写入成功", "保存成功"]);
        if has(&["已建卡", "建卡成功", "任务卡已建"]) || created && has(&["任务卡", "卡片"])
        {
            claims.push(("建卡", "管理任务", &["create"][..]));
        }
        if (created || wrote || has(&["笔记已保存"])) && has(&["笔记"]) {
            claims.push(("写笔记", "管理笔记", &["write", "edit"][..]));
        }
        if (created || wrote || has(&["定时已建", "定时已配", "已设好", "已设置"]))
            && has(&["定时", "cron", "Cron"])
        {
            claims.push(("设置定时", "管理定时", &["create", "update", "builtin"][..]));
        }
        let bare_write = clause
            .trim_start_matches([' ', '-', '•'])
            .strip_prefix("已写")
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '：', ':']));
        if (has(&[
            "已写入",
            "已写好",
            "已写完",
            "已写文件",
            "已落盘",
            "写入成功",
        ]) || bare_write)
            && !has(&["笔记", "定时", "cron", "Cron"])
        {
            claims.push(("写入", "写入文件", &[][..]));
        }
        if has(&["回读命中", "已回读", "回读成功"]) {
            claims.push(("回读", "", &[][..]));
        }
    }
    if claims.is_empty() {
        return None;
    }
    if owner(data, job_id)
        .and_then(|task_id| load(data, &task_id))
        .is_some_and(|rec| !rec.acceptance_result.is_empty() && completion_error(&rec).is_none())
    {
        return None;
    }
    let events = read_tool_events(data, job_id);
    claims.into_iter().find_map(|(claim, action, operations)| {
        (!events.iter().any(|event| {
            event.succeeded()
                && match claim {
                    "回读" => event.is_readback(),
                    "写入" => {
                        matches!(event.action.as_str(), "写入文件" | "修改文件" | "修改")
                            || (event.action == "管理笔记"
                                && matches!(event.operation(), "write" | "edit"))
                    }
                    _ => event.action == action && operations.contains(&event.operation()),
                }
        }))
        .then_some(claim)
    })
}

fn without_quoted_text(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some((start, opener)) = rest
        .char_indices()
        .find(|&(_, ch)| matches!(ch, '「' | '『' | '“' | '"'))
    {
        let closer = match opener {
            '「' => '」',
            '『' => '』',
            '“' => '”',
            other => other,
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + opener.len_utf8()..];
        if let Some(end) = rest.find(closer) {
            out.push(' ');
            rest = &rest[end + closer.len_utf8()..];
        } else {
            out.push(opener);
        }
    }
    out.push_str(rest);
    out
}

/// 让位快照用：按发生顺序取该 job 的工具事件「动作 + 结果」行。
///
/// 交接卡要自带落点（路径、提交号、卡号），这些只在工具事件里有；
/// 不调模型写摘要，避免摘要本身再占一次对话 lane。
pub fn tool_event_lines(data: &Path, job_id: &str) -> Vec<String> {
    read_tool_events(data, job_id)
        .into_iter()
        .map(|event| {
            let title = event_title(&event);
            let result = event.result.trim();
            if result.is_empty() {
                title
            } else {
                format!("{title} → {result}")
            }
        })
        .collect()
}

fn read_tool_events(data: &Path, job_id: &str) -> Vec<ToolEvent> {
    if !safe(job_id) {
        return Vec::new();
    }
    let path = event_dir(data).join(format!("{job_id}.jsonl"));
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            crate::log_err(data, &format!("任务工具事件读取失败 {job_id}: {error}"));
            return Vec::new();
        }
    };
    contents
        .lines()
        .enumerate()
        .filter_map(|(index, line)| match serde_json::from_str(line) {
            Ok(event) => Some(event),
            Err(error) => {
                crate::log_err(
                    data,
                    &format!("任务工具事件格式错误 {job_id}:{}: {error}", index + 1),
                );
                None
            }
        })
        .collect()
}

fn source_of(ev: &JobEvent) -> SourceKind {
    if cron_of(ev.submission_id).is_some() {
        return SourceKind::Cron;
    }
    if audit_submission(ev.submission_id) {
        return SourceKind::Audit;
    }
    match ev.kind {
        "task" | "managed_task" => SourceKind::Slash,
        "review" => SourceKind::Agent,
        _ => SourceKind::Chat,
    }
}

/// 建或更新 job 所属的任务。kind 为空的普通对话不建记录（进行中的由 task_list 现场列出）。
pub fn on_job(data: &Path, ev: &JobEvent) -> Option<TaskRecord> {
    on_job_with_acceptance(data, ev, None)
}

pub(crate) fn on_job_with_acceptance(
    data: &Path,
    ev: &JobEvent,
    acceptance: Option<Vec<String>>,
) -> Option<TaskRecord> {
    let joined = owner(data, ev.id)
        .or_else(|| {
            (!ev.parent.is_empty())
                .then(|| owner(data, ev.parent))
                .flatten()
        })
        .or_else(|| {
            (!ev.parent.is_empty() && load(data, ev.parent).is_some())
                .then(|| ev.parent.to_string())
        })
        .or_else(|| {
            if ev.parent.is_empty() {
                return None;
            }
            let rows = super::query(
                data,
                &super::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let origin = super::root(&rows, ev.parent)?;
            if origin.id == ev.id {
                return None;
            }
            let record = on_job(
                data,
                &JobEvent {
                    id: &origin.id,
                    from: &origin.from,
                    runner: &origin.runner,
                    phase: &origin.phase,
                    text: &origin.task,
                    result: &origin.result,
                    kind: if origin.kind.is_empty() {
                        ev.kind
                    } else {
                        &origin.kind
                    },
                    scope: &origin.scope,
                    submission_id: &origin.submission_id,
                    ts: origin.created_ms,
                    ..Default::default()
                },
            )?;
            link(data, ev.parent, &record.id);
            Some(record.id)
        });
    if joined.is_none() && ev.kind.is_empty() {
        return None;
    }
    let id = joined.unwrap_or_else(|| ev.id.to_string());
    let existing = load(data, &id);
    let mut parent_task = String::new();
    if existing.is_none() {
        for declaration in ev
            .text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("关联原任务").map(str::trim))
        {
            let parent = declaration
                .trim_start_matches([':', '：'])
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(['`', '<', '>']);
            if !parent_task.is_empty() || parent == id || load(data, parent).is_none() {
                crate::log_err(data, "关联原任务声明无效：须唯一指向已存在的其他任务");
                return None;
            }
            parent_task = parent.to_string();
        }
    }
    let mut rec = existing.unwrap_or_else(|| TaskRecord {
        id: id.clone(),
        parent_task,
        title: crate::clip_head(crate::first_line(ev.text), 200),
        goal: ev.text.to_string(),
        original_request: ev.text.to_string(),
        acceptance: acceptance.unwrap_or_default(),
        dispatch_id: ev.dispatch_id.to_string(),
        dispatch_spec: ev.create_spec.cloned(),
        source: TaskSource {
            kind: source_of(ev),
            from: ev.from.to_string(),
            submission_id: ev.submission_id.to_string(),
        },
        scope: ev.scope.to_string(),
        created_ms: ev.ts,
        ..TaskRecord::default()
    });
    if !rec.dispatch_id.is_empty() && matches!(ev.phase, "done" | "accepted") {
        if rec.dispatch_id != ev.dispatch_id
            || (rec.has_current_delivery() && rec.delivery_job == ev.id)
        {
            return Some(rec);
        }
    }
    bind_aide_session_ids(&mut rec);
    auto_register_external_links(&mut rec, ev);
    if !rec.jobs.iter().any(|j| j == ev.id) {
        rec.jobs.push(ev.id.to_string());
        link(data, ev.id, &id);
    }
    for job in rec.jobs.clone() {
        for event in read_tool_events(data, &job) {
            if rec.dispatch_id.is_empty() || job == ev.id && ev.dispatch_id == rec.dispatch_id {
                rec.observe_artifact_write(&event);
            }
            let summary = event_summary(&event);
            if !rec.events.iter().any(|step| {
                step.job_id == event.job_id
                    && step.title == event_title(&event)
                    && step.summary == summary
                    && step.started_ms == event.ts
            }) {
                let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
                rec.events.push(TaskStep {
                    n,
                    title: event_title(&event),
                    status: match tool_event_result_kind(&event.result) {
                        Some(ToolEventResultKind::Success) => StepStatus::Done,
                        Some(ToolEventResultKind::Failed) => StepStatus::Failed,
                        _ => StepStatus::Pending,
                    },
                    agent: ev.runner.to_string(),
                    started_ms: event.ts,
                    ended_ms: event.ts,
                    summary,
                    job_id: event.job_id.clone(),
                    ..Default::default()
                });
                append_step_note(
                    &mut rec,
                    &format!("{} · {}", event_title(&event), event.result),
                );
            }
        }
        rec.events
            .sort_by_key(|step| (step.started_ms, step.job_id.clone(), step.n));
        if let Some(last_finished) = rec.events.iter().rposition(|step| {
            matches!(
                step.status,
                StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
            )
        }) {
            let settle_ts = rec.events[last_finished].started_ms.max(ev.ts);
            settle_running_events(&mut rec.events[..last_finished], settle_ts);
        }
        for (index, step) in rec.events.iter_mut().enumerate() {
            step.n = index as u32 + 1;
        }
    }
    // 确认属于执行任务；回传评审不能覆盖它的等待或已收取状态。
    let confirmation_review = (ev.review || ev.kind == "review") && rec.confirmation.is_some();
    if !ev.review
        && ev.kind != "review"
        && ev.parent.is_empty()
        && matches!(ev.phase, "queued" | "inflight")
    {
        // 步骤全完成的续跑是收尾/复核，不是重做；此时清掉验收结论会让
        // 「先 verify 再续跑结案」永远走不通——卡片停在 paused，结论也没了。
        let redoing = rec.steps.iter().any(|step| step.status != StepStatus::Done);
        if (redoing || rec.steps.is_empty()) && !keep_verification_repair_context(&rec) {
            rec.acceptance_result.clear();
            reset_verification_repair(&mut rec);
        }
    }
    let pause_receipt = rec.status == TaskStatus::Paused
        && (rec.pause_req || (ev.phase == "error" && ev.result == rumi_core::protocol::STOPPED));
    let late_failure = rec.status == TaskStatus::Done
        && matches!(ev.phase, "error" | "failed")
        && completion_error(&rec).is_none();
    // 折写要并上一轮的「已做」，先留一份覆盖前的正文。
    let previous_result = rec.result.clone();
    // 完成校验必须看到本次终态携带的提交回执，不能先落 paused 再被投影锁住。
    if !ev.result.is_empty() && !confirmation_review && !pause_receipt && !late_failure {
        rec.result = ev.result.to_string();
        apply_commit_receipt_from_result(&mut rec, ev.result);
    }
    if ev.phase == "not_executed" {
        reset_verification_repair(&mut rec);
        rec.acceptance_result.clear();
        rec.acceptance_stale = false;
    }
    let mut auto_verified = 0;
    if matches!(ev.phase, "done" | "accepted") && !confirmation_review && !pause_receipt {
        if !ev.review && ev.kind != "review" {
            if !rec.dispatch_id.is_empty() && rec.delivery_job != ev.id {
                rec.acceptance_result.clear();
                rec.acceptance_stale = false;
                rec.delivery_dispatch_id.clear();
            }
            if rec.dispatch_id.is_empty() || !ev.result.trim().is_empty() {
                if rec.delivery_job != ev.id || !ev.result.is_empty() {
                    rec.delivery_result = ev.result.to_string();
                }
                rec.delivery_job = ev.id.to_string();
                rec.delivery_dispatch_id = ev.dispatch_id.to_string();
            }
            if ev.phase == "done"
                && matches!(ev.kind, "task" | "managed_task")
                && rec.status == TaskStatus::Running
            {
                if let Some(results) = literal_delivery_results(&rec, ev) {
                    auto_verified = results.len();
                    rec.acceptance_result = results;
                } else if !rec.verification_repair_attempted {
                    let mut results = std::mem::take(&mut rec.acceptance_result);
                    auto_verified = fill_delivery_checks(&rec, &mut results).len();
                    rec.acceptance_result = results;
                }
            }
        }
        let rows = super::query(
            data,
            &super::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        consume_started_continuations(&mut rec, &rows);
    }
    if let Some(status) =
        TaskStatus::from_phase(ev.phase, ev.result).filter(|_| !confirmation_review)
    {
        rec.status = match status {
            _ if pause_receipt => TaskStatus::Paused,
            TaskStatus::Paused if ev.phase == "cleared" && rec.status == TaskStatus::Cancelled => {
                TaskStatus::Cancelled
            }
            TaskStatus::Paused | TaskStatus::Cancelled | TaskStatus::Failed
                if rec.status == TaskStatus::Done && completion_error(&rec).is_none() =>
            {
                TaskStatus::Done
            }
            TaskStatus::Done if !rec.pending.is_empty() => TaskStatus::Queued,
            TaskStatus::Done if completion_error(&rec).is_some() => match completion_error(&rec) {
                Some(reason)
                    if rec.verification_repair_attempted
                        || (!rec.dispatch_id.is_empty() && !rec.has_current_delivery())
                        || (rec.acceptance_stale && !rec.acceptance.is_empty())
                        || acceptance_error(&rec.acceptance, &rec.acceptance_result).is_some() =>
                {
                    if rec.verification_repair_job == ev.id {
                        rec.status
                    } else {
                        mark_verification_return(&mut rec, ev.id);
                        seed_acceptance_draft(&mut rec);
                        if rec.awaiting_receipt_review() {
                            let note = verification_repair_note(&rec, reason);
                            rec.result = super::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify", None, ev.id, &note);
                            TaskStatus::Blocked
                        } else if rec.verification_repair_failures < VERIFY_ESCALATE_THRESHOLD {
                            rec.needs_orchestrator = false;
                            let note = verification_repair_note(&rec, reason);
                            rec.result = super::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify", None, ev.id, &note);
                            TaskStatus::Paused
                        } else {
                            rec.needs_orchestrator = true;
                            let note = verification_escalation_note(&rec, reason);
                            rec.result = super::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify_escalated", None, ev.id, &note);
                            TaskStatus::Blocked
                        }
                    }
                }
                Some(reason) => {
                    append_log(
                        data,
                        &rec.id,
                        "verify",
                        None,
                        ev.id,
                        &format!("完成被退回暂停：{reason}（执行编号：{}）", ev.id),
                    );
                    TaskStatus::Paused
                }
                None => TaskStatus::Done,
            },
            other => other,
        };
        if rec.confirmation.as_ref().is_some_and(|confirmation| {
            (status == TaskStatus::Blocked && confirmation.question.id != ev.id)
                || (status != TaskStatus::Blocked && confirmation.answer.is_none())
        }) {
            archive_confirmation(&mut rec);
            rec.confirmation = None;
        }
    }
    if !confirmation_review {
        rec.runner = ev.runner.to_string();
        rec.execution_device = ev.execution_device.to_string();
    }
    if ev.phase == "cleared" {
        rec.pending.clear();
    }
    if !confirmation_review {
        let status = super::control::effective(ev.phase, ev.result, Some(&rec));
        if let Some(status) = TaskStatus::from_phase(&status, ev.result) {
            rec.status = status;
        }
    }
    update_step_checks(&mut rec, ev.ts);
    settle_unended_steps(&mut rec, ev.ts);
    if rec.status == TaskStatus::Done && rec.kind == TaskKind::Simple && !ev.review {
        rec.cursor = 0;
    }
    rec.updated_ms = ev.ts;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
        return None;
    }
    if auto_verified > 0 {
        append_log(
            data,
            &rec.id,
            "verify",
            None,
            ev.id,
            &format!(
                "Hub 核对原始回执 {auto_verified} 项；任务状态 {}",
                rec.status.as_str()
            ),
        );
    }
    // 每轮收尾多写一次：把本轮做完的折进 result 的「已做」，steps 只留没做的。
    // 写回失败只记日志——本轮终态已经落好，不因折写失败回退或阻塞。
    if !confirmation_review
        && matches!(
            ev.phase,
            "done" | "accepted" | "error" | "failed" | "paused" | "cleared" | "not_executed"
        )
        && !super::task_fold::settle(data, &id, &previous_result)
    {
        crate::log_err(
            data,
            &format!("任务卡折写写回失败 {id}：本轮已落盘，卡片按原样保留"),
        );
    }
    let note = if ev.phase == "paused" {
        if ev.result.trim().is_empty() {
            rec.result.as_str()
        } else {
            ev.result
        }
    } else {
        ""
    };
    let phase = if !confirmation_review && (matches!(ev.phase, "done" | "accepted") || late_failure)
    {
        rec.status.as_str()
    } else {
        ev.phase
    };
    append_log(data, &id, &format!("phase:{phase}"), None, ev.id, note);
    Some(rec)
}

/// 任务目标的硬上限：种子每次都追加，不加闸会自己吃光任务线的上下文预算。
pub const GOAL_MAX_BYTES: usize = 16 * super::context::BYTES_PER_KB as usize;

/// 种子正文的归一化口径：只压缩空白，用于「同一条要求被重复塞入」的去重。
fn normalized_requirement(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 建卡尺寸门禁的判据（口径见 R-任务卡）：只回警告，不拒绝。
///
/// 目标字数这条不是常量：默认值只有这一份，运行期可由 `llm.json` 的
/// `card_goal_max_chars` 覆盖（0 ＝ 关闭该条检查），`scripts/task-audit.py` 也取这个默认。
pub const DEFAULT_CARD_GOAL_MAX_CHARS: usize = 4000;
pub const CARD_ACCEPTANCE_MAX: usize = 5;
pub const CARD_STEPS_MAX: usize = 6;

/// 读 `data/llm.json` 里的 `card_goal_max_chars`：文件缺失、格式错、类型不对一律回落默认值。
/// 建卡时才读，改完配置对下一张卡生效，不用重启。
pub fn card_goal_max_chars(data: &Path) -> usize {
    // 优先 rumi.config.json 的 runtime 节，其次 llm.json 的同名字段，最后内置默认。
    if let Some(chars) =
        crate::config::runtime(data).and_then(|runtime| runtime.card_goal_max_chars)
    {
        return usize::try_from(chars).unwrap_or(usize::MAX);
    }
    let Ok(bytes) = std::fs::read(data.join("llm.json")) else {
        return DEFAULT_CARD_GOAL_MAX_CHARS;
    };
    // 整份配置读得通就用配置里的值（网关也读这份，口径一致）；读不通再宽松取这一个字段。
    if let Ok(config) = serde_json::from_slice::<crate::agent::local_model::ChatConfig>(&bytes) {
        return config.card_goal_max_chars();
    }
    match serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|config| {
            config
                .get("card_goal_max_chars")
                .and_then(serde_json::Value::as_u64)
        }) {
        Some(chars) => usize::try_from(chars).unwrap_or(usize::MAX),
        None => DEFAULT_CARD_GOAL_MAX_CHARS,
    }
}

/// 标题里的并列动宾段数：按「并」「和」「＋」切开后，还剩内容的段数。
fn parallel_clauses(title: &str) -> usize {
    title
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .split(['并', '和', '＋', '+'])
        .map(str::trim)
        .filter(|part| part.chars().count() >= 2)
        .count()
}

/// 建卡尺寸检查：命中任一条就回一行「建议拆：{超了哪条}」，全都合格返回 None。
///
/// 四条都是机械判定，不估工作量：误报只多一行提示，漏报才会让卡越滚越大。
pub fn split_suggestion(
    title: &str,
    goal: &str,
    acceptance: usize,
    steps: usize,
    goal_max_chars: usize,
) -> Option<String> {
    let mut hits: Vec<String> = Vec::new();
    let goal_chars = goal.trim().chars().count();
    // 0 ＝ 关闭这条检查，不能落成「任何字数都超」。
    if goal_max_chars > 0 && goal_chars > goal_max_chars {
        hits.push(format!("目标 {goal_chars} 字 >{goal_max_chars}"));
    }
    if acceptance == 0 {
        hits.push("验收 0 项，请补门禁".to_string());
    } else if acceptance > CARD_ACCEPTANCE_MAX {
        hits.push(format!("验收 {acceptance} 项 >{CARD_ACCEPTANCE_MAX}"));
    }
    if steps > CARD_STEPS_MAX {
        hits.push(format!("步骤 {steps} 项 >{CARD_STEPS_MAX}"));
    }
    let clauses = parallel_clauses(title);
    if clauses >= 2 {
        hits.push(format!("标题含 {clauses} 个并列动宾"));
    }
    if hits.is_empty() {
        return None;
    }
    Some(format!("建议拆：{}", hits.join("；")))
}

/// 建卡回执用的尺寸提醒：读刚落盘的记录算一遍，命中就回一行。
pub fn create_split_warning(data: &Path, task_id: &str) -> Option<String> {
    let rec = load(data, task_id)?;
    let title = rec.title.trim();
    let title = if title.is_empty() {
        rec.goal.trim()
    } else {
        title
    };
    split_suggestion(
        title,
        &rec.goal,
        rec.acceptance.len(),
        display_steps(&rec).len(),
        card_goal_max_chars(data),
    )
}

pub fn merge_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("续派任务记录不存在")?;
    if rec.deleted || matches!(rec.status, TaskStatus::Cancelled | TaskStatus::NotExecuted) {
        return Err("不能续派已删除或停止的任务".into());
    }
    if rec.awaiting_receipt_review() {
        return Err(rec.receipt_review_notice());
    }
    if update.text.trim().is_empty() {
        return Err("续派新增要求不能为空".into());
    }
    if rec.requirement_updates.contains(&update) {
        return Ok(rec);
    }
    let normalized = normalized_requirement(&update.text);
    if rec
        .requirement_updates
        .iter()
        .any(|existing| normalized_requirement(&existing.text) == normalized)
    {
        return Ok(rec);
    }
    if rec.original_request.is_empty() {
        rec.original_request = rec.goal.clone();
    }
    if !rec.goal.contains(&rec.original_request) {
        rec.goal = format!("{}\n\n{}", rec.original_request, rec.goal);
    }
    let addition = format!("\n\n新增要求（来源 {}）：\n{}", update.source, update.text);
    if rec.goal.len() + addition.len() > GOAL_MAX_BYTES {
        return Err(format!(
            "任务目标已达上限（{}KB），未追加：请另开任务",
            GOAL_MAX_BYTES / super::context::BYTES_PER_KB as usize
        ));
    }
    rec.goal.push_str(&addition);
    bind_aide_session_ids(&mut rec);
    if !update.acceptance.trim().is_empty() && !rec.acceptance.contains(&update.acceptance) {
        rec.acceptance.push(update.acceptance.clone());
    }
    // 旧结论不清空：清空会把已结案任务打回 planned 并逼它重跑验收，只标 stale。
    if !rec.acceptance_result.is_empty() {
        rec.acceptance_stale = true;
    }
    reset_verification_repair(&mut rec);
    rec.priority = rec.priority.max(infer_priority(&update.text));
    if rec.status == TaskStatus::Done {
        rec.status = TaskStatus::Planned;
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("续派要求保存失败：{error}"))?;
    Ok(rec)
}

/// 执行途中收到的补充（线索、证据、口径）：只追加需求更新，不动 goal、不动验收。
/// 与 `merge_requirement` 分工：改目标的走那条，纯补充走这条。
/// 之所以要落卡：执行端只在 job 存活期间接追问，卡片一结一轮就暂停，
/// 下一轮的模型只看得到卡，看不到上一轮 job 里的追问。
pub fn record_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("任务记录不存在")?;
    if rec.deleted || rec.status == TaskStatus::Cancelled {
        return Err("不能向已删除或停止的任务追加补充".into());
    }
    if update.text.trim().is_empty() {
        return Err("补充内容不能为空".into());
    }
    let normalized = normalized_requirement(&update.text);
    if rec
        .requirement_updates
        .iter()
        .any(|existing| normalized_requirement(&existing.text) == normalized)
    {
        return Ok(rec);
    }
    if !rec.acceptance_result.is_empty() {
        rec.acceptance_stale = true;
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = rumi_core::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("补充保存失败：{error}"))?;
    Ok(rec)
}

/// plan 压栈时的「塞种子」入口：在续派基础上拒掉不该被改写意图的状态。
/// 直接续跑（resume）不走这里，否则失败的任务就无法续跑了。
pub fn seed_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let rec = load(data, task_id).ok_or("目标任务记录不存在")?;
    match rec.status {
        TaskStatus::Blocked => return Err("任务在等回答，塞种子会盖掉待确认问题".into()),
        TaskStatus::Failed => return Err("任务已失败，先看失败原因再另开任务".into()),
        _ => {}
    }
    merge_requirement(data, task_id, update)
}

/// 轻量相似判断：ASCII 单词按整词、其余（中文等）按单字作为比较单元；
/// 判不准时返回 false（宁可多开任务）。
pub fn similar_request(left: &str, right: &str) -> bool {
    let normalize = |text: &str| {
        let mut units: Vec<String> = Vec::new();
        let mut word = String::new();
        for ch in text.chars().flat_map(char::to_lowercase) {
            if ch.is_ascii_alphanumeric() {
                word.push(ch);
                continue;
            }
            if !word.is_empty() {
                units.push(std::mem::take(&mut word));
            }
            if ch.is_alphanumeric() {
                units.push(ch.to_string());
            }
        }
        if !word.is_empty() {
            units.push(word);
        }
        units
    };
    let left = normalize(left);
    let right = normalize(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let (short, long) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if short.len() >= 3
        && long
            .windows(short.len())
            .any(|part| part == short.as_slice())
    {
        return true;
    }

    let longest = left.len().max(right.len());
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut current = Vec::with_capacity(right.len() + 1);
        current.push(i + 1);
        for (j, b) in right.iter().enumerate() {
            current.push(
                (previous[j + 1] + 1)
                    .min(current[j] + 1)
                    .min(previous[j] + usize::from(a != b)),
            );
        }
        previous = current;
    }
    if previous[right.len()] * 4 <= longest {
        return true;
    }

    let (shorter, longer) = if left.len() <= right.len() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    if shorter.len() < 3 {
        return false;
    }
    let mut covered = vec![false; shorter.len()];
    for (index, pair) in shorter.windows(2).enumerate() {
        if longer.windows(2).any(|other| other == pair) {
            covered[index] = true;
            covered[index + 1] = true;
        }
    }
    let shared = covered.into_iter().filter(|covered| *covered).count();
    shared >= 3 && shared * 3 >= shorter.len()
}

/// 双字覆盖率：plan 的步骤标题里有多少相邻字对在候选任务的步骤标题里出现过。
/// 用量：只有覆盖率 ≥ [`STEP_OVERLAP_THRESHOLD`] 才算「同一批工作」。
pub const STEP_OVERLAP_THRESHOLD: f64 = 0.5;

fn double_chars(text: &str) -> Vec<(char, char)> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    chars.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

pub fn step_overlap(plan_titles: &[String], steps: &[TaskStep]) -> f64 {
    let left: Vec<(char, char)> = plan_titles
        .iter()
        .flat_map(|title| double_chars(title))
        .collect();
    if left.is_empty() {
        return 0.0;
    }
    let right: std::collections::HashSet<(char, char)> = steps
        .iter()
        .flat_map(|step| double_chars(&step.title))
        .collect();
    if right.is_empty() {
        return 0.0;
    }
    let hit = left.iter().filter(|pair| right.contains(pair)).count();
    hit as f64 / left.len() as f64
}

fn step_status(s: TodoStatus) -> StepStatus {
    match s {
        TodoStatus::Pending => StepStatus::Pending,
        TodoStatus::InProgress => StepStatus::Running,
        TodoStatus::Completed => StepStatus::Done,
        TodoStatus::Failed => StepStatus::Failed,
        TodoStatus::Skipped => StepStatus::Skipped,
    }
}

fn settle_previous_running_steps(steps: &mut [TaskStep], now: u64) {
    let Some(keep_n) = steps
        .iter()
        .filter(|step| step.status == StepStatus::Running)
        .map(|step| step.n)
        .max()
    else {
        return;
    };
    let keep_started = steps
        .iter()
        .find(|step| step.n == keep_n)
        .map_or(0, |step| step.started_ms);
    let close_ts = if keep_started > 0 { keep_started } else { now };
    for step in steps {
        if step.status != StepStatus::Running || step.n == keep_n {
            continue;
        }
        step.status = StepStatus::Done;
        if step.started_ms == 0 {
            step.started_ms = close_ts;
        }
        if step.ended_ms == 0 {
            step.ended_ms = close_ts.max(step.started_ms);
        }
    }
}

/// `rumi_plan` 快照 → steps/cursor（单向）。按序号 n（缺省按位置）对齐旧步骤：
/// 保留起止时间；已 done 的步骤若新 plan 标 pending 或缺失，保留 done（除非 redo）。
/// 返回 (steps, cursor, 被保留的序号)。
pub fn steps_from_plan(
    old: &[TaskStep],
    items: &[Todo],
    job_id: &str,
    agent: &str,
    now: u64,
) -> (Vec<TaskStep>, u32, Vec<u32>) {
    let mut kept = Vec::new();
    let mut steps: Vec<TaskStep> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let n = item.n.unwrap_or(i as u32 + 1);
            let prev = old
                .iter()
                .find(|s| s.n == n)
                .or_else(|| old.iter().find(|s| s.title == item.title));
            let mut status = step_status(item.status);
            if status == StepStatus::Done
                && item.summary.trim().is_empty()
                && prev.is_none_or(|step| step.summary.trim().is_empty())
            {
                status = StepStatus::Pending;
            }
            if !item.redo
                && status == StepStatus::Pending
                && prev.is_some_and(|p| p.status == StepStatus::Done)
            {
                status = StepStatus::Done;
                kept.push(n);
            }
            let started_ms = prev.map_or(0, |s| s.started_ms);
            let started_ms = if started_ms == 0 && status != StepStatus::Pending {
                now
            } else {
                started_ms
            };
            let ended_ms = match (status, prev.map_or(0, |s| s.ended_ms)) {
                (StepStatus::Done | StepStatus::Failed | StepStatus::Skipped, 0) => now,
                (StepStatus::Done | StepStatus::Failed | StepStatus::Skipped, t) => t,
                _ => 0,
            };
            let keep_prev = status == StepStatus::Done && kept.last() == Some(&n);
            TaskStep {
                n,
                title: item.title.clone(),
                status,
                agent: if !item.agent.is_empty() {
                    item.agent.clone()
                } else if keep_prev {
                    prev.map_or(agent.to_string(), |p| p.agent.clone())
                } else {
                    agent.to_string()
                },
                started_ms,
                ended_ms,
                summary: {
                    let mut summary = prev.map(|s| s.summary.clone()).unwrap_or_default();
                    if !item.summary.is_empty() && !summary.lines().any(|line| line == item.summary)
                    {
                        if !summary.is_empty() {
                            summary.push('\n');
                        }
                        summary.push_str(&item.summary);
                    }
                    summary
                },
                job_id: if keep_prev {
                    prev.map_or(job_id.to_string(), |p| p.job_id.clone())
                } else {
                    job_id.to_string()
                },
                confirmations: prev
                    .filter(|s| s.n == n)
                    .map(|s| s.confirmations.clone())
                    .unwrap_or_default(),
            }
        })
        .collect();
    for prev in old {
        if (prev.status == StepStatus::Done || !prev.confirmations.is_empty())
            && !steps.iter().any(|s| s.n == prev.n)
        {
            steps.push(prev.clone());
            if prev.status == StepStatus::Done {
                kept.push(prev.n);
            }
        }
    }
    settle_previous_running_steps(&mut steps, now);
    super::step_summary::normalize_steps(&mut steps);
    steps.sort_by_key(|s| s.n);
    let cursor = steps
        .iter()
        .find(|s| {
            s.status != StepStatus::Done
                && s.status != StepStatus::Skipped
                && items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.n.unwrap_or(i as u32 + 1) == s.n)
        })
        .map_or(0, |s| s.n);
    (steps, cursor, kept)
}

pub fn validate_plan_results(
    data: &Path,
    job_id: &str,
    items: Option<&[Todo]>,
    meta: Option<&rumi_core::protocol::PlanMeta>,
) -> Result<(), String> {
    let _ = items;
    if let Some(meta) = meta {
        if meta.acceptance_result.is_some() {
            return Err("验收结论请用 rumi_task.verify 写入，rumi_plan 只保留待验清单".into());
        }
        validate_observable_checks(&meta.acceptance)?;
        if !meta.acceptance.is_empty()
            && owner(data, job_id)
                .and_then(|id| load(data, &id))
                .is_some_and(|rec| rec.dispatch_spec.is_some() && rec.acceptance != meta.acceptance)
        {
            return Err("派单验收项由建卡方确定；执行者不能用 rumi_plan 改写".into());
        }
    }
    Ok(())
}

/// 写入任务的官方验收结论，供完成门禁使用。空列表表示清除已有结论。
#[cfg(test)]
pub fn apply_acceptance_results(
    data: &Path,
    task_id: &str,
    results: Vec<AcceptanceResult>,
) -> Result<TaskRecord, String> {
    apply_verified_results(data, task_id, results, None, None)
}

pub(crate) fn apply_verified_results(
    data: &Path,
    task_id: &str,
    mut results: Vec<rumi_core::protocol::AcceptanceResult>,
    hub_rechecker: Option<&str>,
    receipt: Option<&rumi_core::protocol::TaskReceiptRef>,
) -> Result<TaskRecord, String> {
    rumi_core::protocol::validate_acceptance_results(&results)?;
    let mut rec = load(data, task_id).ok_or("找不到任务记录")?;
    if rec.status == TaskStatus::NotExecuted {
        return Err("原操作未执行，无交付可验收".into());
    }
    if !rec.dispatch_id.is_empty() {
        let current = rec.receipt_ref().ok_or_else(|| {
            format!(
                "缺少当前派单批次的有效回执，不能验收；待核验原文：{}",
                rec.acceptance.join("；")
            )
        })?;
        if receipt != Some(&current) {
            return Err(
                "验收回执引用缺失或已失效；请用 show 读取 delivery_state.receipt 后补验".into(),
            );
        }
        if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            return Err("当前任务仍在排队或执行；请等本轮回执后再验收".into());
        }
    }
    let checks: Vec<String> = rec
        .acceptance
        .iter()
        .map(|check| normalize_check(check))
        .collect();
    if checks.is_empty() && !results.is_empty() {
        return Err("核对结果包含未约定验收项：该卡验收 0 项，先用 rumi_task update 补写".into());
    }
    for result in &mut results {
        let normalized = normalize_check(&result.text);
        let Some(index) = checks.iter().position(|check| check == &normalized) else {
            let acceptance_preview = rec
                .acceptance
                .iter()
                .take(5)
                .map(std::string::String::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(format!(
                "核对结果包含未约定验收项：{}\n该卡验收项原文清单（最多 5 条）：\n{}",
                result.text, acceptance_preview
            ));
        };
        if !rec.dispatch_id.is_empty() {
            result.text = rec.acceptance[index].clone();
        }
    }
    if rec.steps.is_empty() {
        // 没有步骤的卡按任务级验收落结论（step=0）：没有步骤可挂，也就没有步骤能卡住
        // 收口。这样这类卡的 verify 能受理，settle_after_verify 只按验收清单判完成。
        for result in &mut results {
            result.step = 0;
        }
    } else if results
        .iter()
        .any(|result| result.step != 0 && !rec.steps.iter().any(|step| step.n == result.step))
    {
        return Err("核对结果关联的步骤不存在".into());
    }
    let mut receipt_checks = if !results.is_empty() || rec.verification_repair_attempted {
        fill_delivery_checks(&rec, &mut results)
    } else {
        Vec::new()
    };
    if !rec.dispatch_id.is_empty() {
        receipt_checks.extend(reconcile_literal_checks(&rec, &mut results));
        results.sort_by_key(|result| {
            rec.acceptance
                .iter()
                .position(|check| check == &result.text)
        });
    }
    if !rec.dispatch_id.is_empty()
        && results == rec.acceptance_result
        && !rec.acceptance_stale
        && (rec.status == TaskStatus::Done || acceptance_error(&rec.acceptance, &results).is_some())
    {
        return Ok(rec);
    }
    let rechecker = hub_rechecker.filter(|_| rec.verification_repair_attempted);
    if rec.verification_repair_attempted {
        if rec.dispatch_id.is_empty() || acceptance_error(&rec.acceptance, &results).is_none() {
            ensure_fresh_verification(data, &rec, &results, &receipt_checks, rechecker.is_some())?;
        }
    }
    rec.acceptance_result = results;
    rec.acceptance_stale = false;
    reset_verification_repair(&mut rec);
    let now = rumi_core::protocol::now_ms();
    update_step_checks(&mut rec, now);
    let returned = if rec.status == TaskStatus::Done
        || (!rec.dispatch_id.is_empty() && !rec.acceptance.is_empty())
    {
        completion_error(&rec).map(|reason| {
            if !matches!(rec.status, TaskStatus::Running | TaskStatus::Queued) {
                rec.status = TaskStatus::Paused;
            }
            let job_id = if rec.delivery_job.is_empty() {
                rec.id.clone()
            } else {
                rec.delivery_job.clone()
            };
            mark_verification_return(&mut rec, &job_id);
            if rec.awaiting_receipt_review()
                && !matches!(rec.status, TaskStatus::Running | TaskStatus::Queued)
            {
                rec.status = TaskStatus::Blocked;
            }
            let note = verification_repair_note(&rec, reason);
            rec.result = super::task_fold::with_note(&rec.result, &note);
            (job_id, note)
        })
    } else {
        None
    };
    let settled = settle_after_verify(&mut rec);
    rec.updated_ms = now;
    save(data, &rec).map_err(|error| format!("验收结论保存失败：{error}"))?;
    append_log(
        data,
        &rec.id,
        "verify",
        None,
        &rec.id,
        &format!(
            "验收结论 {} 项；任务状态 {}{}",
            rec.acceptance_result.len(),
            rec.status.as_str(),
            rechecker.map_or_else(String::new, |who| format!("；Hub 补验者 {who}"))
        ),
    );
    if let Some(note) = settled {
        append_log(data, &rec.id, "verify", None, &rec.id, note);
    }
    if let Some((job_id, note)) = returned {
        append_log(data, &rec.id, "verify", None, &job_id, &note);
    }
    Ok(rec)
}

fn ensure_fresh_verification(
    data: &Path,
    rec: &TaskRecord,
    results: &[AcceptanceResult],
    receipt_checks: &[String],
    hub_recheck: bool,
) -> Result<(), String> {
    if let Some(error) = acceptance_error(&rec.acceptance, results) {
        return Err(format!("验收退回后须提交完整的通过结论：{error}"));
    }
    let prior_evidence = |result: &AcceptanceResult| {
        let evidence = normalize_check(&result.evidence);
        evidence.is_empty()
            || evidence == normalize_check(&result.text)
            || rec
                .acceptance_result
                .iter()
                .any(|old| normalize_check(&old.evidence) == evidence)
    };
    let was_passed = |result: &AcceptanceResult| {
        if rec
            .verification_rejected_checks
            .iter()
            .any(|check| normalize_check(check) == normalize_check(&result.text))
        {
            return false;
        }
        let mut previous = rec
            .acceptance_result
            .iter()
            .filter(|old| normalize_check(&old.text) == normalize_check(&result.text));
        let passed = previous
            .next()
            .is_some_and(|old| old.result == "pass" && !old.evidence.trim().is_empty());
        passed && previous.next().is_none()
    };
    if !results.iter().any(|result| !prior_evidence(result))
        || results
            .iter()
            .any(|result| !was_passed(result) && prior_evidence(result))
    {
        return Err("验收退回后必须补交新证据，不能重用旧证据或照抄验收项".into());
    }
    if hub_recheck
        || results
            .iter()
            .filter(|result| !was_passed(result))
            .all(|result| receipt_checks.contains(&result.text))
    {
        return Ok(());
    }
    let rejected_ms = verification_return_ms(data, rec);
    let has_fresh_receipt = rec
        .jobs
        .iter()
        .map(String::as_str)
        .chain([rec.id.as_str()])
        .any(|job| {
            read_tool_events(data, job).iter().any(|event| {
                event.ts > rejected_ms
                    && event.succeeded()
                    && (event.is_readback()
                        || matches!(
                            event.action.as_str(),
                            "检查/测试"
                                | "测试"
                                | "执行命令"
                                | "执行"
                                | "检索"
                                | "检索代码"
                                | "网络取证"
                                | "浏览器检查"
                                | "界面检查"
                                | "查询资料"
                                | "子代理状态核对"
                        ))
            })
        });
    if !has_fresh_receipt {
        return Err("验收退回后缺少补验成功的工具回执".into());
    }
    Ok(())
}

pub(crate) fn verification_return_ms(data: &Path, rec: &TaskRecord) -> u64 {
    if rec.verification_rejected_ms != 0 {
        rec.verification_rejected_ms
    } else {
        read_log(data, &rec.id)
            .iter()
            .filter(|line| {
                line["job_id"].as_str() == Some(rec.verification_repair_job.as_str())
                    && matches!(line["event"].as_str(), Some("verify" | "verify_escalated"))
            })
            .filter_map(|line| line["ts"].as_u64())
            .max()
            .unwrap_or(rec.created_ms)
    }
}

/// 验收一过就结案：口径是「干完就显示已完成」，而不是等人再确认一句。
///
/// 只在卡片确实没有活干时生效——有验收清单、结论已覆盖全部验收项、步骤全
/// done/skipped。执行中的卡片不在这里收口：那一轮由 job 终态投影决定，抢跑
/// 之后紧接着的 queued 事件会把 done 改回去。没有验收清单的卡片也不自动结案，
/// 否则任何「步骤都点完了」的暂停卡都会被当成完成。
fn settle_after_verify(rec: &mut TaskRecord) -> Option<&'static str> {
    if !matches!(
        rec.status,
        TaskStatus::Paused | TaskStatus::Blocked | TaskStatus::Planned
    ) {
        return None;
    }
    if rec.acceptance.is_empty() || rec.acceptance_result.is_empty() {
        return None;
    }
    if rec
        .steps
        .iter()
        .any(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
    {
        return None;
    }
    if completion_error(rec).is_some() {
        return None;
    }
    rec.status = TaskStatus::Done;
    if rec.kind == TaskKind::Simple {
        rec.cursor = 0;
    }
    Some("验收全部通过且步骤已清空，自动结案为已完成")
}

/// 一次 rumi_plan：items 为 None 时只写内容（简单任务）。
pub fn on_plan_update(
    data: &Path,
    job_id: &str,
    agent: &str,
    items: Option<&[Todo]>,
    meta: Option<&rumi_core::protocol::PlanMeta>,
) -> Option<TaskRecord> {
    if let Err(error) = validate_plan_results(data, job_id, items, meta) {
        crate::log_err(data, &format!("任务核对更新失败：{error}"));
        return None;
    }
    let id = owner(data, job_id)?;
    let mut rec = load(data, &id)?;
    let now = rumi_core::protocol::now_ms();
    if let Some(meta) = meta {
        if !meta.goal.trim().is_empty() {
            rec.title = crate::clip_head(meta.goal.trim().lines().next().unwrap_or_default(), 200);
            if rec.requirement_updates.is_empty() {
                rec.goal = meta.goal.trim().to_string();
            }
            bind_aide_session_ids(&mut rec);
        }
        if !meta.scope.trim().is_empty() {
            rec.scope_note = meta.scope.trim().to_string();
        }
        if !meta.no_go.is_empty() {
            rec.no_go = meta.no_go.clone();
        }
        if !meta.acceptance.is_empty() {
            if rec.requirement_updates.is_empty() {
                rec.acceptance = meta.acceptance.clone();
            } else {
                for check in &meta.acceptance {
                    if !rec.acceptance.contains(check) {
                        rec.acceptance.push(check.clone());
                    }
                }
            }
        }
        append_log(
            data,
            &id,
            "meta",
            None,
            job_id,
            &format!("验收 {} 项", rec.acceptance.len()),
        );
        rec.acceptance_result.retain(|result| {
            rec.acceptance
                .iter()
                .any(|check| check.trim() == result.text.trim())
        });
    }
    let mut kept = Vec::new();
    if let Some(items) = items {
        rec.acceptance_result.retain(|result| {
            result.step == 0
                || !items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.redo && item.n.unwrap_or(i as u32 + 1) == result.step)
        });
        let (mut steps, cursor, k) = steps_from_plan(&rec.steps, items, job_id, agent, now);
        if let Some(step) = rec
            .confirmation
            .as_ref()
            .and_then(|c| rec.steps.iter().find(|s| s.n == c.step))
            .filter(|s| !steps.iter().any(|next| next.n == s.n))
        {
            steps.push(step.clone());
            steps.sort_by_key(|s| s.n);
        }
        if let Some(last) = steps.last_mut() {
            if !last.title.starts_with("核对：") {
                last.title = format!("核对：{}", last.title);
            }
        }
        let changes: Vec<_> = steps
            .iter()
            .filter(|next| {
                !rec.steps
                    .iter()
                    .any(|old| old.n == next.n && old.title == next.title)
            })
            .map(|step| format!("第{}步：{}", step.n, step.title))
            .chain(
                rec.steps
                    .iter()
                    .filter(|old| !steps.iter().any(|next| next.n == old.n))
                    .map(|step| format!("删除第{}步：{}", step.n, step.title)),
            )
            .collect();
        let change = (!rec.steps.is_empty() && !changes.is_empty()).then(|| {
            format!(
                "计划变更：{:+} 步，原因：{}",
                steps.len() as i64 - rec.steps.len() as i64,
                changes.join("；")
            )
        });
        kept = k;
        rec.steps = steps;
        rec.cursor = cursor;
        if let Some(change) = change {
            append_step_note(&mut rec, &change);
            append_log(data, &id, "plan_change", None, job_id, &change);
        }
        if !rec.steps.is_empty() {
            rec.kind = TaskKind::Planned;
        }
    }
    update_step_checks(&mut rec, now);
    settle_unended_steps(&mut rec, now);
    rec.updated_ms = now;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务计划保存失败：{error}"));
        return None;
    }
    if items.is_some() {
        let done = rec
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        append_log(
            data,
            &id,
            "plan",
            (rec.cursor > 0).then_some(rec.cursor),
            job_id,
            &format!("{done}/{}", rec.steps.len()),
        );
    }
    if !kept.is_empty() {
        let list: Vec<String> = kept.iter().map(u32::to_string).collect();
        append_log(
            data,
            &id,
            "keep_done",
            None,
            job_id,
            &format!(
                "新计划把已完成的第 {} 步标成未完成或漏掉，保留完成（要重做请标 redo）",
                list.join("、")
            ),
        );
    }
    Some(rec)
}

fn kind_str(k: TaskKind) -> &'static str {
    match k {
        TaskKind::Simple => "simple",
        TaskKind::Planned => "planned",
    }
}

/// tasks 页数据：旧链推导为底，叠上 `log/task` 记录的步骤等字段；
/// 再补上 kind 为空、仍在排队或执行的普通派发，让进行中的任务可见。
pub fn view(
    data: &Path,
    rows: &[super::JobRecord],
    person: &str,
) -> Vec<rumi_core::protocol::Task> {
    view_in_repo(data, rows, person, None, None)
}

/// 变更动作用的任务查找：默认视图 + 软删卡按记录投影补进来。
///
/// 软删卡的 job 行常跟着一起没了，`view` 里又被 `deleted` 集合剔掉，于是
/// 任何按 id 找不到的报错都会落到「任务不存在或不可见」。这里按记录直接投影，
/// 状态取记录原值。软删卡的 `source.from` 常为空串，这批不按提出人过滤，
/// 否则这些卡永远改不动。
pub fn view_with_deleted(
    data: &Path,
    rows: &[super::JobRecord],
    person: &str,
) -> Vec<rumi_core::protocol::Task> {
    let mut tasks = view(data, rows, person);
    let known: std::collections::HashSet<String> =
        tasks.iter().map(|task| task.id.clone()).collect();
    let mut deleted: Vec<TaskRecord> =
        matching(data, |record| record.deleted && !known.contains(&record.id));
    deleted.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    tasks.extend(deleted.into_iter().map(task_from_record));
    tasks
}

/// 「最近删除」：被软删的任务，按最后改动时间新的在前。
///
/// 与 [`view`] 分开取数：已删任务的 job 行可能一起没了，按记录直接投影，
/// 只带列表与详情读得懂的字段。`person` 为空表示不限提出人。
pub fn view_deleted(data: &Path, person: &str, limit: usize) -> Vec<rumi_core::protocol::Task> {
    let mut records: Vec<TaskRecord> = matching(data, |record| {
        record.deleted && (person.is_empty() || record.source.from == person)
    });
    records.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(a.id.cmp(&b.id)));
    records.truncate(limit);
    records.into_iter().map(task_from_record).collect()
}

fn task_from_record(record: TaskRecord) -> rumi_core::protocol::Task {
    use rumi_core::protocol::{Scope, Task};
    let title = if record.requirement_updates.is_empty() || record.title.trim().is_empty() {
        record.goal.trim()
    } else {
        record.title.trim()
    };
    let title = if title.is_empty() {
        record.title.trim()
    } else {
        title
    };
    let title = if title.is_empty() {
        record.id.clone()
    } else {
        crate::clip_head(title.lines().next().unwrap_or_default(), 200)
    };
    Task {
        title,
        id: record.id.clone(),
        job_id: record
            .jobs
            .last()
            .cloned()
            .unwrap_or_else(|| record.id.clone()),
        jobs: record.jobs.clone(),
        scope: Scope::Room,
        peer: None,
        from: record.source.from.clone(),
        runner: record.runner.clone(),
        execution_device: record.execution_device.clone(),
        context_bytes: None,
        status: record.status.as_str().into(),
        result: crate::clip_ends(&record.result, 2000),
        created_ms: record.created_ms,
        updated_ms: record.updated_ms,
        priority: record.priority,
        resources: record.resources.clone(),
        depends_on: record.depends_on.clone(),
        queue_order: 0,
        todos: Vec::new(),
        kind: kind_str(record.kind).into(),
        source: record.source.kind.as_str().into(),
        cursor: record.cursor,
        steps: display_steps(&record).to_vec(),
        goal: record.goal.clone(),
        scope_note: record.scope_note.clone(),
        no_go: record.no_go.clone(),
        acceptance: record.acceptance.clone(),
        acceptance_result: record.acceptance_result.clone(),
        external_links: record.external_links.clone(),
        cron: cron_of(&record.source.submission_id)
            .unwrap_or_default()
            .to_string(),
        confirmation: record.confirmation.clone(),
    }
}

fn view_in_repo(
    data: &Path,
    rows: &[super::JobRecord],
    person: &str,
    repo: Option<&Path>,
    projected_records: Option<&std::collections::HashMap<String, TaskRecord>>,
) -> Vec<rumi_core::protocol::Task> {
    use rumi_core::protocol::{Scope, Task};
    use std::collections::{HashMap, HashSet};
    let mut recs: HashMap<String, TaskRecord> =
        all(data).into_iter().map(|r| (r.id.clone(), r)).collect();
    if super::cache::with(data, |_| ()).is_some() {
        // `recs` 按任务 id 建键，job 行里只有 job id：先经 `log/task/job/{job}`
        // 的归属换成任务 id，再喂 `fresh_record`。直接拿 `row.id` 会让记录文件永远
        // 查不到（`log/task/{job_id}.json` 不存在），刷新循环整体空转。
        let task_ids: HashSet<String> =
            rows.iter().filter_map(|row| owner(data, &row.id)).collect();
        for id in task_ids {
            let refreshed =
                super::cache::fresh_record(data, &id).unwrap_or_else(|| load_disk(data, &id));
            match refreshed {
                Some(record) => {
                    recs.insert(id, record);
                }
                None => {
                    recs.remove(&id);
                }
            }
        }
    }
    let cleared: HashSet<_> = rows
        .iter()
        .filter(|row| row.phase == "cleared")
        .map(|row| row.id.as_str())
        .collect();
    // A persisted task is its own control boundary, even if its first job
    // references an older conversation or another task.
    let mut rows = rows.to_vec();
    let indexed: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
    for rec in recs.values().filter(|rec| {
        !rec.deleted
            && !rec.source.from.is_empty()
            && !rec.goal.is_empty()
            && matches!(rec.scope.as_str(), "room" | "dm")
            && !indexed.contains(&rec.id)
    }) {
        rows.push(super::JobRecord {
            id: rec.id.clone(),
            from: rec.source.from.clone(),
            runner: rec.runner.clone(),
            phase: rec.status.as_str().into(),
            task: rec.goal.clone(),
            result: rec.result.clone(),
            snippet: String::new(),
            submission_id: rec.source.submission_id.clone(),
            parent: String::new(),
            kind: "managed_task".into(),
            scope: rec.scope.clone(),
            created_ms: rec.created_ms,
            updated_ms: rec.updated_ms,
        });
    }
    for row in &mut rows {
        if let Some(rec) = recs.get(&row.id) {
            row.parent.clear();
            row.kind = "managed_task".into();
            if !rec.scope.is_empty() {
                row.scope = rec.scope.clone();
            }
            if !rec.source.from.is_empty() {
                row.from = rec.source.from.clone();
            }
        }
        // cleared 只隐藏无任务记录的旧对话；有记录的任务仍可查看和续跑。
        if row.phase == "cleared" {
            if let Some(rec) = recs
                .values()
                .find(|rec| rec.id == row.id || rec.jobs.contains(&row.id))
            {
                let mut rec = rec.clone();
                rec.pending.clear();
                row.phase = super::control::effective("cleared", &row.result, Some(&rec));
            }
        }
    }
    let mut tasks = super::task_list(&rows, person);
    let deleted: HashSet<String> = recs
        .values()
        .filter(|rec| rec.deleted)
        .map(|rec| rec.id.clone())
        .collect();
    let merged: HashSet<String> = recs
        .values()
        .flat_map(|rec| rec.merged_from.iter().cloned())
        .collect();
    tasks.retain(|task| !deleted.contains(&task.id) && !merged.contains(&task.id));
    for task in &mut tasks {
        if task.status == "accepted" {
            task.status = "done".into();
        }
        if let Some(rec) = recs.get(&task.id) {
            let projected = projected_records.and_then(|records| records.get(&task.id));
            let mut rec = projected.unwrap_or(rec).clone();
            if projected.is_none() {
                project_accepted(data, &mut rec, &rows, repo);
            }
            if cleared.contains(task.job_id.as_str()) {
                rec.pending.clear();
            }
            let rec = &rec;
            for job in &rec.jobs {
                if !task.jobs.contains(job) {
                    task.jobs.push(job.clone());
                }
            }
            // 旧记录的 goal 可能已更新，而 title 仍是最初请求；续派记录则保留完整 goal。
            let title = if rec.requirement_updates.is_empty() || rec.title.trim().is_empty() {
                rec.goal.trim()
            } else {
                rec.title.trim()
            };
            let title = if title.is_empty() {
                rec.title.trim()
            } else {
                title
            };
            if !title.is_empty() {
                task.title = crate::clip_head(title.lines().next().unwrap_or_default(), 200);
            }
            task.kind = kind_str(rec.kind).into();
            task.source = rec.source.kind.as_str().into();
            task.cron = cron_of(&rec.source.submission_id)
                .unwrap_or_default()
                .to_string();
            task.cursor = rec.cursor;
            task.steps = display_steps(rec).to_vec();
            task.goal = rec.goal.clone();
            task.goal
                .push_str(&crate::aide::task_session::block(&rec.aide_sessions));
            task.scope_note = rec.scope_note.clone();
            task.no_go = rec.no_go.clone();
            task.acceptance = rec.acceptance.clone();
            task.acceptance_result = rec.acceptance_result.clone();
            task.external_links = rec.external_links.clone();
            task.confirmation = rec.confirmation.clone();
            task.execution_device = rec.execution_device.clone();
            task.context_bytes = Some(
                if cleared.contains(task.job_id.as_str()) && !recs[&task.id].pending.is_empty() {
                    super::context::measured_bytes(rec)
                } else {
                    super::cache::with(data, |state| state.bytes.get(&rec.id).copied())
                        .flatten()
                        .unwrap_or_else(|| super::context::measured_bytes(rec))
                },
            );
            if super::control::pending_confirmation(rec).is_some()
                || rec.result.contains(WRITEBACK_ERROR_NOTE_PREFIX)
                || rec.awaiting_receipt_review()
            {
                task.runner = rec.runner.clone();
                task.result = crate::clip_ends(&rec.result, 2000);
            }
            task.priority = rec.priority;
            task.created_ms = rec.created_ms;
            task.resources = rec.resources.clone();
            task.depends_on = rec.depends_on.clone();
            task.status = super::control::effective(&task.status, &task.result, Some(rec));
            if task.status == "paused"
                && (rec.status == TaskStatus::Paused || task.result.is_empty())
            {
                task.result = crate::clip_ends(&rec.result, 2000);
            }
        } else {
            let origin = super::root(&rows, &task.job_id).expect("task has an origin row");
            let latest = rows.iter().find(|row| row.id == task.job_id).unwrap();
            task.context_bytes = Some(super::context::measured_bytes(&TaskRecord {
                goal: origin.task.clone(),
                result: latest.result.clone(),
                ..Default::default()
            }));
            task.status = super::control::effective(&task.status, &task.result, None);
        }
    }
    let known: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
    for row in &rows {
        if !row.kind.is_empty()
            || !row.parent.is_empty()
            || !matches!(row.phase.as_str(), "queued" | "inflight")
            || known.contains(&row.id)
            || deleted.contains(&row.id)
            || merged.contains(&row.id)
        {
            continue;
        }
        let (scope, peer) = match row.scope.as_str() {
            "room" => (Scope::Room, None),
            "dm" if row.from == person => (Scope::Dm, Some(row.runner.clone())),
            "dm" if row.runner == person => (Scope::Dm, Some(row.from.clone())),
            _ => continue,
        };
        let title = if row.task.starts_with("[WIP]") {
            crate::clip_head(&row.task, 600)
        } else {
            crate::clip_head(&format!("[WIP] {}", row.task), 600)
        };
        tasks.push(Task {
            id: row.id.clone(),
            job_id: row.id.clone(),
            jobs: vec![row.id.clone()],
            scope,
            peer,
            from: row.from.clone(),
            runner: row.runner.clone(),
            execution_device: String::new(),
            context_bytes: Some(super::context::measured_bytes(&TaskRecord {
                goal: row.task.clone(),
                result: row.result.clone(),
                ..Default::default()
            })),
            title,
            status: row.phase.clone(),
            result: crate::clip_ends(&row.result, 2000),
            created_ms: row.created_ms,
            updated_ms: row.updated_ms,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: "simple".into(),
            source: "chat".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            acceptance: Vec::new(),
            acceptance_result: Vec::new(),
            external_links: Vec::new(),
            cron: String::new(),
            confirmation: None,
        });
    }
    tasks.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
    tasks
}

pub const ORPHAN_NOTE: &str = "hub 重启后已暂停，可续跑";
/// 客户端/执行者断线时任务落 paused 的说明。
pub const DISCONNECT_NOTE: &str = "客户端断线，已暂停，可续跑";
/// 执行端进程已不在（重启/断线/租约超时）时任务落 paused 的说明。
pub const EXECUTION_LOST_NOTE: &str = "执行端重启/断线，进程已不在";

/// hub 内存里已没有的排队/执行任务（hub 重启或失联）显示为 paused，可续跑，不再算失败。
/// 返回是否改了。
pub fn pause_orphan(task: &mut rumi_core::protocol::Task, alive: bool) -> bool {
    if alive
        || !matches!(
            task.status.as_str(),
            "queued" | "inflight" | "running" | "continue" | "handoff"
        )
    {
        return false;
    }
    task.status = "paused".into();
    task.result = ORPHAN_NOTE.into();
    true
}

/// 把运行中的记录落成 paused（有记录才写），并记录给定原因。
pub fn mark_paused_with_reason(data: &Path, id: &str, reason: &str) -> bool {
    if let Some(mut rec) = load(data, id) {
        if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            rec.status = TaskStatus::Paused;
            rec.result = super::task_fold::with_note(&rec.result, reason);
            if save(data, &rec).is_ok() {
                append_log(data, id, "paused", None, "", reason);
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod card_goal_max_chars_tests {
    use super::{card_goal_max_chars, split_suggestion, DEFAULT_CARD_GOAL_MAX_CHARS};
    use std::path::PathBuf;

    /// 临时目录造 `llm.json`，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-card-goal-max-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn goal_max_chars_reads_config_and_falls_back() {
        assert_eq!(DEFAULT_CARD_GOAL_MAX_CHARS, 4000);
        let dir = scratch("cards");

        // 缺字段 → 默认 4000；5000 字超线。
        std::fs::write(dir.join("llm.json"), r#"{"url":"http://gw"}"#).expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);
        let goal = "字".repeat(5000);
        assert!(split_suggestion("标题", &goal, 1, 1, 4000).is_some());
        assert!(split_suggestion("标题", &goal, 1, 1, 6000).is_none());

        // 设 6000 → 5000 字不超线。
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":6000}"#)
            .expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 6000);

        // 设 0 → 关闭该条检查，不能反成「任何字数都超」。
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":0}"#).expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 0);
        let long = "字".repeat(9000);
        assert!(split_suggestion("标题", &long, 1, 1, 0).is_none());

        // 格式错、文件缺失 → 回落默认。
        std::fs::write(dir.join("llm.json"), b"{ not json").expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);
        std::fs::remove_file(dir.join("llm.json")).expect("删 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 4000);

        // 换到 rumi.config.json 的 runtime 节：新文件优先，缺这一节再回落 llm.json。
        std::fs::write(
            dir.join("rumi.config.json"),
            r#"{"runtime":{"card_goal_max_chars":7000}}"#,
        )
        .expect("写 rumi.config.json");
        std::fs::write(dir.join("llm.json"), r#"{"card_goal_max_chars":2000}"#)
            .expect("写 llm.json");
        assert_eq!(card_goal_max_chars(&dir), 7000);
        std::fs::write(dir.join("rumi.config.json"), r#"{"notify":{"hooks":[]}}"#)
            .expect("写 rumi.config.json");
        assert_eq!(card_goal_max_chars(&dir), 2000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod requirement_merge_tests {
    use super::{load, merge_requirement, save, RequirementUpdate, TaskRecord, TaskStatus};
    use std::path::PathBuf;

    /// 临时数据目录：只放这一张卡，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-req-merge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn card(dir: &PathBuf, status: TaskStatus) -> TaskRecord {
        let rec = TaskRecord {
            id: "1a24afafa07-e".into(),
            title: "待开始卡追问".into(),
            goal: "原来的目标：只改这一行".into(),
            original_request: "原来的目标：只改这一行".into(),
            status,
            ..Default::default()
        };
        save(dir, &rec).expect("写卡");
        rec
    }

    /// 没运行体的卡追问：要求以 `新增要求（来源 …）` 落进卡正文，原有目标与验收原文不动。
    #[test]
    fn requirement_lands_in_card_body() {
        let dir = scratch("body");
        let before = card(&dir, TaskStatus::Paused);
        let after = merge_requirement(
            &dir,
            &before.id,
            RequirementUpdate {
                source: "mac".into(),
                text: "再补一句：先看 README".into(),
                acceptance: String::new(),
            },
        )
        .expect("并进卡");
        assert!(
            after.goal.contains("新增要求（来源 mac）："),
            "正文缺标记：{}",
            after.goal
        );
        assert!(after.goal.contains("再补一句：先看 README"));
        assert!(after.goal.starts_with(&before.goal), "原有目标被改写了");
        assert_eq!(after.acceptance, before.acceptance);
        let disk = load(&dir, &before.id).expect("读回");
        assert_eq!(disk.goal, after.goal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一句话重复提交只落一次：连发追问不该把正文撑大两遍。
    #[test]
    fn requirement_merge_is_idempotent() {
        let dir = scratch("twice");
        let before = card(&dir, TaskStatus::Paused);
        let update = RequirementUpdate {
            source: "mac".into(),
            text: "同一条".into(),
            acceptance: String::new(),
        };
        let once = merge_requirement(&dir, &before.id, update.clone()).expect("第一次");
        let twice = merge_requirement(&dir, &before.id, update).expect("第二次");
        assert_eq!(once.goal, twice.goal);
        assert_eq!(twice.goal.matches("新增要求（来源 mac）").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod completion_claim_guard_tests {
    use super::{link, save, unsupported_completion, AcceptanceResult, TaskRecord, TaskStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-claim-guard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn verified_task_skips_completion_claim_guard() {
        let dir = scratch("verified");
        let task_id = "1a-claim-verified";
        let job_id = "job-claim-verified";
        let mut rec = TaskRecord {
            id: task_id.into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            acceptance_result: vec![AcceptanceResult {
                text: "甲项".into(),
                result: "pass".into(),
                evidence: "已有证据".into(),
                step: 0,
            }],
            ..Default::default()
        };
        rec.updated_ms = 1;
        save(&dir, &rec).expect("写卡");
        link(&dir, job_id, task_id);
        assert_eq!(
            unsupported_completion(&dir, job_id, "已写入并完成"),
            None,
            "已通过验收的卡不应再被声明回执门禁覆盖"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unverified_task_still_requires_tool_receipt() {
        let dir = scratch("unverified");
        let task_id = "1a-claim-unverified";
        let job_id = "job-claim-unverified";
        let rec = TaskRecord {
            id: task_id.into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        link(&dir, job_id, task_id);
        assert_eq!(
            unsupported_completion(&dir, job_id, "已写入并完成"),
            Some("写入")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod verify_without_steps_tests {
    use super::{apply_acceptance_results, save, TaskRecord, TaskStatus};
    use rumi_core::protocol::{AcceptanceResult, StepStatus, TaskStep};
    use std::path::{Path, PathBuf};

    /// 临时数据目录：只放这一张卡，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-nosteps-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn card(dir: &Path, tag: &str, steps: Vec<TaskStep>) -> TaskRecord {
        let rec = TaskRecord {
            id: format!("1a25nosteps-{tag}"),
            title: "追问后的卡".into(),
            goal: "把这件事做完".into(),
            status: TaskStatus::Paused,
            acceptance: vec!["甲项".into(), "乙项".into()],
            steps,
            ..Default::default()
        };
        save(dir, &rec).expect("写卡");
        rec
    }

    fn result(text: &str, step: u32) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: format!("{text}的证据"),
            step,
        }
    }

    /// 没有步骤的卡：模型给的步骤号落不下来，按任务级验收收下，结论能写、卡能收口。
    #[test]
    fn no_steps_card_accepts_results_and_settles() {
        let dir = scratch("empty");
        let rec = card(&dir, "empty", Vec::new());
        let after =
            apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 3), result("乙项", 0)])
                .expect("无步骤的卡该受理 verify");
        assert_eq!(after.acceptance_result.len(), 2);
        assert!(after.acceptance_result.iter().all(|item| item.step == 0));
        assert_eq!(after.status, TaskStatus::Done);
        assert_eq!(
            super::super::control::effective("failed", "旧执行失败", Some(&after)),
            "done"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn passing_acceptance_does_not_release_gate_while_execution_is_running() {
        let dir = scratch("running-verified");
        let mut rec = card(&dir, "running", Vec::new());
        rec.status = TaskStatus::Running;
        save(&dir, &rec).unwrap();
        let verified =
            apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 0), result("乙项", 0)])
                .unwrap();
        let state = verified.delivery_state();
        assert_eq!(state["acceptance_passed"], true);
        assert_eq!(state["gate_released"], false);
        assert!(state["execution_delivered"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有步骤的卡口径不变：指到不存在的步骤仍被拒，不许拿任务级结论糊过去。
    #[test]
    fn stepped_card_still_rejects_unknown_step() {
        let dir = scratch("stepped");
        let step = TaskStep {
            n: 1,
            title: "第一步".into(),
            status: StepStatus::Done,
            ..TaskStep::default()
        };
        let rec = card(&dir, "stepped", vec![step]);
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 5)])
            .expect_err("步骤号不存在该拒");
        assert_eq!(error, "核对结果关联的步骤不存在");
        let after = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 1)])
            .expect("指到已有步骤该受理");
        assert_eq!(after.acceptance_result.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mismatch_acceptance_reports_input_and_card_acceptance_preview() {
        let dir = scratch("mismatch-preview");
        let mut rec = card(&dir, "mismatch-preview", Vec::new());
        rec.acceptance = vec![
            "甲项原文".into(),
            "乙项原文".into(),
            "丙项原文".into(),
            "丁项原文".into(),
            "戊项原文".into(),
            "己项原文".into(),
        ];
        save(&dir, &rec).unwrap();
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("写错的验收项", 0)])
            .expect_err("验收项文本不一致应拒绝");
        assert!(error.contains("核对结果包含未约定验收项：写错的验收项"));
        assert!(error.contains("该卡验收项原文清单（最多 5 条）："));
        assert!(error.contains("甲项原文"));
        assert!(error.contains("戊项原文"));
        assert!(!error.contains("己项原文"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_acceptance_card_returns_specific_hint() {
        let dir = scratch("zero-acceptance");
        let mut rec = card(&dir, "zero-acceptance", Vec::new());
        rec.acceptance.clear();
        save(&dir, &rec).unwrap();
        let error = apply_acceptance_results(&dir, &rec.id, vec![result("甲项", 0)])
            .expect_err("卡上没有验收项应给出补写提示");
        assert_eq!(
            error,
            "核对结果包含未约定验收项：该卡验收 0 项，先用 rumi_task update 补写"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod verification_repair_loop_tests {
    use super::{load, on_job, save, AcceptanceResult, JobEvent, TaskRecord, TaskStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-verify-repair-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn base_card(id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            title: "验收回环".into(),
            goal: "跑完并回报验收".into(),
            status: TaskStatus::Running,
            acceptance: vec!["甲项".into()],
            ..Default::default()
        }
    }

    fn result(text: &str) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: "证据".into(),
            step: 0,
        }
    }

    #[test]
    fn delivery_keeps_original_output_without_bypassing_other_checks() {
        for (tag, runner, output, extra, expected) in [
            ("mismatch", "copilot", "bye", None, "fail"),
            ("wrong-runner", "rumi", "hi", None, "unverified"),
            ("mixed", "copilot", "hi", Some("检查变更范围"), "unverified"),
        ] {
            let dir = scratch(tag);
            let id = "1a26939c8f4-1079";
            let mut card = base_card(id);
            card.acceptance = vec!["Copilot 执行器回执中包含字符串「hi」".into()];
            card.acceptance.extend(extra.map(str::to_string));
            save(&dir, &card).unwrap();
            let card = on_job(
                &dir,
                &JobEvent {
                    id,
                    runner,
                    phase: "done",
                    kind: "managed_task",
                    result: output,
                    ..JobEvent::default()
                },
            )
            .unwrap();
            assert_eq!(card.status, TaskStatus::Paused, "{tag}");
            assert_eq!(card.acceptance_result[0].result, expected, "{tag}");
            assert_eq!(load(&dir, id).unwrap().delivery_result, output, "{tag}");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn verify_replays_readme_receipt_from_returned_card() {
        let dir = scratch("readme-receipt");
        let id = "1a2697108f6-182";
        let mut card = base_card(id);
        let check = "回执含改动后第 3 行原文与 `git diff -- README.md` 输出";
        let old = "**编排工作台**：Hub 维护权威任务账本，负责派单、验收、记账和判停；实际工作由可插拔执行器完成。Rust 编写，单二进制 + 一个核心库 `rumi-core`。";
        let new = old.replacen("工作台", "工作台（rumi）", 1);
        let patch = format!(
            "diff --git a/README.md b/README.md\nindex 8be852b..64d19c5 100644\n\
             --- a/README.md\n+++ b/README.md\n@@ -1,6 +1,6 @@\n # Rumi\n \n-{old}\n+{new}\n \n ## 为什么叫 Rumi"
        );
        let checks = [
            "README.md 第 3 行现以 `**编排工作台（rumi）**：` 开头，且该行除插入 `（rumi）` 外其余文字与基线完全一致",
            "`git diff -- README.md` 仅显示第 3 行这一处改动，无其他行、其他文件增删",
        ];
        card.acceptance = checks
            .into_iter()
            .chain([check])
            .map(str::to_string)
            .collect();
        let results = vec![
            AcceptanceResult {
                evidence: "与基线逐字比对".into(),
                ..result(checks[0])
            },
            AcceptanceResult {
                evidence: "仅一个 hunk 和一行增删".into(),
                ..result(checks[1])
            },
        ];
        card.acceptance_result = results.clone();
        card.status = TaskStatus::Paused;
        card.delivery_job = id.into();
        super::mark_verification_return(&mut card, id);
        super::seed_acceptance_draft(&mut card);
        for output in [
            format!("**README.md 第 3 行原文**\n\n```text\n{new}\n```"),
            format!("**`git diff -- README.md`**\n\n```diff\n{patch}\n```"),
            format!(
                "{new}\n```diff\n{}\n```",
                patch.replace("@@ -1,6 +1,6 @@", "@@ -2,6 +2,6 @@")
            ),
        ] {
            card.delivery_result = output;
            save(&dir, &card).unwrap();
            assert!(super::apply_acceptance_results(&dir, id, results.clone())
                .unwrap_err()
                .contains("未逐条回报"));
        }
        card.delivery_result = format!(
            "**README.md 第 3 行原文**\n\n```text\n{new}\n```\n\n**`git diff -- README.md`**\n\n```diff\n{patch}\n```"
        );
        save(&dir, &card).unwrap();
        let after = super::apply_acceptance_results(&dir, id, results).unwrap();
        assert_eq!(after.status, TaskStatus::Done);
        assert_eq!(after.acceptance_result[2].text, check);
        assert_eq!(after.acceptance_result[2].result, "pass");
        assert!(after.acceptance_result[2].evidence.contains(&new));
        assert!(after.verification_return().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_delivery_checks_both_literals_without_covering_unrelated_items() {
        let dir = scratch("two-literals");
        let id = "1a25repair-literals";
        let mut card = base_card(id);
        card.acceptance = vec!["回执含 `alpha与beta` 和 「gamma」".into(), "甲项".into()];
        save(&dir, &card).unwrap();
        let card = on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                kind: "managed_task",
                result: "alpha与beta\ngamma",
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(card.status, TaskStatus::Paused);
        assert_eq!(card.acceptance_result[0].result, "pass");
        assert_eq!(
            card.verification_return().unwrap()["checks"],
            serde_json::json!(["甲项"])
        );
        assert!(
            rumi_core::protocol::delivery_check_evidence(&card.acceptance[0], "gamma").is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejected_verification_requires_fresh_evidence_and_fresh_tool_receipt() {
        let dir = scratch("fresh-evidence");
        let id = "1a25repair-fresh";
        let mut card = base_card(id);
        card.acceptance.push("乙项".into());
        let old = AcceptanceResult {
            result: "fail".into(),
            ..result("甲项")
        };
        card.acceptance_result = vec![old, result("乙项")];
        save(&dir, &card).unwrap();
        super::record_tool_event(&dir, id, "写入文件", "sample", "失败", "rumi").unwrap();
        super::record_tool_event(&dir, id, "读取文件", "sample", "完成", "rumi").unwrap();
        assert!(load(&dir, id).unwrap().delivery_state()["artifact_written"].is_null());
        let rejected = on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                kind: "managed_task",
                result: "本轮完成",
                ts: 1,
                ..JobEvent::default()
            },
        )
        .unwrap();
        assert_eq!(rejected.status, TaskStatus::Paused);
        let persisted = load(&dir, id).unwrap();
        assert_eq!(
            persisted.verification_return().unwrap()["checks"],
            serde_json::json!(["甲项"])
        );
        assert_eq!(persisted.delivery_state()["execution_delivered"], id);
        assert_eq!(persisted.delivery_state()["acceptance_passed"], false);
        assert_eq!(persisted.delivery_state()["gate_released"], false);
        let prompt =
            super::super::control::resume_prompt(id, "原目标", "补了新证据再交", Some(&persisted));
        assert!(prompt.contains("甲项") && !prompt.contains("乙项"));
        let fresh = AcceptanceResult {
            evidence: "sample 第二次核对通过".into(),
            ..result("甲项")
        };
        assert!(
            super::apply_acceptance_results(&dir, id, vec![fresh.clone(), result("乙项")])
                .unwrap_err()
                .contains("缺少补验成功")
        );
        super::record_tool_event(&dir, id, "写入文件", "sample", "完成", "rumi").unwrap();
        super::record_tool_event(&dir, id, "读取文件", "sample", "完成", "rumi").unwrap();
        for evidence in ["证据", "甲项。"] {
            let claimed = AcceptanceResult {
                evidence: evidence.into(),
                ..result("甲项")
            };
            assert!(
                super::apply_acceptance_results(&dir, id, vec![claimed, result("乙项")])
                    .unwrap_err()
                    .contains("必须补交新证据")
            );
        }
        let verified =
            super::apply_acceptance_results(&dir, id, vec![fresh, result("乙项")]).unwrap();
        assert_eq!(verified.status, TaskStatus::Done);
        let state = verified.delivery_state();
        assert_eq!(state["artifact_written"]["target"], "sample");
        assert_eq!(state["acceptance_passed"], true);
        assert_eq!(state["gate_released"], true);
        let reopen = super::super::control::resume_prompt(id, "原目标", "", Some(&verified));
        assert!(
            reopen.contains("重开核对引用") && reopen.contains("甲项") && reopen.contains("乙项")
        );
        let request = crate::task_ops::continue_request(&verified, Some("补了新证据再交")).unwrap();
        assert!(request.text.contains("重开核对引用") && request.text.contains("甲项"));
        let failed = AcceptanceResult {
            result: "fail".into(),
            ..result("乙项")
        };
        let returned =
            super::apply_acceptance_results(&dir, id, vec![result("甲项"), failed]).unwrap();
        assert_eq!(returned.status, TaskStatus::Paused);
        assert_eq!(
            returned.verification_return().unwrap()["checks"],
            serde_json::json!(["乙项"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_verify_downgrade_once_per_job() {
        let dir = scratch("dup");
        let id = "1a25repair-dup";
        save(&dir, &base_card(id)).expect("写卡");
        let done = JobEvent {
            id,
            phase: "done",
            result: "本轮完成",
            kind: "managed_task",
            ts: 1,
            ..JobEvent::default()
        };
        let accepted = JobEvent {
            id,
            phase: "accepted",
            result: "本轮完成",
            kind: "managed_task",
            ts: 2,
            ..JobEvent::default()
        };
        on_job(&dir, &done).expect("done 应落卡");
        on_job(&dir, &accepted).expect("accepted 应更新卡");
        let rec = load(&dir, id).expect("读卡");
        assert_eq!(rec.status, TaskStatus::Paused);
        assert!(rec.verification_repair_attempted);
        assert_eq!(rec.verification_repair_failures, 1);
        assert_eq!(rec.verification_repair_job, id);
        assert_eq!(rec.acceptance_result.len(), 1, "首轮失败应补齐验收草稿");
        assert_eq!(rec.acceptance_result[0].result, "unverified");
        let log = std::fs::read_to_string(dir.join("log/task").join(format!("{id}.log")))
            .expect("读日志");
        assert_eq!(log.matches("完成被退回暂停").count(), 1);
        assert!(log.contains("验收缺口(JSON)："));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_keeps_results_in_repair_round() {
        let dir = scratch("escalate");
        let id = "1a25repair-up";
        let mut rec = base_card(id);
        rec.acceptance_result = vec![result("甲项")];
        rec.verification_repair_attempted = true;
        rec.status = TaskStatus::Paused;
        save(&dir, &rec).expect("写卡");

        crate::dispatch_log::control::record(
            &dir,
            id,
            rumi_core::protocol::TaskAction::Start,
            "smc",
            id,
            None,
        )
        .expect("start");
        let after_start = load(&dir, id).expect("读 start 后卡");
        assert_eq!(
            after_start.acceptance_result.len(),
            1,
            "修复轮内不清已有 verify"
        );
        assert!(after_start.verification_repair_attempted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_missing_verify_escalates_to_orchestrator() {
        let dir = scratch("escalate-2");
        let id = "1a25repair-up2";
        let mut rec = base_card(id);
        rec.verification_repair_attempted = true;
        rec.verification_repair_failures = 1;
        rec.status = TaskStatus::Running;
        save(&dir, &rec).expect("写卡");

        super::link(&dir, "job2", id);
        let done = JobEvent {
            id: "job2",
            parent: id,
            phase: "done",
            result: "再次完成",
            kind: "managed_task",
            ts: 3,
            ..JobEvent::default()
        };
        on_job(&dir, &done).expect("二次 done");
        let upgraded = load(&dir, id).expect("读升级后卡");
        assert_eq!(upgraded.status, TaskStatus::Blocked);
        assert!(upgraded.needs_orchestrator);
        assert_eq!(upgraded.verification_repair_failures, 2);
        assert!(
            upgraded.result.contains("needs_orchestrator=true"),
            "卡上要可见熔断标记"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_missing_verify_stays_paused_without_orchestrator() {
        let dir = scratch("pause-first");
        let id = "1a25repair-first";
        save(&dir, &base_card(id)).expect("写卡");
        on_job(
            &dir,
            &JobEvent {
                id,
                phase: "done",
                result: "本轮完成",
                kind: "managed_task",
                ts: 1,
                ..JobEvent::default()
            },
        )
        .expect("首轮 done");
        let rec = load(&dir, id).expect("读卡");
        assert_eq!(rec.status, TaskStatus::Paused);
        assert!(!rec.needs_orchestrator);
        assert_eq!(rec.verification_repair_failures, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod plan_lands_steps_tests {
    use super::{on_plan_update, save, TaskKind, TaskRecord, TaskStatus};
    use rumi_core::protocol::{Todo, TodoStatus};
    use std::path::PathBuf;

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rumi-plan-steps-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    /// 任务的 `ClientMsg::Plan` 一进来，卡上就该有步骤：这条映射以前只有对话转卡那条线在走，
    /// 任务 lane 自己发的计划没人接，卡就一直是 `simple` + `steps=[]`。
    #[test]
    fn plan_update_fills_card_steps() {
        let dir = scratch("fills");
        let rec = TaskRecord {
            id: "1a25plan-1".into(),
            title: "追问后的卡".into(),
            goal: "把这件事做完".into(),
            status: TaskStatus::Running,
            ..Default::default()
        };
        save(&dir, &rec).expect("写卡");
        super::link(&dir, "1a25plan-1", &rec.id);
        let items = vec![
            Todo {
                id: "s1".into(),
                title: "第一步".into(),
                status: TodoStatus::InProgress,
                ..Default::default()
            },
            Todo {
                id: "s2".into(),
                title: "第二步".into(),
                status: TodoStatus::Pending,
                ..Default::default()
            },
        ];
        let after =
            on_plan_update(&dir, "1a25plan-1", "smc", Some(&items), None).expect("计划该写进卡");
        assert_eq!(after.steps.len(), 2);
        assert_eq!(after.steps[0].n, 1);
        assert_eq!(after.steps[0].status, super::StepStatus::Running);
        assert_eq!(after.cursor, 1);
        assert_eq!(after.kind, TaskKind::Planned);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
