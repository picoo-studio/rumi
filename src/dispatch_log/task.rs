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

pub fn priority_from_code(code: i32) -> Option<i32> {
    match code {
        0 => Some(PriorityTier::P0.scheduler_value()),
        1 => Some(PriorityTier::P1.scheduler_value()),
        2 => Some(PriorityTier::P2.scheduler_value()),
        _ => None,
    }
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
    pub relay_path: Vec<String>,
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
    /// Commit sha reported by executor output (RUMI_COMMIT marker).
    pub commit_sha: String,
    /// Files reported with commit sha.
    pub commit_files: Vec<String>,
    /// Commit message/title reported with the commit marker.
    pub commit_message: String,
    /// A missing/malformed verification report gets one repair per execution chain.
    pub verification_repair_attempted: bool,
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

fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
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

pub fn file_manually(
    data: &Path,
    id: &str,
    para: super::filing::Para,
    bucket: &str,
) -> std::io::Result<()> {
    if bucket.len() > 200
        || bucket.chars().any(char::is_control)
        || (para != super::filing::Para::Inbox && bucket.trim().is_empty())
    {
        return Err(std::io::Error::other(
            "bucket 不合法（最长200字节、不能含控制字符，非 inbox 不可为空）",
        ));
    }
    let _lock = snapshot_lock(data, id)?;
    let mut rec = load_disk(data, id).ok_or_else(|| std::io::Error::other("任务不存在"))?;
    rec.filing = Some(super::filing::Filing {
        para,
        bucket: bucket.trim().into(),
        confidence: 100,
        source: super::filing::Source::Manual,
        closed_at: rec.filing.as_ref().map_or_else(
            || {
                if super::filing::terminal(&rec) {
                    rumi_core::protocol::now_ms()
                } else {
                    0
                }
            },
            |f| f.closed_at,
        ),
    });
    save_snapshot(data, rec)
}

pub(crate) fn bind_aide(
    data: &Path,
    id: &str,
    sessions: &[crate::aide::AideSession],
) -> std::io::Result<()> {
    let workflow = aide_workflow(data, id)?;
    let mut records = Vec::new();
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
        for target in [id, owner.as_str()] {
            if !records
                .iter()
                .any(|record: &TaskRecord| record.id == target)
            {
                let mut record = super::cache::fresh_record(data, target)
                    .unwrap_or_else(|| load_disk(data, target))
                    .ok_or_else(|| {
                        std::io::Error::other(format!("AIDE 绑定任务不存在：{target}"))
                    })?;
                crate::aide::task_session::merge(&mut record.aide_sessions, session.clone());
                records.push(record);
            } else if let Some(record) = records.iter_mut().find(|record| record.id == target) {
                crate::aide::task_session::merge(&mut record.aide_sessions, session.clone());
            }
        }
    }
    for record in records {
        let _lock = snapshot_lock(data, &record.id)?;
        save_snapshot(data, record)?;
    }
    Ok(())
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

/// 按卡号补上下文：读卡、补链接与提示、写回，并记一行日志。返回 `(卡号, session_id)`。
///
/// 交接（handoff）只有 job 可拿，先用 `owner` 找到卡号再走这里。
pub(crate) fn attach_session_origin_by_id(
    data: &Path,
    id: &str,
    job_id: &str,
) -> Option<(String, String)> {
    let mut rec = super::cache::fresh_record(data, id).unwrap_or_else(|| load_disk(data, id))?;
    let session = attach_session_origin(&mut rec)?;
    save_snapshot(data, rec).ok()?;
    append_log(
        data,
        id,
        "session_context",
        None,
        job_id,
        &format!("卡面只有结论，挂当前会话 {session}：前因在会话里，只挂链接不搬正文"),
    );
    Some((id.to_string(), session))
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

pub fn merged_ids(data: &Path) -> std::collections::HashSet<String> {
    all(data).into_iter().flat_map(|r| r.merged_from).collect()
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

/// 并卡已下线（保留签名只为旧调用点编译）。
///
/// 理由：「把新要求塞进存量任务」的正确做法是 [`merge_requirement`] / [`seed_requirement`]，
/// 它只动 goal 不动任务身份；而并卡会把两条线的产出搅进同一张卡，`merged_from`
/// 只能查血缘、不能自动拆回，一条命令退不回原状。原实现见本提交的父版本，
/// 旧任务的 `merged_from` 字段与血缘读取（`merge_sources`）均保留。
pub fn merge(
    _data: &Path,
    _who: &str,
    _goal: &str,
    _runner: &str,
    _to: Option<&str>,
    _ids: &[String],
) -> Result<TaskRecord, String> {
    Err("并卡已下线：请用续派新增要求，或另开独立任务".into())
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
        let Some(row) = rows.iter().find(|row| row.id == task.job_id) else {
            continue;
        };
        if matches!(
            row.phase.as_str(),
            "done" | "accepted" | "error" | "failed" | "cleared" | "paused" | "cancelled"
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

pub fn completion_error(rec: &TaskRecord) -> Option<&'static str> {
    if !rec.pending.is_empty() || super::control::pending_confirmation(rec).is_some() {
        return Some("任务仍有待执行内容或待决问题，不能标记完成");
    }
    let checks: Vec<String> = rec
        .acceptance
        .iter()
        .map(|check| normalize_check(check))
        .filter(|check| !check.is_empty())
        .collect();
    if checks.is_empty() {
        return None;
    }
    let results: Vec<(String, &AcceptanceResult)> = rec
        .acceptance_result
        .iter()
        .map(|result| (normalize_check(&result.text), result))
        .collect();
    for check in &checks {
        let mut hits = results.iter().filter(|(text, _)| text == check);
        let Some((_, result)) = hits.next() else {
            return Some("验收依据未逐条回报，不能标记完成");
        };
        if hits.next().is_some() {
            return Some("验收依据重复回报，不能标记完成");
        }
        if result.result != "pass" || result.evidence.trim().is_empty() {
            return Some("验收依据未通过或缺少证据，不能标记完成");
        }
    }
    if results.iter().any(|(text, _)| !checks.contains(text)) {
        return Some("验收回报包含未约定依据，不能标记完成");
    }
    None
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
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Paused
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
    let text = crate::agent::job_loop::progress_text(text);
    if super::step_summary::progress_text(&text).is_empty() {
        return;
    }
    let now = rumi_core::protocol::now_ms();
    let step = append_step_note(&mut rec, &text);
    let event = append_progress_event(&mut rec, job_id, &text, now);
    if step.is_none() && event.is_none() {
        return;
    }
    rec.updated_ms = now;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务进展保存失败 {id}: {error}"));
        return;
    }
    append_log(data, &id, "progress", step.or(event), job_id, &text);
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
                .is_some_and(|(_, suffix)| suffix.ends_with("ms"));
            if !has_ms {
                return None;
            }
            if result.starts_with("完成（") {
                Some(ToolEventResultKind::Success)
            } else if result.starts_with("失败（") {
                Some(ToolEventResultKind::Failed)
            } else {
                None
            }
        }
    }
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
    let joined = owner(data, ev.id)
        .or_else(|| {
            (!ev.parent.is_empty())
                .then(|| owner(data, ev.parent))
                .flatten()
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
        source: TaskSource {
            kind: source_of(ev),
            from: ev.from.to_string(),
            submission_id: ev.submission_id.to_string(),
        },
        scope: ev.scope.to_string(),
        created_ms: ev.ts,
        ..TaskRecord::default()
    });
    bind_aide_session_ids(&mut rec);
    auto_register_external_links(&mut rec, ev);
    if !rec.jobs.iter().any(|j| j == ev.id) {
        rec.jobs.push(ev.id.to_string());
        link(data, ev.id, &id);
    }
    for job in rec.jobs.clone() {
        for event in read_tool_events(data, &job) {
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
                    status: match event.result.as_str() {
                        "过" | "完成" => StepStatus::Done,
                        "失败" => StepStatus::Failed,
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
        if redoing || rec.steps.is_empty() {
            rec.acceptance_result.clear();
            rec.verification_repair_attempted = false;
        }
    }
    let pause_receipt = rec.status == TaskStatus::Paused
        && (rec.pause_req || (ev.phase == "error" && ev.result == rumi_core::protocol::STOPPED));
    // 折写要并上一轮的「已做」，先留一份覆盖前的正文。
    let previous_result = rec.result.clone();
    // 完成校验必须看到本次终态携带的提交回执，不能先落 paused 再被投影锁住。
    if !ev.result.is_empty() && !confirmation_review && !pause_receipt {
        rec.result = ev.result.to_string();
        apply_commit_receipt_from_result(&mut rec, ev.result);
    }
    if matches!(ev.phase, "done" | "accepted") && !confirmation_review && !pause_receipt {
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
            TaskStatus::Paused | TaskStatus::Cancelled
                if rec.status == TaskStatus::Done && completion_error(&rec).is_none() =>
            {
                TaskStatus::Done
            }
            TaskStatus::Done if !rec.pending.is_empty() => TaskStatus::Queued,
            TaskStatus::Done if completion_error(&rec).is_some() => {
                // 降级必须留痕：否则调用方只看到 paused，无法知道是验收没回报。
                if let Some(reason) = completion_error(&rec) {
                    append_log(
                        data,
                        &rec.id,
                        "verify",
                        None,
                        ev.id,
                        &format!("完成被退回暂停：{reason}；请按卡片原文重发 verify"),
                    );
                }
                TaskStatus::Paused
            }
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
    // 每轮收尾多写一次：把本轮做完的折进 result 的「已做」，steps 只留没做的。
    // 写回失败只记日志——本轮终态已经落好，不因折写失败回退或阻塞。
    if !confirmation_review
        && matches!(
            ev.phase,
            "done" | "accepted" | "error" | "failed" | "paused" | "cleared"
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
    append_log(data, &id, &format!("phase:{}", ev.phase), None, ev.id, note);
    Some(rec)
}

/// 任务目标的硬上限：种子每次都追加，不加闸会自己吃光任务线的上下文预算。
pub const GOAL_MAX_BYTES: usize = 16 * super::context::BYTES_PER_KB as usize;

/// 种子正文的归一化口径：只压缩空白，用于「同一条要求被重复塞入」的去重。
fn normalized_requirement(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 建卡尺寸门禁的判据（口径见 R-任务卡单一职责）：只回警告，不拒绝。
pub const CARD_GOAL_MAX_CHARS: usize = 2000;
pub const CARD_ACCEPTANCE_MAX: usize = 5;
pub const CARD_STEPS_MAX: usize = 6;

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
) -> Option<String> {
    let mut hits: Vec<String> = Vec::new();
    let goal_chars = goal.trim().chars().count();
    if goal_chars > CARD_GOAL_MAX_CHARS {
        hits.push(format!("目标 {goal_chars} 字 >{CARD_GOAL_MAX_CHARS}"));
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
    )
}

pub fn merge_requirement(
    data: &Path,
    task_id: &str,
    update: RequirementUpdate,
) -> Result<TaskRecord, String> {
    let mut rec = load(data, task_id).ok_or("续派任务记录不存在")?;
    if rec.deleted || rec.status == TaskStatus::Cancelled {
        return Err("不能续派已删除或停止的任务".into());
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
    rec.verification_repair_attempted = false;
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
    let _ = (data, job_id, items);
    if meta
        .and_then(|meta| meta.acceptance_result.as_ref())
        .is_some()
    {
        return Err("验收结论请用 rumi_task.verify 写入，rumi_plan 只保留待验清单".into());
    }
    Ok(())
}

/// 写入任务的官方验收结论，供完成门禁使用。空列表表示清除已有结论。
pub fn apply_acceptance_results(
    data: &Path,
    task_id: &str,
    results: Vec<rumi_core::protocol::AcceptanceResult>,
) -> Result<TaskRecord, String> {
    rumi_core::protocol::validate_acceptance_results(&results)?;
    let mut rec = load(data, task_id).ok_or("找不到任务记录")?;
    let checks: Vec<String> = rec
        .acceptance
        .iter()
        .map(|check| normalize_check(check))
        .collect();
    for result in &results {
        if !checks.contains(&normalize_check(&result.text)) {
            return Err("核对结果包含未约定验收项".into());
        }
        if result.step != 0 && !rec.steps.iter().any(|step| step.n == result.step) {
            return Err("核对结果关联的步骤不存在".into());
        }
    }
    rec.acceptance_result = results;
    let checks: Vec<String> = rec
        .acceptance
        .iter()
        .map(|check| normalize_check(check))
        .collect();
    rec.acceptance_result
        .retain(|result| checks.contains(&normalize_check(&result.text)));
    let now = rumi_core::protocol::now_ms();
    update_step_checks(&mut rec, now);
    let settled = settle_after_verify(&mut rec);
    rec.updated_ms = now;
    save(data, &rec).map_err(|error| format!("验收结论保存失败：{error}"))?;
    append_log(
        data,
        &rec.id,
        "verify",
        None,
        &rec.id,
        &format!("验收结论 {} 项", rec.acceptance_result.len()),
    );
    if let Some(note) = settled {
        append_log(data, &rec.id, "verify", None, &rec.id, note);
    }
    Ok(rec)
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
mod progress_tests {
    use super::*;

    fn event(n: u32, detail: &str) -> TaskStep {
        TaskStep {
            n,
            title: format!("第 {n} 轮推理 → 执行命令"),
            status: StepStatus::Done,
            agent: "rumi".into(),
            started_ms: 1_700_000_000_000 + u64::from(n),
            ended_ms: 1_700_000_000_000 + u64::from(n),
            summary: detail.into(),
            job_id: "fictional-job".into(),
            ..Default::default()
        }
    }

    #[test]
    fn event_window_spills_old_events_and_keeps_them_readable() {
        let data = crate::test_util::scratch();
        let detail = "x".repeat(400);
        let events: Vec<TaskStep> = (1..=200).map(|n| event(n, &detail)).collect();
        let record = TaskRecord {
            id: "fictional-spill".into(),
            title: "压缩事件窗口".into(),
            events,
            ..Default::default()
        };
        save(&data, &record).unwrap();

        let stored = load(&data, "fictional-spill").unwrap();
        assert!(stored.events_archived > 0, "窗口装满后应把早期事件移走");
        assert_eq!(
            stored.events.len() + stored.events_archived as usize,
            200,
            "只移动不丢弃"
        );
        let bytes = std::fs::metadata(dir(&data).join("fictional-spill.json"))
            .unwrap()
            .len() as usize;
        assert!(bytes < 48 * 1024, "卡片应留在 48KB 以内，实际 {bytes}");

        // 侧车按原顺序接回，事件流与压缩前一致。
        let mut all = archived_events(&data, "fictional-spill");
        all.extend(stored.events.clone());
        let ns: Vec<u32> = all.iter().map(|step| step.n).collect();
        assert_eq!(ns, (1..=200).collect::<Vec<u32>>());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn card_stays_under_limit_with_a_giant_step_summary() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-fat".into(),
            title: "巨长步骤摘要".into(),
            steps: vec![TaskStep {
                n: 1,
                title: "整理进度".into(),
                status: StepStatus::Running,
                summary: "进度行\n".repeat(20_000),
                ..Default::default()
            }],
            events: (1..=80).map(|n| event(n, &"y".repeat(600))).collect(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let size = std::fs::metadata(dir(&data).join("fictional-fat.json"))
            .unwrap()
            .len() as usize;
        assert!(size < 48 * 1024, "卡片应留在 48KB 以内，实际 {size}");
        let stored = load(&data, "fictional-fat").unwrap();
        assert!(stored.steps[0].summary.contains("早期进度见事件"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn small_event_lists_stay_inline() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-inline".into(),
            title: "短卡不溢出".into(),
            events: (1..=5).map(|n| event(n, "完成")).collect(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let stored = load(&data, "fictional-inline").unwrap();
        assert_eq!(stored.events.len(), 5);
        assert_eq!(stored.events_archived, 0);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn first_line_skips_leading_blank_lines() {
        // 文本以空行开头时不该把标题留空。
        assert_eq!(crate::first_line("\n\n  整理结果  \n细节"), "整理结果");
        assert_eq!(crate::first_line("单行标题"), "单行标题");
        assert_eq!(crate::first_line("   \n  \n"), "");
    }

    #[test]
    fn multiline_progress_splits_title_and_summary_in_events() {
        let mut rec = TaskRecord {
            id: "fictional-task".into(),
            runner: "rumi".into(),
            ..Default::default()
        };
        let n = append_progress_event(
            &mut rec,
            "fictional-job",
            "第 2 轮推理 → 检索代码\n先排查配置解析\n再验证超时分支",
            1000,
        );
        assert_eq!(n, Some(1));
        assert_eq!(rec.events.len(), 1);
        assert_eq!(rec.events[0].title, "第 2 轮推理 → 检索代码");
        assert_eq!(rec.events[0].summary, "先排查配置解析\n再验证超时分支");
        // Duplicate note is deduplicated.
        assert_eq!(
            append_progress_event(
                &mut rec,
                "fictional-job",
                "第 2 轮推理 → 检索代码\n先排查配置解析\n再验证超时分支",
                1001,
            ),
            None
        );
        let n2 = append_progress_event(&mut rec, "fictional-job", "第 3 轮推理", 1002);
        assert_eq!(n2, Some(2));
        assert_eq!(rec.events[0].status, StepStatus::Done);
        assert_eq!(rec.events[0].ended_ms, 1002);
        assert_eq!(rec.events[1].status, StepStatus::Running);
    }

    #[test]
    fn apply_acceptance_results_writes_official_conclusions() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-task".into(),
            acceptance: vec!["构建通过".into()],
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let written = apply_acceptance_results(
            &data,
            "fictional-task",
            vec![rumi_core::protocol::AcceptanceResult {
                text: "构建通过".into(),
                result: "pass".into(),
                evidence: "cargo check --bins 通过".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        assert_eq!(written.acceptance_result.len(), 1);
        assert_eq!(written.acceptance_result[0].result, "pass");
        assert!(completion_error(&written).is_none());
        let rejected = apply_acceptance_results(
            &data,
            "fictional-task",
            vec![rumi_core::protocol::AcceptanceResult {
                text: "未约定项".into(),
                result: "pass".into(),
                evidence: "fictional evidence".into(),
                ..Default::default()
            }],
        )
        .unwrap_err();
        assert!(rejected.contains("未约定验收项"), "{rejected}");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn seed_keeps_acceptance_results_and_marks_stale() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-seed".into(),
            goal: "把构建修好".into(),
            original_request: "把构建修好".into(),
            acceptance: vec!["构建通过".into()],
            acceptance_result: vec![AcceptanceResult {
                text: "构建通过".into(),
                result: "pass".into(),
                evidence: "cargo check 通过".into(),
                ..Default::default()
            }],
            status: TaskStatus::Done,
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let seeded = seed_requirement(
            &data,
            "fictional-seed",
            RequirementUpdate {
                source: "plan fictional-job".into(),
                text: "顺便把告警也清掉".into(),
                acceptance: String::new(),
            },
        )
        .unwrap();
        // 结论留着可核对，只标 stale；Done 退回 Planned 等续跑。
        assert_eq!(seeded.acceptance_result.len(), 1);
        assert!(seeded.acceptance_stale);
        assert_eq!(seeded.status, TaskStatus::Planned);
        assert!(seeded.goal.contains("把告警也清掉"));
        // 同一条要求再塞一次不重复追加。
        let again = seed_requirement(
            &data,
            "fictional-seed",
            RequirementUpdate {
                source: "plan another-job".into(),
                text: "顺便把告警也清掉".into(),
                acceptance: String::new(),
            },
        )
        .unwrap();
        assert_eq!(again.goal, seeded.goal);
        assert_eq!(again.requirement_updates.len(), 1);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn seed_refuses_blocked_task_but_resume_path_still_works() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-blocked".into(),
            goal: "等回答".into(),
            original_request: "等回答".into(),
            status: TaskStatus::Blocked,
            ..Default::default()
        };
        save(&data, &record).unwrap();
        let update = RequirementUpdate {
            source: "plan fictional-job".into(),
            text: "另外再做点别的".into(),
            acceptance: String::new(),
        };
        assert!(seed_requirement(&data, "fictional-blocked", update.clone()).is_err());
        // resume 直接续跑不走 seed 门禁，否则阻塞/失败的任务就没法续。
        assert!(merge_requirement(&data, "fictional-blocked", update).is_ok());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn step_overlap_separates_same_work_from_different_work() {
        let plan = vec!["改 landing 页首屏".to_string(), "补 mock 数据".to_string()];
        let same: Vec<TaskStep> = ["改 landing 页首屏", "补 mock 数据"]
            .iter()
            .enumerate()
            .map(|(index, title)| TaskStep {
                n: index as u32 + 1,
                title: title.to_string(),
                ..Default::default()
            })
            .collect();
        let other: Vec<TaskStep> = ["归档旧词条", "对齐 mac 笔记"]
            .iter()
            .enumerate()
            .map(|(index, title)| TaskStep {
                n: index as u32 + 1,
                title: title.to_string(),
                ..Default::default()
            })
            .collect();
        assert!(step_overlap(&plan, &same) >= STEP_OVERLAP_THRESHOLD);
        assert!(step_overlap(&plan, &other) < STEP_OVERLAP_THRESHOLD);
    }

    #[test]
    fn acceptance_matching_normalizes_punctuation_and_spaces() {
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-task".into(),
            acceptance: vec!["构建通过，无告警".into()],
            ..Default::default()
        };
        save(&data, &record).unwrap();
        // 换半角逗号、掉尾部标点、多一个全角空格，都应认作同一验收项。
        let written = apply_acceptance_results(
            &data,
            "fictional-task",
            vec![rumi_core::protocol::AcceptanceResult {
                text: " 构建通过,无告警　。".into(),
                result: "pass".into(),
                evidence: "虚构证据".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        assert_eq!(written.acceptance_result.len(), 1);
        assert!(
            completion_error(&written).is_none(),
            "{:?}",
            completion_error(&written)
        );
        // 语义不同仍要拒。
        let rejected = apply_acceptance_results(
            &data,
            "fictional-task",
            vec![rumi_core::protocol::AcceptanceResult {
                text: "构建通过有告警".into(),
                result: "pass".into(),
                evidence: "虚构证据".into(),
                ..Default::default()
            }],
        )
        .unwrap_err();
        assert!(rejected.contains("未约定验收项"), "{rejected}");
        std::fs::remove_dir_all(data).unwrap();
    }

    fn paused_task_with_done_steps(acceptance: Vec<&str>) -> TaskRecord {
        TaskRecord {
            id: "fictional-task".into(),
            status: TaskStatus::Paused,
            acceptance: acceptance.into_iter().map(str::to_string).collect(),
            steps: vec![
                TaskStep {
                    n: 1,
                    title: "第一步".into(),
                    status: StepStatus::Done,
                    ..Default::default()
                },
                TaskStep {
                    n: 2,
                    title: "第二步".into(),
                    status: StepStatus::Done,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn passed(text: &str) -> rumi_core::protocol::AcceptanceResult {
        rumi_core::protocol::AcceptanceResult {
            text: text.into(),
            result: "pass".into(),
            evidence: "虚构证据".into(),
            ..Default::default()
        }
    }

    /// 验收一过就结案：暂停卡（job 已结束、结论是事后补的）不再需要人手续跑。
    #[test]
    fn verify_closes_paused_task_once_acceptance_passes() {
        let data = crate::test_util::scratch();
        save(&data, &paused_task_with_done_steps(vec!["构建通过"])).unwrap();
        let settled =
            apply_acceptance_results(&data, "fictional-task", vec![passed("构建通过")]).unwrap();
        assert_eq!(settled.status, TaskStatus::Done);
        assert_eq!(
            load(&data, "fictional-task").unwrap().status,
            TaskStatus::Done
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 还有没跑完的步骤就不结案，仍等 job 终态。
    #[test]
    fn verify_keeps_paused_task_when_a_step_is_unfinished() {
        let data = crate::test_util::scratch();
        let mut record = paused_task_with_done_steps(vec!["构建通过"]);
        // 验收结论只点最后一步，前面的中间步没人做，仍不能结案。
        record.steps[0].status = StepStatus::Pending;
        save(&data, &record).unwrap();
        let kept =
            apply_acceptance_results(&data, "fictional-task", vec![passed("构建通过")]).unwrap();
        assert_eq!(kept.status, TaskStatus::Paused);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 一轮收尾：做完的步骤折进 result 的「已做」，steps 只留没做的；同一事件重复落两次不出重复行。
    #[test]
    fn round_end_folds_done_steps_into_done_list() {
        let data = crate::test_util::scratch();
        let rec = TaskRecord {
            id: "fictional-round".into(),
            title: "长任务卡".into(),
            status: TaskStatus::Running,
            kind: TaskKind::Planned,
            runner: "rumi".into(),
            goal: "做点事".into(),
            steps: vec![
                TaskStep {
                    n: 1,
                    title: "改折写模块".into(),
                    status: StepStatus::Done,
                    summary: "src/dispatch_log/task_fold.rs".into(),
                    ..Default::default()
                },
                TaskStep {
                    n: 2,
                    title: "补测试".into(),
                    status: StepStatus::Pending,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        save(&data, &rec).unwrap();
        let ev = JobEvent {
            id: "fictional-round",
            parent: "",
            from: "fictional-user",
            runner: "rumi",
            execution_device: "",
            phase: "done",
            text: "做点事",
            result: "这一轮把折写骨架写完了",
            kind: "task",
            review: false,
            scope: "",
            submission_id: "",
            ts: 9,
        };
        assert!(on_job(&data, &ev).is_some());
        let folded = load(&data, "fictional-round").unwrap();
        assert_eq!(folded.status, TaskStatus::Done, "折写不改本轮终态");
        assert!(
            folded
                .result
                .contains(crate::dispatch_log::task_fold::DONE_HEADING),
            "{}",
            folded.result
        );
        assert!(
            folded
                .result
                .contains("改折写模块：src/dispatch_log/task_fold.rs"),
            "{}",
            folded.result
        );
        assert_eq!(folded.steps.len(), 1, "做完的步骤移出 steps");
        assert_eq!(folded.steps[0].title, "补测试");
        // 同一事实重复写回：正文逐字不变。
        let once = folded.result.clone();
        assert!(on_job(&data, &ev).is_some());
        let again = load(&data, "fictional-round").unwrap();
        assert_eq!(again.result, once);
        assert_eq!(again.steps.len(), 1);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 任务卡不再自动注册指向 job 的「LLM 续看」外链：列表行只渲染首条外链，
    /// 这条总排第一会挤掉 AIDE 会话 / PR。
    #[test]
    fn auto_links_do_not_register_llm_jump() {
        let mut rec = TaskRecord::default();
        let ev = JobEvent {
            id: "fictional-job",
            parent: "",
            from: "fictional-user",
            runner: "fictional-runner",
            execution_device: "",
            phase: "running",
            text: "做点事",
            result: "",
            kind: "task",
            review: false,
            scope: "",
            submission_id: "",
            ts: 1,
        };
        auto_register_external_links(&mut rec, &ev);
        assert!(
            rec.external_links
                .iter()
                .all(|link| link.kind != "llm" && !link.open.starts_with("rumi task show")),
            "{:?}",
            rec.external_links
        );
    }

    /// 没有验收清单的卡片不自动结案：否则「步骤点完」就等于完成。
    #[test]
    fn verify_does_not_close_task_without_acceptance_items() {
        let data = crate::test_util::scratch();
        save(&data, &paused_task_with_done_steps(vec![])).unwrap();
        let kept = apply_acceptance_results(&data, "fictional-task", vec![]).unwrap();
        assert_eq!(kept.status, TaskStatus::Paused);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 「只有一句靠对话解释的结论」才补上下文：短、含指代词、没写背景，缺一条都不补。
    #[test]
    fn context_driven_goal_needs_short_pronoun_without_background() {
        assert!(context_driven_goal("这个先记问题，暂时不处理"));
        assert!(context_driven_goal("按刚才说的改"));
        // 单句但信息充实：写清了做什么，不挂链接
        assert!(!context_driven_goal("改派时按会话链接补上下文"));
        // 写了背景就是自述前因
        assert!(!context_driven_goal(
            "这个先记问题\n背景：对话里已经排除了打包对话正文"
        ));
        // 单段但超出字数：自己交代了范围与验收
        assert!(!context_driven_goal(
            "把卡面正文的判据改成「单段、含指代词、没有自述段落」三条同时成立，改完跑 cargo test --lib 全绿"
        ));
        assert!(!context_driven_goal("   "));
    }

    /// 上下文驱动的卡：挂上卡里当前会话，卡面只多一句提示，不搬对话原文。
    #[test]
    fn attach_session_origin_links_latest_session_and_hints_once() {
        let mut rec = TaskRecord {
            id: "fictional-context".into(),
            goal: "这个先记问题，暂时不处理".into(),
            aide_sessions: vec![
                crate::aide::AideSession {
                    session_id: "SES-old".into(),
                    ..Default::default()
                },
                crate::aide::AideSession {
                    session_id: "SES-now".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(attach_session_origin(&mut rec).as_deref(), Some("SES-now"));
        // 卡面只多这一句，原句一字不改
        assert_eq!(
            rec.goal,
            format!("这个先记问题，暂时不处理\n\n{SESSION_ORIGIN_NOTE}")
        );
        assert_eq!(rec.external_links.len(), 1);
        let link = &rec.external_links[0];
        assert_eq!(link.kind, "aide");
        assert_eq!(link.r#ref, "SES-now");
        // 重复改派不重复挂链接、不重复写提示
        assert_eq!(attach_session_origin(&mut rec), None);
        assert_eq!(rec.external_links.len(), 1);
        assert_eq!(rec.goal.matches(SESSION_ORIGIN_NOTE).count(), 1);
    }

    /// 正文信息充实的卡、或卡上没有会话：都不附加链接，卡面原样不动。
    #[test]
    fn attach_session_origin_skips_rich_card_and_card_without_session() {
        let rich_goal = "把待答记录的判定收进 pending_question.rs，补测试后跑 cargo test --lib";
        let mut rich = TaskRecord {
            id: "fictional-rich".into(),
            goal: rich_goal.into(),
            aide_sessions: vec![crate::aide::AideSession {
                session_id: "SES-now".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(attach_session_origin(&mut rich), None);
        assert!(rich.external_links.is_empty());
        assert_eq!(rich.goal, rich_goal);

        let mut sessionless = TaskRecord {
            id: "fictional-no-session".into(),
            goal: "这个先记问题".into(),
            ..Default::default()
        };
        assert_eq!(attach_session_origin(&mut sessionless), None);
        assert!(sessionless.external_links.is_empty());
        assert_eq!(sessionless.goal, "这个先记问题");
    }

    /// 交接只有 job 可拿：按卡号补上下文同样只写链接、一句提示与一行日志。
    #[test]
    fn attach_session_origin_by_id_writes_link_hint_and_log() {
        let data = crate::test_util::scratch();
        save(
            &data,
            &TaskRecord {
                id: "fictional-by-id".into(),
                goal: "按刚才说的改".into(),
                aide_sessions: vec![crate::aide::AideSession {
                    session_id: "SES-by-id".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            attach_session_origin_by_id(&data, "fictional-by-id", "fictional-job"),
            Some(("fictional-by-id".to_string(), "SES-by-id".to_string()))
        );
        let rec = load(&data, "fictional-by-id").unwrap();
        assert_eq!(rec.goal, format!("按刚才说的改\n\n{SESSION_ORIGIN_NOTE}"));
        assert!(rec
            .external_links
            .iter()
            .any(|link| link.kind == "aide" && link.r#ref == "SES-by-id"));
        assert!(read_log(&data, "fictional-by-id")
            .iter()
            .any(|line| line["event"] == "session_context"));
        // 卡不存在：什么都不写，也不报错
        assert_eq!(
            attach_session_origin_by_id(&data, "fictional-missing", "fictional-job"),
            None
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 执行中的卡片由 job 终态收口，verify 不抢跑，免得被后面的 queued 改回去。
    /// 笔记改名后，任务卡上指向旧名的 note 链接跟着改名，不留死链。
    #[test]
    fn rename_rewrites_note_links_on_tasks() {
        let data = crate::test_util::scratch();
        let mut rec = TaskRecord {
            id: "fictional-links".into(),
            status: TaskStatus::Paused,
            ..Default::default()
        };
        for (kind, reference, label) in [
            ("note", "P-old", "note:P-old"),
            ("note", "P-other", "其他笔记"),
            ("aide", "P-old", "会话"),
        ] {
            rec.external_links
                .push(rumi_core::protocol::TaskExternalLink {
                    kind: kind.into(),
                    r#ref: reference.into(),
                    label: label.into(),
                    open: String::new(),
                });
        }
        save(&data, &rec).unwrap();
        assert_eq!(rewrite_note_links(&data, "P-old", "P-new"), 1);
        let saved = load(&data, "fictional-links").unwrap();
        assert_eq!(saved.external_links[0].r#ref, "P-new");
        assert_eq!(saved.external_links[0].label, "note:P-new");
        assert_eq!(saved.external_links[1].r#ref, "P-other");
        assert_eq!(saved.external_links[2].r#ref, "P-old");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 没有旧名链接时一张卡都不动，避免改名顺手重写所有任务。
    #[test]
    fn rename_leaves_tasks_without_matching_links_alone() {
        let data = crate::test_util::scratch();
        let rec = TaskRecord {
            id: "fictional-clean".into(),
            status: TaskStatus::Paused,
            ..Default::default()
        };
        save(&data, &rec).unwrap();
        assert_eq!(rewrite_note_links(&data, "P-gone", "P-new"), 0);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn verify_does_not_close_running_task() {
        let data = crate::test_util::scratch();
        let mut record = paused_task_with_done_steps(vec!["构建通过"]);
        record.status = TaskStatus::Running;
        save(&data, &record).unwrap();
        let kept =
            apply_acceptance_results(&data, "fictional-task", vec![passed("构建通过")]).unwrap();
        assert_eq!(kept.status, TaskStatus::Running);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn zero_step_card_keeps_progress_track_in_events() {
        // 对话委托卡没有 plan，steps 永远是空的。
        // 轨迹不是丢了：每轮进展落进 rec.events，投影层（task_ops::display_steps 与
        // 任务快照 task.steps）在 steps 为空时改用 events，所以详情页与 rumi_task.show
        // 都看得到这条执行轨迹。这条用例钉住这个兜底，别再当成「没步」。
        let data = crate::test_util::scratch();
        let record = TaskRecord {
            id: "fictional-delegated".into(),
            title: "虚构委托卡".into(),
            status: TaskStatus::Running,
            runner: "rumi".into(),
            ..Default::default()
        };
        save(&data, &record).unwrap();
        std::fs::create_dir_all(dir(&data).join("job")).unwrap();
        std::fs::write(
            dir(&data).join("job").join("fictional-job"),
            "fictional-delegated",
        )
        .unwrap();

        on_progress(&data, "fictional-job", "第 1 轮推理 → 读文件\n看到甲乙两处");
        on_progress(&data, "fictional-job", "第 2 轮推理 → 改代码\n改了丙");

        let rec = load(&data, "fictional-delegated").unwrap();
        assert!(rec.steps.is_empty(), "steps={}", rec.steps.len());
        assert_eq!(rec.events.len(), 2);
        assert_eq!(rec.events[0].title, "第 1 轮推理 → 读文件");
        assert_eq!(rec.events[0].summary, "看到甲乙两处");
        assert_eq!(rec.events[1].status, StepStatus::Running);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn completion_gate_uses_same_normalized_matching() {
        let mut rec = TaskRecord {
            id: "fictional-task".into(),
            acceptance: vec!["测试全绿".into()],
            acceptance_result: vec![rumi_core::protocol::AcceptanceResult {
                text: "测试全绿。".into(),
                result: "pass".into(),
                evidence: "cargo test 通过".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(completion_error(&rec).is_none());
        // 非通过结论仍然拦。
        rec.acceptance_result[0].result = "fail".into();
        assert_eq!(
            completion_error(&rec),
            Some("验收依据未通过或缺少证据，不能标记完成")
        );
        // 缺证据也拦。
        rec.acceptance_result[0].result = "pass".into();
        rec.acceptance_result[0].evidence = "  ".into();
        assert_eq!(
            completion_error(&rec),
            Some("验收依据未通过或缺少证据，不能标记完成")
        );
    }
}

#[cfg(test)]
mod recently_deleted_tests {
    use super::*;

    fn record(id: &str, deleted: bool, updated_ms: u64) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            title: format!("card-{id}"),
            goal: format!("goal-{id}"),
            status: TaskStatus::Paused,
            updated_ms,
            created_ms: 1,
            deleted,
            ..Default::default()
        }
    }

    #[test]
    fn view_deleted_lists_only_deleted_cards_newest_first() {
        let data = crate::test_util::scratch();
        for card in [
            record("a", true, 10),
            record("b", false, 30),
            record("c", true, 20),
        ] {
            save(&data, &card).unwrap();
        }
        let tasks = view_deleted(&data, "", 20);
        let ids: Vec<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
        assert_eq!(ids, ["c", "a"], "只列软删卡，新的在前");
        // 与 view 同一口径：没有续派要求时标题取 goal。
        assert_eq!(tasks[0].title, "goal-c");
        assert_eq!(tasks[0].status, "paused");
        // 一屏上限生效：翻回最近几张就够。
        assert_eq!(view_deleted(&data, "", 1).len(), 1);
        // 按提出人过滤时，别人删的卡不下发。
        assert!(view_deleted(&data, "alice", 20).is_empty());
    }

    /// 变更动作的查找视图：默认 view 看不见软删卡，view_with_deleted 能看见且带原状态。
    #[test]
    fn view_with_deleted_adds_soft_deleted_cards_with_original_status() {
        let data = crate::test_util::scratch();
        for card in [record("alive", false, 10), record("gone", true, 20)] {
            save(&data, &card).unwrap();
        }
        let ids = |tasks: Vec<rumi_core::protocol::Task>| {
            tasks.into_iter().map(|task| task.id).collect::<Vec<_>>()
        };
        // 不传 job 行时默认视图本来就是空的，这里只验补进来的那批。
        assert_eq!(ids(view(&data, &[], "")), Vec::<String>::new());
        let found = view_with_deleted(&data, &[], "");
        assert_eq!(ids(found.clone()), ["gone".to_string()]);
        assert_eq!(found[0].status, "paused", "状态取记录原值");
        // 软删卡的 source.from 常为空串：按人过滤也不能把它滤掉，否则永远改不动。
        assert_eq!(
            ids(view_with_deleted(&data, &[], "alice")),
            ["gone".to_string()]
        );
    }
}

#[cfg(test)]
mod auto_archive_tests {
    use super::*;

    fn step(n: u32, status: StepStatus) -> TaskStep {
        TaskStep {
            n,
            title: format!("虚构步骤 {n}"),
            status,
            ..Default::default()
        }
    }

    fn verdict(text: &str, result: &str) -> AcceptanceResult {
        AcceptanceResult {
            text: text.into(),
            result: result.into(),
            evidence: "虚构证据".into(),
            ..Default::default()
        }
    }

    fn card(id: &str, status: TaskStatus) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            title: format!("虚构任务 {id}"),
            goal: format!("虚构目标 {id}"),
            status,
            ..Default::default()
        }
    }

    fn open_ids(data: &Path) -> Vec<String> {
        list_open(data).into_iter().map(|rec| rec.id).collect()
    }

    /// done + 步骤全完成 + 无验收：保存即收口，list_open 不含、按 id 仍可取。
    #[test]
    fn finished_card_without_work_is_archived() {
        let data = crate::test_util::scratch();
        let mut finished = card("fictional-finished", TaskStatus::Done);
        finished.steps = vec![
            step(1, StepStatus::Done),
            step(2, StepStatus::Skipped),
            step(3, StepStatus::Done),
        ];
        save(&data, &finished).unwrap();
        let saved = load(&data, "fictional-finished").unwrap();
        assert_eq!(saved.archived, AUTO_ARCHIVED);
        assert!(saved.auto_archived());
        assert!(!saved.archive_moved());
        assert!(!open_ids(&data).contains(&"fictional-finished".to_string()));
        // 归档只改显示口径：按 id 仍取得到。
        assert_eq!(
            load(&data, "fictional-finished").unwrap().status,
            TaskStatus::Done
        );

        // 没有步骤的完成卡同样收口。
        save(&data, &card("fictional-empty-steps", TaskStatus::Done)).unwrap();
        assert_eq!(
            load(&data, "fictional-empty-steps").unwrap().archived,
            AUTO_ARCHIVED
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 还有没跑完的步骤：不收口。
    #[test]
    fn card_with_unfinished_step_is_not_archived() {
        let data = crate::test_util::scratch();
        for (id, status) in [
            ("fictional-pending", StepStatus::Pending),
            ("fictional-running", StepStatus::Running),
            ("fictional-failed-step", StepStatus::Failed),
        ] {
            let mut record = card(id, TaskStatus::Done);
            record.steps = vec![step(1, StepStatus::Done), step(2, status)];
            save(&data, &record).unwrap();
            let saved = load(&data, id).unwrap();
            assert!(saved.archived.is_empty(), "{id} 不该收口：{saved:?}");
            assert!(open_ids(&data).is_empty());
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 有验收但没全过（未验证 / 未通过 / 缺结论）：不收口；全过才收口。
    #[test]
    fn card_with_unpassed_acceptance_is_not_archived() {
        let data = crate::test_util::scratch();
        for (id, results) in [
            (
                "fictional-unverified",
                vec![verdict("构建通过", "unverified")],
            ),
            ("fictional-failed-check", vec![verdict("构建通过", "fail")]),
            ("fictional-missing-check", vec![]),
        ] {
            let mut record = card(id, TaskStatus::Done);
            record.acceptance = vec!["构建通过".into()];
            record.acceptance_result = results;
            save(&data, &record).unwrap();
            assert!(
                load(&data, id).unwrap().archived.is_empty(),
                "{id} 不该收口"
            );
        }
        let mut passed = card("fictional-accepted", TaskStatus::Done);
        passed.acceptance = vec!["构建通过".into(), "测试通过".into()];
        passed.acceptance_result = vec![verdict("构建通过", "pass"), verdict("测试通过", "pass")];
        save(&data, &passed).unwrap();
        assert_eq!(
            load(&data, "fictional-accepted").unwrap().archived,
            AUTO_ARCHIVED
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 边界：取消的卡收口（不再做，也没有验收结论会产生）；失败、阻塞的仍要人看。
    #[test]
    fn cancelled_cards_are_archived_but_failed_and_blocked_are_not() {
        let data = crate::test_util::scratch();
        for (id, status) in [
            ("fictional-failed", TaskStatus::Failed),
            ("fictional-blocked", TaskStatus::Blocked),
            ("fictional-paused", TaskStatus::Paused),
        ] {
            save(&data, &card(id, status)).unwrap();
            assert!(
                load(&data, id).unwrap().archived.is_empty(),
                "{id} 不该收口"
            );
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 取消的卡不看步骤与验收：剩下的步骤永远不会做，没验收完的事项也不会有结论。
    #[test]
    fn cancelled_card_is_archived_even_with_unfinished_steps_and_open_gates() {
        let data = crate::test_util::scratch();
        let mut cancelled = card("fictional-cancelled", TaskStatus::Cancelled);
        cancelled.steps = vec![step(1, StepStatus::Done), step(2, StepStatus::Pending)];
        cancelled.acceptance = vec!["构建通过".into()];
        save(&data, &cancelled).unwrap();
        let saved = load(&data, "fictional-cancelled").unwrap();
        assert_eq!(saved.archived, AUTO_CANCELLED);
        assert!(saved.auto_archived());
        // 只改显示口径：记录仍在原处，按 id 照样取得到，状态仍是已取消。
        assert!(!saved.archive_moved());
        assert_eq!(saved.status, TaskStatus::Cancelled);
        assert!(!open_ids(&data).contains(&"fictional-cancelled".to_string()));
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 收口后被续跑（状态退回排队）就撤标记，卡重新出现在 list_open。
    #[test]
    fn resumed_card_leaves_auto_archive() {
        let data = crate::test_util::scratch();
        let done = card("fictional-reopen", TaskStatus::Done);
        save(&data, &done).unwrap();
        assert!(load(&data, "fictional-reopen").unwrap().auto_archived());
        let mut reopened = load(&data, "fictional-reopen").unwrap();
        reopened.status = TaskStatus::Queued;
        reopened.acceptance_result.clear();
        save(&data, &reopened).unwrap();
        let saved = load(&data, "fictional-reopen").unwrap();
        assert!(saved.archived.is_empty());
        assert_eq!(open_ids(&data), vec!["fictional-reopen".to_string()]);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 真归档（指向归档目录）不被保存路径改写。
    #[test]
    fn archive_moved_path_is_left_alone() {
        let data = crate::test_util::scratch();
        let mut done = card("fictional-moved", TaskStatus::Done);
        done.archived = "log/archive/2026-12-01/fictional-moved".into();
        save(&data, &done).unwrap();
        let saved = load(&data, "fictional-moved").unwrap();
        assert!(saved.archive_moved());
        assert!(!saved.auto_archived());
        assert_eq!(saved.archived, "log/archive/2026-12-01/fictional-moved");
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[cfg(test)]
mod card_size_tests {
    use super::*;

    fn card(id: &str, goal: &str, acceptance: Vec<String>) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            goal: goal.into(),
            original_request: goal.into(),
            acceptance,
            status: TaskStatus::Queued,
            ..Default::default()
        }
    }

    /// 目标超 2000 字：回一行「建议拆」，卡照旧落盘。
    #[test]
    fn oversized_goal_warns_but_keeps_the_card() {
        let data = crate::test_util::scratch();
        let goal = "补".repeat(2500);
        save(
            &data,
            &card("fictional-big", &goal, vec!["构建通过".into()]),
        )
        .unwrap();
        let warning = create_split_warning(&data, "fictional-big").expect("超长目标要回提醒");
        assert!(warning.starts_with("建议拆："), "{warning}");
        assert!(warning.contains("目标 2500 字"), "{warning}");
        assert!(load(&data, "fictional-big").is_some(), "只提醒不拒绝");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 验收 0 项：提示补门禁，不拦建卡。
    #[test]
    fn empty_acceptance_asks_for_a_gate() {
        let data = crate::test_util::scratch();
        save(&data, &card("fictional-open", "改首屏", Vec::new())).unwrap();
        let warning = create_split_warning(&data, "fictional-open").expect("验收 0 项要回提醒");
        assert!(warning.contains("验收 0 项，请补门禁"), "{warning}");
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 标题里两个并列动宾、步骤超 6：各自点名，合格的卡一句不啰嗦。
    #[test]
    fn parallel_titles_and_long_steps_are_named() {
        let warning = split_suggestion("改首屏并补数据", "改首屏并补数据", 2, 3)
            .expect("两个并列动宾要回提醒");
        assert!(warning.contains("标题含 2 个并列动宾"), "{warning}");
        let warning = split_suggestion("补测试", "补测试", 6, 7).expect("验收和步骤都超了");
        assert!(warning.contains("验收 6 项 >5"), "{warning}");
        assert!(warning.contains("步骤 7 项 >6"), "{warning}");
        assert!(split_suggestion("补测试", "补测试", 3, 4).is_none());
    }

    #[test]
    fn merge_requirement_still_appends_before_the_cap() {
        let data = crate::test_util::scratch();
        save(&data, &card("fictional-merge", "整理星砂档案", Vec::new())).unwrap();
        let merged = merge_requirement(
            &data,
            "fictional-merge",
            RequirementUpdate {
                source: "fiction-1".into(),
                text: "顺手补一份目录".into(),
                acceptance: String::new(),
            },
        )
        .unwrap();
        assert_eq!(merged.requirement_updates.len(), 1);
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 途中补充只追加需求更新：goal 不动（不反复膨胀），重复文本不重记，旧验收结论标 stale。
    #[test]
    fn record_requirement_keeps_goal_and_dedups() {
        let data = crate::test_util::scratch();
        let mut rec = card("fictional-followup", "整理星砂档案", Vec::new());
        rec.acceptance_result = vec![AcceptanceResult {
            text: "目录附在末尾".into(),
            result: "pass".into(),
            evidence: "已附".into(),
            step: 0,
        }];
        save(&data, &rec).unwrap();
        let update = RequirementUpdate {
            source: "fiction-1".into(),
            text: "线索：入口在 improve.rs".into(),
            acceptance: String::new(),
        };
        let first = record_requirement(&data, "fictional-followup", update.clone()).unwrap();
        assert_eq!(first.goal, "整理星砂档案", "补充不改目标");
        assert_eq!(first.requirement_updates.len(), 1);
        assert!(first.acceptance_stale, "旧结论要标 stale");
        let again = record_requirement(&data, "fictional-followup", update).unwrap();
        assert_eq!(again.requirement_updates.len(), 1, "重复补充不重记");
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;

    fn job(id: &str, phase: &str) -> super::super::JobRecord {
        super::super::JobRecord {
            submission_id: "fiction-sub".into(),
            id: id.into(),
            from: "alice".into(),
            runner: "mac".into(),
            phase: phase.into(),
            snippet: String::new(),
            task: "刷新循环用错 id 键".into(),
            result: String::new(),
            created_ms: 1,
            updated_ms: 2,
            parent: String::new(),
            kind: "task".into(),
            scope: "room".into(),
        }
    }

    fn card(id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            title: "刷新循环用错 id 键".into(),
            goal: "改读模型".into(),
            status: TaskStatus::Paused,
            created_ms: 1,
            updated_ms: 2,
            ..Default::default()
        }
    }

    /// 外部进程落终态：直接改盘（原子写），不经过本进程的 `cache::saved`。
    fn finish_on_disk(data: &Path, rec: &TaskRecord) {
        let mut cancelled = rec.clone();
        cancelled.status = TaskStatus::Cancelled;
        cancelled.result = "已停止".into();
        let path = dir(data).join(format!("{}.json", rec.id));
        let tmp = dir(data).join(format!("{}.json.tmp", rec.id));
        std::fs::write(&tmp, serde_json::to_vec_pretty(&cancelled).unwrap()).unwrap();
        std::fs::rename(tmp, path).unwrap();
    }

    /// 盘上落终态后，同进程的 show 立刻读到新状态：`projected` 不再吃内存里的旧记录。
    #[test]
    fn external_terminal_write_reaches_show_projection() {
        let data = crate::test_util::scratch();
        let rec = card("fiction-refresh-card");
        save(&data, &rec).unwrap();
        // job → 任务的归属文件：读模型靠它把 job id 换成任务 id。
        link(&data, "fiction-refresh-job", &rec.id);
        crate::dispatch_log::enable_cache(&data);

        let rows = [job(&rec.id, ""), job("fiction-refresh-job", &rec.id)];
        let status = |tasks: Vec<rumi_core::protocol::Task>| {
            tasks
                .into_iter()
                .find(|task| task.id == rec.id)
                .map(|task| task.status)
        };
        assert_eq!(
            projected(&data, &rec.id).map(|record| record.status),
            Some(TaskStatus::Paused),
            "落盘前是 paused"
        );
        assert_eq!(
            status(view(&data, &rows, "alice")).as_deref(),
            Some("paused")
        );

        finish_on_disk(&data, &rec);

        // show 走 `projected`：盘上落了终态就得当场看见，不靠后台刷新。
        assert_eq!(
            projected(&data, &rec.id).map(|record| record.status),
            Some(TaskStatus::Cancelled),
            "外部写盘落终态后，同进程 show 应读出新状态"
        );
        // 同一张卡在列表视图里也得跟着变，别只剩 job 行上的旧相位。
        assert_eq!(
            status(view(&data, &rows, "alice")).as_deref(),
            Some("cancelled"),
            "视图应反映盘上新状态"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 归属文件缺失时不能凭空造记录：没有 job→任务 映射的行直接跳过。
    #[test]
    fn refresh_loop_skips_rows_without_owner() {
        let data = crate::test_util::scratch();
        let rec = card("fiction-refresh-orphan");
        save(&data, &rec).unwrap();
        crate::dispatch_log::enable_cache(&data);

        let tasks = view(&data, &[job("fiction-unknown-job", "paused")], "alice");
        assert_eq!(tasks.len(), 1, "无归属行仍按 job 链投影");
        assert_eq!(tasks[0].id, "fiction-unknown-job");
        std::fs::remove_dir_all(data).unwrap();
    }
}
