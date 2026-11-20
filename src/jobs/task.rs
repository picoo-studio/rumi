//! 任务记录（P1 数据层）。
//!
//! - `log/task/<id>.json`：一条任务的当前快照，原子写（tmp + rename）。
//! - `log/task/<id>.log`：过程记录，JSONL 追加，只放事件和引用，不复制正文（正文在 `log/t`）。
//! - `log/task/job/<job_id>`：job → task 归属索引，续派/交接/评审沿 parent 找回同一条任务。
//! - `log/plan/<job_id>.json` 仍由 `rumi_plan` 写；这里只单向映射成 `steps`/`cursor`，不回写。
//! - 没有记录的旧任务由 `jobs::task_list` 从 `log/jobs` 链现场推导。
//!
//! 损坏文件只记错误日志，当作没有，不崩。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub use crate::protocol::{StepStatus, TaskStep};
use crate::protocol::{Todo, TodoStatus};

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
            "error" if result == crate::protocol::STOPPED => Self::Cancelled,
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
        rec.aide_sessions.push(crate::evidence::AideSession {
            session_id,
            conclusion: String::new(),
            document_paths: Vec::new(),
        });
    }
}

fn maybe_push_external_link(
    links: &mut Vec<crate::protocol::TaskExternalLink>,
    mut link: crate::protocol::TaskExternalLink,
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

fn detect_url_links(text: &str) -> Vec<crate::protocol::TaskExternalLink> {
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
            crate::protocol::TaskExternalLink {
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
    if !ev.id.is_empty() {
        let reference = if ev.submission_id.is_empty() {
            ev.id.to_string()
        } else {
            ev.submission_id.to_string()
        };
        maybe_push_external_link(
            &mut rec.external_links,
            crate::protocol::TaskExternalLink {
                kind: "copilot".into(),
                r#ref: reference,
                open: format!("rumi jobs show {}", ev.id),
                label: "Copilot 续看".into(),
            },
        );
    }
    let aide_jump = aide_session_jump_links(&rec.goal);
    for session in &rec.aide_sessions {
        let open = aide_jump
            .get(&session.session_id)
            .cloned()
            .unwrap_or_else(|| format!("rumi aide show {} --since 0", session.session_id));
        maybe_push_external_link(
            &mut rec.external_links,
            crate::protocol::TaskExternalLink {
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
    pub round: u32,
    pub text: String,
    pub acceptance: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingContinuation {
    pub parent: String,
    pub runner: String,
    pub text: String,
    pub ready_at_ms: u64,
    pub iter: u32,
    pub loop_on: bool,
    pub loop_max: u32,
    pub loop_total: Option<u32>,
    pub watch: Option<String>,
    pub relay_path: Vec<String>,
    pub edit: bool,
    pub rumi: bool,
    pub review_of: String,
    pub submission_id: String,
    pub to: Option<String>,
}

pub use crate::protocol::AcceptanceResult;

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
    pub confirmation: Option<crate::protocol::TaskConfirmation>,
    pub iteration: Option<crate::protocol::TaskIteration>,
    #[serde(default, deserialize_with = "checkpoint_or_default")]
    pub(crate) checkpoint: crate::agent::job_loop::Checkpoint,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aide_sessions: Vec<crate::evidence::AideSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_links: Vec<crate::protocol::TaskExternalLink>,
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress_status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress_headline: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress_conclusion: String,
    /// 范围与落点（rumi_plan.scope）。`scope` 字段是 room/dm。
    pub scope_note: String,
    pub no_go: Vec<String>,
    pub acceptance: Vec<String>,
    pub acceptance_result: Vec<AcceptanceResult>,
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
    #[serde(default)]
    pub events: Vec<TaskStep>,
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

pub(crate) const FIX_CARD_MISSING_COMMIT_RECEIPT_ERROR: &str =
    "修复卡缺少提交 sha/文件清单回写，不能标记完成";
pub(crate) const FIX_CARD_MISSING_TASK_ID_IN_COMMIT_MESSAGE_ERROR: &str =
    "修复卡提交信息需包含任务卡号，不能标记完成";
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
                    crate::protocol::now_ms()
                } else {
                    0
                }
            },
            |f| f.closed_at,
        ),
    });
    save_snapshot(data, rec)
}

pub(super) fn apply_model_filing(
    data: &Path,
    original: &TaskRecord,
    filing: super::filing::Filing,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, &original.id)?;
    let Some(mut rec) = load_disk(data, &original.id) else {
        return Ok(());
    };
    if !rec.deleted
        && super::filing::terminal(&rec)
        && rec.filing == original.filing
        && rec.title == original.title
        && rec.result == original.result
        && rec.repository == original.repository
        && rec.commit_files == original.commit_files
        && rec.project == original.project
        && rec.parent_task == original.parent_task
    {
        rec.filing = Some(filing);
        save_snapshot(data, rec)?;
    }
    Ok(())
}

pub(crate) fn bind_aide(
    data: &Path,
    id: &str,
    sessions: &[crate::evidence::AideSession],
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, id)?;
    let mut rec = super::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other(format!("AIDE 绑定任务不存在：{id}")))?;
    for session in sessions {
        crate::evidence::aide::merge(&mut rec.aide_sessions, session.clone());
    }
    save_snapshot(data, rec)
}

pub(crate) fn add_external_link(
    data: &Path,
    id: &str,
    link: crate::protocol::TaskExternalLink,
) -> std::io::Result<()> {
    let _lock = snapshot_lock(data, id)?;
    let mut rec = super::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    maybe_push_external_link(&mut rec.external_links, link);
    save_snapshot(data, rec)
}

fn normalize_progress_status(status: &str) -> Option<&'static str> {
    match status.trim() {
        "running" => Some("running"),
        "need_answer" => Some("need_answer"),
        "done" => Some("done"),
        "failed" => Some("failed"),
        _ => None,
    }
}

pub(crate) fn update_progress_brief(
    data: &Path,
    id: &str,
    status: &str,
    headline: &str,
    conclusion: &str,
) -> std::io::Result<bool> {
    let Some(status) = normalize_progress_status(status) else {
        return Err(std::io::Error::other("任务轻量进度状态不合法"));
    };
    let _lock = snapshot_lock(data, id)?;
    let mut rec = super::cache::fresh_record(data, id)
        .unwrap_or_else(|| load_disk(data, id))
        .ok_or_else(|| std::io::Error::other("任务不存在"))?;
    let headline = crate::agent::copilot::one_line(headline.trim());
    let conclusion = crate::agent::copilot::one_line(conclusion.trim());
    let changed = rec.progress_status != status
        || rec.progress_headline != headline
        || rec.progress_conclusion != conclusion;
    if !changed {
        return Ok(false);
    }
    rec.progress_status = status.to_string();
    rec.progress_headline = headline;
    rec.progress_conclusion = conclusion;
    rec.updated_ms = crate::protocol::now_ms();
    save_snapshot(data, rec)?;
    Ok(true)
}

fn save_snapshot(data: &Path, mut rec: TaskRecord) -> std::io::Result<()> {
    let previous = super::cache::fresh_record(data, &rec.id)
        .unwrap_or_else(|| load_disk(data, &rec.id))
        .and_then(|r| r.filing);
    let needs_model = super::filing::prepare(data, &mut rec);
    if rec.filing != previous {
        if let Some(filing) = &rec.filing {
            super::filing::append(data, &rec.id, filing)?;
        }
    }
    crate::evidence::aide::checkpoint(&mut rec.checkpoint.evidence, &rec.aide_sessions);
    super::step_summary::normalize_steps(&mut rec.steps);
    let bytes = serde_json::to_vec_pretty(&rec).map_err(std::io::Error::other)?;
    let dir = dir(data);
    let tmp = dir.join(format!("{}.json.tmp", rec.id));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join(format!("{}.json", rec.id)))?;
    crate::notify::saved(data, &rec);
    super::cache::saved(data, rec.clone());
    if needs_model {
        super::filing::schedule(data, rec);
    }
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
    #[cfg(test)]
    super::cache::disk_read(data);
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

/// 标了 deleted 的任务 id。
fn deleted_ids(data: &Path) -> std::collections::HashSet<String> {
    all(data)
        .into_iter()
        .filter(|r| r.deleted)
        .map(|r| r.id)
        .collect()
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

pub fn merge(
    data: &Path,
    who: &str,
    goal: &str,
    runner: &str,
    to: Option<&str>,
    ids: &[String],
) -> Result<TaskRecord, String> {
    use std::collections::HashSet;
    if goal.trim().is_empty()
        || ids.len() < 2
        || ids.iter().collect::<HashSet<_>>().len() != ids.len()
    {
        return Err("合并需要主题目标及至少两个不同来源任务".into());
    }
    if runner.trim().is_empty() || to.is_some_and(|peer| peer != runner || peer == who) {
        return Err("合并任务的执行者或私信范围无效".into());
    }
    let rows = super::query(
        data,
        &super::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    let tasks = view(data, &rows, who);
    let sources = ids
        .iter()
        .map(|id| {
            tasks
                .iter()
                .find(|task| {
                    &task.id == id
                        && task.from == who
                        && match to {
                            Some(peer) => {
                                task.scope == crate::protocol::Scope::Dm
                                    && task.peer.as_deref() == Some(peer)
                            }
                            None => task.scope == crate::protocol::Scope::Room,
                        }
                })
                .ok_or_else(|| format!("来源任务 {id} 不存在、已合并或不属于当前提出人和会话"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let ts = crate::protocol::now_ms();
    let mut record = TaskRecord {
        id: format!("merge-{}", crate::protocol::nid()),
        title: crate::agent::prompt::clip_head(goal.trim().lines().next().unwrap_or_default(), 200),
        goal: format!("{}\n\n围绕主题目标整合来源任务，先核对已有进度，保留原范围、约束及每条原验收。冲突工作排队，不抢占、暂停、取消或删除来源执行；执行前重检冲突。\n", goal.trim()),
        source: TaskSource { kind: SourceKind::Slash, from: who.into(), ..Default::default() },
        kind: TaskKind::Planned,
        scope: if to.is_some() { "dm" } else { "room" }.into(),
        runner: runner.into(),
        merged_from: ids.to_vec(),
        created_ms: ts,
        updated_ms: ts,
        ..Default::default()
    };
    for (index, task) in sources.iter().enumerate() {
        let snapshot =
            serde_json::to_string(task).map_err(|error| format!("来源快照无法序列化：{error}"))?;
        let intent = if task.goal.is_empty() {
            &task.title
        } else {
            &task.goal
        };
        record.goal.push_str(&format!(
            "\n<< #{} {}\n来源任务 ID：{}\n来源快照：{}\n",
            index + 1,
            intent,
            task.id,
            snapshot
        ));
        if !task.scope_note.is_empty() {
            record
                .scope_note
                .push_str(&format!("{}：{}\n", task.id, task.scope_note));
        }
        for (target, values) in [
            (&mut record.no_go, &task.no_go),
            (&mut record.acceptance, &task.acceptance),
            (&mut record.resources, &task.resources),
            (&mut record.depends_on, &task.depends_on),
        ] {
            for value in values {
                if !target.contains(value) {
                    target.push(value.clone());
                }
            }
        }
        record.priority = record.priority.max(task.priority);
        record.refs.push(format!("log/task/{}.json", task.id));
    }
    record.original_request = record.goal.clone();
    let mut internal_sources: HashSet<_> = ids.iter().cloned().collect();
    for id in ids {
        internal_sources.extend(merge_sources(data, id));
    }
    // Internal ordering remains in source snapshots, not a gate on hidden plans.
    record
        .depends_on
        .retain(|id| !internal_sources.contains(id));
    // This single atomic snapshot is the commit point for both creation and hiding.
    save(data, &record).map_err(|error| format!("合并保存失败，来源任务未移除：{error}"))?;
    Ok(record)
}

/// 全部可读的任务记录（不含已删除），新的在前。损坏的跳过。
/// 终态复用任务视图投影；读取不改写快照。
pub fn list(data: &Path) -> Vec<TaskRecord> {
    list_in_repo(data, None)
}

/// 详情与列表共用事件投影，但不为单卡查询重算所有提出人的视图。
pub fn projected(data: &Path, id: &str) -> Option<TaskRecord> {
    project_records(data, vec![load(data, id)?], None).pop()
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
    record.pending.retain(|pending| {
        // 手动续跑可能替换提示正文，但不能再执行此前同一轮的自动续跑。
        !(pending.loop_on
            && pending.ready_at_ms > 0
            && pending.submission_id.is_empty()
            && pending.review_of.is_empty()
            && rows.iter().any(|row| {
                row.kind != "review"
                    && record.jobs.contains(&row.id)
                    && row.id != pending.parent
                    && row.parent == pending.parent
                    && row.runner == pending.runner
                    && row.iter == pending.iter
                    && row.created_ms >= pending.ready_at_ms
            }))
    });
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
    #[cfg(test)]
    super::cache::disk_read(data);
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
        ts: crate::protocol::now_ms(),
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
    #[cfg(test)]
    super::cache::disk_read(data);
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

pub fn completion_error(rec: &TaskRecord) -> Option<&'static str> {
    if !rec.pending.is_empty() || super::control::pending_confirmation(rec).is_some() {
        return Some("任务仍有待执行内容或待决问题，不能标记完成");
    }
    let checks: Vec<&str> = rec
        .acceptance
        .iter()
        .filter(|check| !check.trim().is_empty())
        .map(|check| check.trim())
        .collect();
    let is_fix_card = rec.goal.contains("【修复卡】");
    if checks.is_empty() && !is_fix_card {
        return None;
    }
    for check in &checks {
        let mut results = rec
            .acceptance_result
            .iter()
            .filter(|result| result.text.trim() == *check);
        let Some(result) = results.next() else {
            return Some("验收依据未逐条回报，不能标记完成");
        };
        if results.next().is_some() {
            return Some("验收依据重复回报，不能标记完成");
        }
        if result.result != "pass" || result.evidence.trim().is_empty() {
            return Some("验收依据未通过或缺少证据，不能标记完成");
        }
    }
    if rec
        .acceptance_result
        .iter()
        .any(|result| !checks.iter().any(|check| *check == result.text.trim()))
    {
        return Some("验收回报包含未约定依据，不能标记完成");
    }
    if is_fix_card {
        if rec.commit_sha.is_empty() || rec.commit_files.is_empty() {
            return Some(FIX_CARD_MISSING_COMMIT_RECEIPT_ERROR);
        }
        if rec.commit_message.trim().is_empty() || !rec.commit_message.contains(&rec.id) {
            return Some(FIX_CARD_MISSING_TASK_ID_IN_COMMIT_MESSAGE_ERROR);
        }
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

fn append_progress_event(rec: &mut TaskRecord, job_id: &str, text: &str, ts: u64) -> Option<u32> {
    if rec
        .events
        .last()
        .is_some_and(|step| step.job_id == job_id && step.title == text)
    {
        return None;
    }
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    rec.events.push(TaskStep {
        n,
        title: text.to_string(),
        status: StepStatus::Running,
        agent: rec.runner.clone(),
        started_ms: ts,
        ended_ms: 0,
        job_id: job_id.to_string(),
        ..TaskStep::default()
    });
    Some(n)
}

fn is_elapsed_seconds_tick(token: &str) -> bool {
    token
        .strip_suffix('s')
        .is_some_and(|seconds| !seconds.is_empty() && seconds.chars().all(|c| c.is_ascii_digit()))
}

fn is_aide_wait_tick(text: &str) -> bool {
    let trimmed = text.trim();
    let Some((prefix, token)) = trimmed.rsplit_once(' ') else {
        return false;
    };
    prefix.trim_end() == "AIDE 内建等待" && is_elapsed_seconds_tick(token)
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
    if is_aide_wait_tick(&text) {
        return;
    }
    let now = crate::protocol::now_ms();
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
    let now = crate::protocol::now_ms();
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
        || !matches!(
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
        )
        || target.chars().count() > 96
        || target.chars().any(char::is_control)
        || !matches!(result, "过" | "失败" | "未确认")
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
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    let success = matches!(event.result.as_str(), "过" | "完成");
    rec.events.push(TaskStep {
        n,
        title: event_title(&event),
        status: if success {
            StepStatus::Done
        } else if event.result == "失败" {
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
    let round = rec.iteration.map_or(1, |iteration| iteration.current);
    let note = format!("#{round} · {} · {summary}", event_title(&event));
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
        title: crate::agent::prompt::clip_head(ev.text.lines().next().unwrap_or(""), 200),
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
                let round = rec.iteration.map_or(1, |iteration| iteration.current);
                append_step_note(
                    &mut rec,
                    &format!("#{round} · {} · {}", event_title(&event), event.result),
                );
            }
        }
        rec.events
            .sort_by_key(|step| (step.started_ms, step.job_id.clone(), step.n));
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
        rec.acceptance_result.clear();
        rec.verification_repair_attempted = false;
    }
    let pause_receipt = rec.status == TaskStatus::Paused
        && (rec.pause_req || (ev.phase == "error" && ev.result == crate::protocol::STOPPED));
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
            TaskStatus::Done if completion_error(&rec).is_some() => TaskStatus::Paused,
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
    if rec.original_request.is_empty() {
        rec.original_request = rec.goal.clone();
    }
    if !rec.goal.contains(&rec.original_request) {
        rec.goal = format!("{}\n\n{}", rec.original_request, rec.goal);
    }
    rec.goal.push_str(&format!(
        "\n\n新增要求（来源 {} 第 {} 轮）：\n{}",
        update.source, update.round, update.text
    ));
    bind_aide_session_ids(&mut rec);
    if !update.acceptance.trim().is_empty() && !rec.acceptance.contains(&update.acceptance) {
        rec.acceptance.push(update.acceptance.clone());
    }
    rec.acceptance_result.clear();
    rec.verification_repair_attempted = false;
    rec.priority = rec.priority.max(infer_priority(&update.text));
    if rec.status == TaskStatus::Done {
        rec.status = TaskStatus::Planned;
    }
    rec.requirement_updates.push(update);
    rec.updated_ms = crate::protocol::now_ms();
    save(data, &rec).map_err(|error| format!("续派要求保存失败：{error}"))?;
    Ok(rec)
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

pub fn on_plan(data: &Path, job_id: &str, agent: &str, items: &[Todo]) -> Option<TaskRecord> {
    on_plan_update(data, job_id, agent, Some(items), None)
}

pub fn validate_plan_results(
    data: &Path,
    job_id: &str,
    items: Option<&[Todo]>,
    meta: Option<&crate::protocol::PlanMeta>,
) -> Result<(), String> {
    let Some(results) = meta.and_then(|meta| meta.acceptance_result.as_ref()) else {
        return Ok(());
    };
    crate::protocol::validate_acceptance_results(results)?;
    let rec = owner(data, job_id)
        .and_then(|id| load(data, &id))
        .ok_or("核对结果没有对应任务记录")?;
    let checks = meta
        .filter(|meta| !meta.acceptance.is_empty())
        .map_or(&rec.acceptance, |meta| &meta.acceptance);
    for result in results {
        if !checks
            .iter()
            .any(|check| check.trim() == result.text.trim())
            && !(!rec.requirement_updates.is_empty()
                && rec
                    .acceptance
                    .iter()
                    .any(|check| check.trim() == result.text.trim()))
        {
            return Err("核对结果包含未约定验收项".into());
        }
        if result.step != 0
            && !match items {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.n.unwrap_or(i as u32 + 1) == result.step),
                None => rec.steps.iter().any(|step| step.n == result.step),
            }
        {
            return Err("核对结果关联的步骤不存在".into());
        }
    }
    Ok(())
}

/// 一次 rumi_plan：items 为 None 时只写内容（简单任务）。
pub fn on_plan_update(
    data: &Path,
    job_id: &str,
    agent: &str,
    items: Option<&[Todo]>,
    meta: Option<&crate::protocol::PlanMeta>,
) -> Option<TaskRecord> {
    if let Err(error) = validate_plan_results(data, job_id, items, meta) {
        crate::log_err(data, &format!("任务核对更新失败：{error}"));
        return None;
    }
    let id = owner(data, job_id)?;
    let mut rec = load(data, &id)?;
    let now = crate::protocol::now_ms();
    if let Some(meta) = meta {
        if !meta.goal.trim().is_empty() {
            rec.title = crate::agent::prompt::clip_head(
                meta.goal.trim().lines().next().unwrap_or_default(),
                200,
            );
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
        if let Some(results) = &meta.acceptance_result {
            rec.acceptance_result = results.clone();
        }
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
pub fn view(data: &Path, rows: &[super::JobRecord], person: &str) -> Vec<crate::protocol::Task> {
    view_in_repo(data, rows, person, None, None)
}

fn view_in_repo(
    data: &Path,
    rows: &[super::JobRecord],
    person: &str,
    repo: Option<&Path>,
    projected_records: Option<&std::collections::HashMap<String, TaskRecord>>,
) -> Vec<crate::protocol::Task> {
    use crate::protocol::{Scope, Task};
    use std::collections::{HashMap, HashSet};
    let mut recs: HashMap<String, TaskRecord> =
        all(data).into_iter().map(|r| (r.id.clone(), r)).collect();
    if super::cache::with(data, |_| ()).is_some() {
        for id in rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<HashSet<_>>()
        {
            let refreshed =
                super::cache::fresh_record(data, id).unwrap_or_else(|| load_disk(data, id));
            match refreshed {
                Some(record) => {
                    recs.insert(id.to_string(), record);
                }
                None => {
                    recs.remove(id);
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
                task.title =
                    crate::agent::prompt::clip_head(title.lines().next().unwrap_or_default(), 200);
            }
            task.kind = kind_str(rec.kind).into();
            task.source = rec.source.kind.as_str().into();
            task.cron = cron_of(&rec.source.submission_id)
                .unwrap_or_default()
                .to_string();
            task.cursor = rec.cursor;
            task.steps = if rec.steps.is_empty() {
                rec.events.clone()
            } else {
                rec.steps.clone()
            };
            task.goal = rec.goal.clone();
            task.goal
                .push_str(&crate::evidence::aide::block(&rec.aide_sessions));
            task.scope_note = rec.scope_note.clone();
            task.no_go = rec.no_go.clone();
            task.acceptance = rec.acceptance.clone();
            task.acceptance_result = rec.acceptance_result.clone();
            task.external_links = rec.external_links.clone();
            task.confirmation = rec.confirmation.clone();
            task.iteration = rec.iteration.or(task.iteration);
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
                task.result = crate::agent::prompt::clip_ends(&rec.result, 2000);
            }
            task.priority = rec.priority;
            task.created_ms = rec.created_ms;
            task.resources = rec.resources.clone();
            task.depends_on = rec.depends_on.clone();
            task.status = super::control::effective(&task.status, &task.result, Some(rec));
            if task.status == "paused"
                && (rec.status == TaskStatus::Paused || task.result.is_empty())
            {
                task.result = crate::agent::prompt::clip_ends(&rec.result, 2000);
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
            crate::agent::prompt::clip_head(&row.task, 600)
        } else {
            crate::agent::prompt::clip_head(&format!("[WIP] {}", row.task), 600)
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
            result: crate::agent::prompt::clip_ends(&row.result, 2000),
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
            iteration: Some(crate::protocol::TaskIteration {
                current: row.iter.max(1),
                ..Default::default()
            }),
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
pub fn pause_orphan(task: &mut crate::protocol::Task, alive: bool) -> bool {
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

/// 把记录落成 paused（有记录才写）。
pub fn mark_paused(data: &Path, id: &str) {
    mark_paused_with_reason(data, id, ORPHAN_NOTE);
}

/// 把运行中的记录落成 paused（有记录才写），并记录给定原因。
pub fn mark_paused_with_reason(data: &Path, id: &str, reason: &str) -> bool {
    if let Some(mut rec) = load(data, id) {
        if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            rec.status = TaskStatus::Paused;
            rec.result = reason.into();
            if save(data, &rec).is_ok() {
                append_log(data, id, "paused", None, "", reason);
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_checkpoint_defaults_but_malformed_checkpoint_is_rejected() {
        for json in [
            r#"{"id":"merge-fiction","checkpoint":null}"#,
            r#"{"id":"merge-fiction"}"#,
            r#"{"id":"merge-fiction","checkpoint":{}}"#,
        ] {
            let record: TaskRecord = serde_json::from_str(json).unwrap();
            assert_eq!(record.checkpoint, Default::default());
        }
        let record: TaskRecord = serde_json::from_str(
            r#"{"id":"merge-fiction","checkpoint":{"acceptance":"fiction check","pending":["fiction step"]}}"#,
        )
        .unwrap();
        assert_eq!(record.checkpoint.acceptance, "fiction check");
        assert_eq!(record.checkpoint.pending, ["fiction step"]);
        assert!(serde_json::from_str::<TaskRecord>(
            r#"{"id":"merge-fiction","checkpoint":{"pending":42}}"#
        )
        .is_err());
    }

    #[test]
    fn legacy_record_without_external_links_defaults_to_empty() {
        let record: TaskRecord = serde_json::from_str(r#"{"id":"legacy-fiction"}"#).unwrap();
        assert!(record.external_links.is_empty());
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-task-{name}-{}-{}",
            std::process::id(),
            crate::protocol::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn matching_predicate_may_call_owner_without_reentering_the_cache_lock() {
        let data = tmp("matching-owner");
        save(
            &data,
            &TaskRecord {
                id: "fiction-task".into(),
                status: TaskStatus::Queued,
                goal: "虚构目标".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let jobs = data.join("log/task/job");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(jobs.join("fiction-job"), "fiction-task").unwrap();
        crate::jobs::enable_cache(&data);
        let data_for_match = data.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let matched = matching(&data_for_match, |record| {
                owner(&data_for_match, "fiction-job").as_deref() == Some(record.id.as_str())
            });
            let _ = tx.send(
                matched
                    .into_iter()
                    .map(|record| record.id)
                    .collect::<Vec<_>>(),
            );
        });
        let ids = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(ids) => ids,
            Err(_) => {
                eprintln!("matching 谓词在持有任务缓存锁时调用 owner，线程自死锁");
                std::process::exit(101);
            }
        };
        assert_eq!(ids, vec!["fiction-task".to_string()]);
        std::fs::remove_dir_all(data).unwrap();
    }

    fn ev<'a>(id: &'a str, parent: &'a str, phase: &'a str, kind: &'a str) -> JobEvent<'a> {
        JobEvent {
            id,
            parent,
            from: "requester-fiction",
            runner: "max",
            phase,
            text: "回归用例\n细节",
            kind,
            scope: "room",
            ts: 10,
            ..JobEvent::default()
        }
    }

    fn merge_source(data: &Path, id: &str, scope: &str) -> TaskRecord {
        let event = JobEvent {
            scope,
            ..ev(id, "", "blocked", "managed_task")
        };
        let mut record = on_job(data, &event).unwrap();
        record.scope_note = format!("scope-{id}");
        record.no_go = vec![format!("constraint-{id}")];
        record.acceptance = vec![format!("acceptance-{id}")];
        record.result = format!("latest-{id}");
        save(data, &record).unwrap();
        super::super::persist_meta(
            data,
            id,
            event.from,
            event.runner,
            event.phase,
            event.text,
            &record.result,
            event.ts,
            "",
            1,
            event.kind,
            scope,
            "",
        );
        record
    }

    fn merge_view(data: &Path) -> Vec<crate::protocol::Task> {
        let rows = super::super::query(
            data,
            &super::super::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        view(data, &rows, "requester-fiction")
    }

    #[test]
    fn task_merge_is_atomic_keeps_sources_and_hides_them_after_reload_and_late_events() {
        let data = crate::test_util::scratch();
        let a = merge_source(&data, "a", "room");
        let b = merge_source(&data, "b", "room");
        let before: Vec<_> = ["a", "b"]
            .map(|id| std::fs::read(dir(&data).join(format!("{id}.json"))).unwrap())
            .into();
        let merged = merge(
            &data,
            "requester-fiction",
            "new theme",
            "max",
            None,
            &["b".into(), "a".into()],
        )
        .unwrap();
        assert_eq!(merged.status, TaskStatus::Planned);
        assert_eq!(merged.merged_from, ["b", "a"]);
        assert_eq!(merged.acceptance, ["acceptance-b", "acceptance-a"]);
        assert_eq!(merged.no_go, ["constraint-b", "constraint-a"]);
        assert!(merged.scope_note.contains("scope-a") && merged.scope_note.contains("scope-b"));
        assert!(merged.goal.find("<< #1 ").unwrap() < merged.goal.find("<< #2 ").unwrap());
        assert!(merged.goal.contains("latest-a") && merged.goal.contains("latest-b"));
        assert_eq!(load(&data, "a").unwrap(), a);
        assert_eq!(load(&data, "b").unwrap(), b);
        for (index, id) in ["a", "b"].iter().enumerate() {
            assert_eq!(
                std::fs::read(dir(&data).join(format!("{id}.json"))).unwrap(),
                before[index]
            );
        }
        let shown = merge_view(&data);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].id, merged.id);
        assert_eq!(shown[0].title, "new theme");
        assert_eq!(shown[0].status, "planned");
        on_job(
            &data,
            &JobEvent {
                ts: merged.created_ms + 1,
                ..ev("late-a", "a", "inflight", "managed_task")
            },
        )
        .unwrap();
        assert_eq!(
            merge_view(&data).iter().map(|t| &t.id).collect::<Vec<_>>(),
            [&merged.id]
        );
        let mut deleted = load(&data, &merged.id).unwrap();
        deleted.deleted = true;
        save(&data, &deleted).unwrap();
        assert!(
            merge_view(&data).is_empty(),
            "deleting merge must not resurrect its sources"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_merge_rejects_stale_foreign_duplicate_or_cross_scope_sources_without_changes() {
        let data = crate::test_util::scratch();
        merge_source(&data, "a", "room");
        merge_source(&data, "b", "room");
        let before = list(&data);
        for (who, ids, to) in [
            (
                "requester-fiction",
                vec!["a".into(), "missing".into()],
                None,
            ),
            ("requester-fiction", vec!["a".into(), "a".into()], None),
            ("other", vec!["a".into(), "b".into()], None),
            (
                "requester-fiction",
                vec!["a".into(), "b".into()],
                Some("max"),
            ),
        ] {
            assert!(merge(&data, who, "theme", "max", to, &ids).is_err());
            assert_eq!(list(&data), before);
            assert_eq!(merge_view(&data).len(), 2);
        }
        let merged = merge(
            &data,
            "requester-fiction",
            "theme",
            "max",
            None,
            &["a".into(), "b".into()],
        )
        .unwrap();
        assert!(merge(
            &data,
            "requester-fiction",
            "theme",
            "max",
            None,
            &["a".into(), merged.id]
        )
        .is_err());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_merge_save_failure_does_not_hide_legacy_sources() {
        let data = crate::test_util::scratch();
        for id in ["a", "b"] {
            super::super::persist_meta(
                &data,
                id,
                "requester-fiction",
                "max",
                "blocked",
                id,
                "progress",
                10,
                "",
                1,
                "managed_task",
                "room",
                "",
            );
        }
        std::fs::create_dir_all(data.join("log")).unwrap();
        std::fs::write(dir(&data), "cannot replace this file").unwrap();
        let before = merge_view(&data);
        assert_eq!(before.len(), 2);
        let error = merge(
            &data,
            "requester-fiction",
            "theme",
            "max",
            None,
            &["a".into(), "b".into()],
        )
        .unwrap_err();
        assert!(error.contains("合并保存失败"));
        assert_eq!(merge_view(&data), before);
        assert!(merged_ids(&data).is_empty());
        assert_eq!(
            std::fs::read_to_string(dir(&data)).unwrap(),
            "cannot replace this file"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_merge_preserves_external_dependencies_without_waiting_on_hidden_internal_plans() {
        let data = crate::test_util::scratch();
        let mut a = merge_source(&data, "a", "room");
        merge_source(&data, "b", "room");
        a.depends_on = vec!["b".into(), "external".into()];
        a.resources = vec!["workspace".into()];
        save(&data, &a).unwrap();
        let merged = merge(
            &data,
            "requester-fiction",
            "theme",
            "max",
            None,
            &["a".into(), "b".into()],
        )
        .unwrap();
        assert_eq!(merged.depends_on, ["external"]);
        assert_eq!(merged.resources, ["workspace"]);
        assert!(merged.goal.contains("\"depends_on\":[\"b\",\"external\"]"));
        assert_eq!(load(&data, "a").unwrap().depends_on, ["b", "external"]);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_merge_nested_sources_remain_traceable_and_dm_is_private() {
        let data = crate::test_util::scratch();
        for id in ["a", "b", "c"] {
            merge_source(&data, id, "dm");
        }
        let first = merge(
            &data,
            "requester-fiction",
            "first",
            "max",
            Some("max"),
            &["a".into(), "b".into()],
        )
        .unwrap();
        let second = merge(
            &data,
            "requester-fiction",
            "second",
            "max",
            Some("max"),
            &[first.id.clone(), "c".into()],
        )
        .unwrap();
        assert_eq!(
            merge_view(&data).iter().map(|t| &t.id).collect::<Vec<_>>(),
            [&second.id]
        );
        assert_eq!(merge_sources(&data, &second.id).len(), 4);
        assert_eq!(
            second.acceptance,
            ["acceptance-a", "acceptance-b", "acceptance-c"]
        );
        let rows = super::super::query(
            &data,
            &super::super::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        assert!(view(&data, &rows, "outsider").is_empty());
        assert_eq!(
            view(&data, &rows, "max")[0].peer.as_deref(),
            Some("requester-fiction")
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn priority_uses_three_tiers_and_text_inference() {
        assert_eq!(tier_from_priority(999), PriorityTier::P0);
        assert_eq!(tier_from_priority(1), PriorityTier::P1);
        assert_eq!(tier_from_priority(0), PriorityTier::P2);
        assert_eq!(
            infer_priority("发布被阻塞，服务不可用"),
            PriorityTier::P0.scheduler_value()
        );
        assert_eq!(
            infer_priority("优化交互和文案体验"),
            PriorityTier::P2.scheduler_value()
        );
        assert_eq!(
            infer_priority("修复功能逻辑缺陷"),
            PriorityTier::P1.scheduler_value()
        );
        assert_eq!(
            priority_from_code(0),
            Some(PriorityTier::P0.scheduler_value())
        );
        assert_eq!(
            priority_from_code(1),
            Some(PriorityTier::P1.scheduler_value())
        );
        assert_eq!(
            priority_from_code(2),
            Some(PriorityTier::P2.scheduler_value())
        );
        assert_eq!(priority_from_code(3), None);
    }

    #[test]
    fn on_job_binds_aide_session_id_from_goal_url_without_duplicates_across_rounds() {
        let data = tmp("aide-bind-session");
        let mut first = ev("aide-root", "", "inflight", "task");
        first.text =
            "AIDE 任务\nhttps://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_1";
        let rec = on_job(&data, &first).unwrap();
        assert_eq!(
            rec.aide_sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["SES_1"]
        );
        assert!(rec.aide_sessions[0].conclusion.is_empty());
        assert!(rec.aide_sessions[0].document_paths.is_empty());
        assert!(rec.external_links.iter().any(|link| {
            link.kind == "copilot"
                && link.r#ref == first.id
                && link.open == format!("rumi jobs show {}", first.id)
        }));
        assert!(rec.external_links.iter().any(|link| {
            link.kind == "aide" && link.r#ref == "SES_1" && link.open.contains("sessionId=SES_1")
        }));

        let mut second = ev("aide-round-2", "aide-root", "inflight", "task");
        second.text =
            "AIDE 续跑\nhttps://aide.maxiot.com/?tenantCode=TNT&code=WKS_1&sessionId=SES_1";
        let next = on_job(&data, &second).unwrap();
        assert_eq!(next.aide_sessions.len(), 1);
        assert_eq!(next.aide_sessions[0].session_id, "SES_1");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn record_round_trips_and_old_fields_default() {
        let data = tmp("rt");
        let mut rec = TaskRecord {
            id: "a-1".into(),
            title: "t".into(),
            status: TaskStatus::Paused,
            steps: vec![TaskStep {
                n: 1,
                title: "s".into(),
                status: StepStatus::Running,
                ..TaskStep::default()
            }],
            cursor: 1,
            ..TaskRecord::default()
        };
        save(&data, &rec).unwrap();
        assert_eq!(load(&data, "a-1"), Some(rec));
        std::fs::write(
            data.join("log/task/old.json"),
            r#"{"id":"old","x":1,"workflow_id":"retired-workflow"}"#,
        )
        .unwrap();
        let old = load(&data, "old").unwrap();
        assert_eq!(old.status, TaskStatus::Planned);
        assert!(old.steps.is_empty());
        assert!(serde_json::to_value(old)
            .unwrap()
            .get("workflow_id")
            .is_none());
        assert_eq!(list(&data).len(), 2);
    }

    #[test]
    fn confirmation_review_cannot_replace_the_original_question_or_received_answer() {
        let data = tmp("confirmation-review");
        let mut rec = on_job(&data, &ev("root", "", "blocked", "task")).unwrap();
        rec.status = TaskStatus::Blocked;
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: "root".into(),
                prompt: "仅桌面？".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: None,
        });
        rec.result = "原问题".into();
        save(&data, &rec).unwrap();
        for phase in ["queued", "inflight", "blocked", "accepted"] {
            let mut review = ev("review", "root", phase, "review");
            review.kind = "managed_task";
            review.review = true;
            review.runner = "reviewer";
            review.result = "评审摘要不是原问题";
            let after = on_job(&data, &review).unwrap();
            assert_eq!(after.status, TaskStatus::Blocked);
            assert_eq!(after.confirmation, rec.confirmation);
            assert_eq!(after.runner, rec.runner);
            assert_eq!(after.result, "原问题");
        }
        let answer = crate::protocol::TaskAnswer {
            task_id: "root".into(),
            question_id: "root".into(),
            version: String::new(),
            submission_id: "s".into(),
            choice: None,
            text: "仅桌面".into(),
        };
        super::super::control::answer(&data, "requester-fiction", &answer, Default::default())
            .unwrap();
        let queued = load(&data, "root").unwrap();
        let after = on_job(&data, &ev("review", "root", "accepted", "review")).unwrap();
        assert_eq!(after.status, TaskStatus::Queued);
        assert_eq!(after.confirmation, queued.confirmation);
        let after = on_job(&data, &ev("next", "root", "blocked", "task")).unwrap();
        assert!(after.confirmation.is_none(), "新一轮卡点必须先失效旧问题");
        assert_eq!(
            after.steps[0].confirmations[0].answer.as_ref(),
            Some(&answer)
        );
        let (steps, _, _) = steps_from_plan(&after.steps, &[], "next", "worker", 10);
        assert_eq!(steps[0].confirmations, after.steps[0].confirmations);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn tool_events_before_task_creation_are_hydrated_and_keep_repeated_actions() {
        let data = tmp("tool-events");
        record_tool_event(&data, "job-1", "执行", "cargo test", "失败", "worker").unwrap();
        record_tool_event(&data, "job-1", "执行", "cargo test", "过", "worker").unwrap();
        record_tool_event(&data, "job-1", "执行", "cargo test", "过", "worker").unwrap();

        let mut event = ev("job-1", "", "inflight", "task");
        let record = on_job(&data, &event).unwrap();
        assert_eq!(record.events.len(), 3);
        assert_eq!(record.events[0].title, "执行 cargo test");
        assert_eq!(record.events[0].status, StepStatus::Failed);
        assert!(record.events[1..]
            .iter()
            .all(|step| step.status == StepStatus::Done));
        assert!(record.events[0].started_ms < record.events[1].started_ms);

        let mut record = record;
        record.acceptance.push("测试命令通过".into());
        record.acceptance_result.push(AcceptanceResult {
            text: "测试命令通过".into(),
            result: "pass".into(),
            evidence: "cargo test: 通过".into(),
            ..Default::default()
        });
        save(&data, &record).unwrap();
        event.phase = "done";
        event.result = "完成";
        let record = on_job(&data, &event).unwrap();
        assert_eq!(record.status, TaskStatus::Done);
        assert_eq!(record.events.len(), 3);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn completion_depends_on_each_acceptance_not_steps_or_tool_events() {
        let mut rec = TaskRecord {
            acceptance: vec!["正向通过".into(), "反向拒绝".into()],
            acceptance_result: ["正向通过", "反向拒绝"]
                .into_iter()
                .map(|text| AcceptanceResult {
                    text: text.into(),
                    result: "pass".into(),
                    evidence: "targeted regression".into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(completion_error(&rec), None, "没有步骤或工具事件也可验收");
        rec.checkpoint.pending.push("旧检查点步骤".into());
        for status in [
            StepStatus::Pending,
            StepStatus::Running,
            StepStatus::Failed,
            StepStatus::Skipped,
            StepStatus::Done,
        ] {
            rec.steps = vec![TaskStep {
                status,
                ..Default::default()
            }];
            rec.events = rec.steps.clone();
            assert_eq!(completion_error(&rec), None, "{status:?}");
        }
        let pass = rec.acceptance_result.clone();
        for result in ["fail", "unverified", "", "unknown"] {
            rec.acceptance_result[1].result = result.into();
            assert!(completion_error(&rec).is_some(), "{result}");
        }
        rec.acceptance_result = pass.clone();
        rec.acceptance_result[1].evidence = " ".into();
        assert!(completion_error(&rec).is_some());
        rec.acceptance_result = pass.clone();
        rec.acceptance_result.pop();
        assert!(completion_error(&rec).is_some(), "缺项不可完成");
        rec.acceptance_result = pass.clone();
        rec.acceptance_result.push(pass[0].clone());
        assert!(completion_error(&rec).is_some(), "重复不可完成");
        rec.acceptance_result = pass.clone();
        rec.acceptance_result[1].text = "另一个标准".into();
        assert!(completion_error(&rec).is_some(), "不得替换标准");
        rec.acceptance_result = pass;
        rec.acceptance_result.push(AcceptanceResult {
            text: "未知标准".into(),
            result: "pass".into(),
            evidence: "check".into(),
            ..Default::default()
        });
        assert!(completion_error(&rec).is_some());
        rec.acceptance_result.pop();
        rec.pending.push(PendingContinuation::default());
        assert!(completion_error(&rec).is_some(), "新要求不能被吞掉");
        rec.pending.clear();
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion::default(),
            answer: None,
        });
        assert!(completion_error(&rec).is_some(), "待决问题仍须处理");
        rec.confirmation = None;
        rec.acceptance.clear();
        assert_eq!(completion_error(&rec), None, "无验收项任务可直接收口");
    }

    #[test]
    fn acceptance_results_roundtrip_and_legacy_records_require_verification() {
        let mut rec: TaskRecord = serde_json::from_str(r#"{"acceptance":["check"]}"#).unwrap();
        assert!(rec.acceptance_result.is_empty());
        assert!(completion_error(&rec).is_some());
        rec.acceptance_result.push(AcceptanceResult {
            text: "check".into(),
            result: "pass".into(),
            evidence: "file:42".into(),
            ..Default::default()
        });
        let restored: TaskRecord =
            serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
        assert_eq!(restored, rec);
        assert_eq!(completion_error(&restored), None);
        let data = tmp("acceptance-results");
        rec.id = "root".into();
        save(&data, &rec).unwrap();
        let resumed = on_job(&data, &ev("root", "", "inflight", "task")).unwrap();
        assert!(resumed.acceptance_result.is_empty(), "新执行必须重新核验");
        assert!(completion_error(&resumed).is_some());
        rec.verification_repair_attempted = true;
        save(&data, &rec).unwrap();
        let next = on_job(&data, &ev("next", "root", "inflight", "task")).unwrap();
        assert_eq!(next.acceptance_result, rec.acceptance_result);
        assert!(
            next.verification_repair_attempted,
            "自动续派不得重置补格式次数"
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn aide_conclusion_acceptance_no_longer_requires_bound_session_reference() {
        let rec = TaskRecord {
            acceptance: vec!["结论须附 AIDE 原文或文档片段引用".into()],
            acceptance_result: vec![AcceptanceResult {
                text: "结论须附 AIDE 原文或文档片段引用".into(),
                result: "pass".into(),
                evidence: "通过".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(completion_error(&rec), None);
    }

    #[test]
    fn done_phase_keeps_done_when_aide_session_binding_is_empty_but_acceptance_passed() {
        let data = tmp("done-without-aide-session");
        let mut rec = on_job(&data, &ev("fiction-aide-empty", "", "inflight", "task")).unwrap();
        rec.acceptance = vec!["结论须附 AIDE 原文或文档片段引用".into()];
        rec.acceptance_result = vec![AcceptanceResult {
            text: "结论须附 AIDE 原文或文档片段引用".into(),
            result: "pass".into(),
            evidence: "验证通过".into(),
            ..Default::default()
        }];
        save(&data, &rec).unwrap();
        let done = on_job(&data, &ev("fiction-aide-empty", "", "done", "task")).unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn task_view_preserves_creation_time_across_continuations() {
        let data = tmp("view-creation-time");
        let mut record = on_job(&data, &ev("origin", "", "inflight", "managed_task")).unwrap();
        record.created_ms = 5;
        save(&data, &record).unwrap();
        let mut origin = row("origin", "managed_task", "inflight", "room");
        origin.created_ms = 10;
        let mut continuation = row("next", "managed_task", "inflight", "room");
        continuation.parent = origin.id.clone();
        continuation.created_ms = 20;
        continuation.updated_ms = 30;
        let rows = [origin, continuation];
        let snapshot = view(&data, &rows, "alice");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].created_ms, 5);
        assert_eq!(snapshot[0].updated_ms, 30);
        let legacy = super::super::task_list(&rows, "alice");
        assert_eq!(legacy[0].created_ms, 10);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn live_verification_persists_partial_checks_and_invalidates_redone_steps() {
        use crate::protocol::PlanMeta;
        let data = tmp("live-verification");
        on_job(&data, &ev("verify", "", "inflight", "task")).unwrap();
        let mut items = vec![Todo {
            id: "1".into(),
            n: Some(1),
            title: "验证".into(),
            status: TodoStatus::Completed,
            ..Default::default()
        }];
        let meta = PlanMeta {
            acceptance: vec!["正向".into(), "反向".into()],
            acceptance_result: Some(vec![AcceptanceResult {
                text: "正向".into(),
                result: "pass".into(),
                evidence: "test:42".into(),
                step: 1,
            }]),
            ..Default::default()
        };
        let rec = on_plan_update(&data, "verify", "w", Some(&items), Some(&meta)).unwrap();
        assert_eq!(rec.acceptance_result.len(), 1);
        assert!(
            completion_error(&rec).is_some(),
            "partial pass is not completion"
        );
        assert_eq!(
            load(&data, "verify").unwrap().acceptance_result,
            rec.acceptance_result
        );
        let snapshot = view(&data, &[row("verify", "task", "inflight", "room")], "alice");
        let restored: crate::protocol::Task =
            serde_json::from_slice(&serde_json::to_vec(&snapshot[0]).unwrap()).unwrap();
        assert_eq!(restored.acceptance_result, rec.acceptance_result);
        for change in ["unknown", "step", "evidence", "duplicate"] {
            let mut invalid = meta.clone();
            let results = invalid.acceptance_result.as_mut().unwrap();
            match change {
                "unknown" => results[0].text = "未约定".into(),
                "step" => results[0].step = 99,
                "evidence" => results[0].evidence.clear(),
                _ => results.push(results[0].clone()),
            }
            assert!(validate_plan_results(&data, "verify", None, Some(&invalid)).is_err());
            assert!(on_plan_update(&data, "verify", "w", None, Some(&invalid)).is_none());
            assert_eq!(
                load(&data, "verify").unwrap().acceptance_result,
                rec.acceptance_result
            );
        }
        assert_eq!(
            on_plan(&data, "verify", "w", &items)
                .unwrap()
                .acceptance_result,
            rec.acceptance_result
        );
        items[0].redo = true;
        items[0].status = TodoStatus::InProgress;
        assert!(on_plan(&data, "verify", "w", &items)
            .unwrap()
            .acceptance_result
            .is_empty());
        let clear = PlanMeta {
            acceptance_result: Some(vec![]),
            ..Default::default()
        };
        assert!(on_plan_update(&data, "verify", "w", None, Some(&clear))
            .unwrap()
            .acceptance_result
            .is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn confirmation_stays_on_origin_step_across_cursor_changes_and_multiple_questions() {
        let data = tmp("decision-steps");
        let mut rec = on_job(&data, &ev("root", "", "blocked", "task")).unwrap();
        rec.status = TaskStatus::Blocked;
        rec.steps = (1..=3)
            .map(|n| TaskStep {
                n,
                title: format!("step-{n}"),
                ..Default::default()
            })
            .collect();
        rec.cursor = 2;
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: "q1".into(),
                prompt: "范围？".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: None,
        });
        bind_confirmation(&mut rec);
        assert_eq!(rec.confirmation.as_ref().unwrap().step, 2);
        rec.cursor = 3;
        save(&data, &rec).unwrap();
        let answer = crate::protocol::TaskAnswer {
            task_id: rec.id.clone(),
            question_id: "q1".into(),
            version: String::new(),
            submission_id: "s1".into(),
            choice: None,
            text: "桌面".into(),
        };
        super::super::control::answer(&data, "requester-fiction", &answer, Default::default())
            .unwrap();
        let mut rec = load(&data, &rec.id).unwrap();
        assert!(rec.steps[2].confirmations.is_empty());
        assert_eq!(rec.steps[1].confirmations[0].answer.as_ref(), Some(&answer));
        rec.pending.clear();
        save(&data, &rec).unwrap();
        let mut rec = on_job(&data, &ev("next", "root", "blocked", "task")).unwrap();
        rec.status = TaskStatus::Blocked;
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: "q2".into(),
                prompt: "验收？".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: None,
        });
        bind_confirmation(&mut rec);
        save(&data, &rec).unwrap();
        let second = crate::protocol::TaskAnswer {
            question_id: "q2".into(),
            submission_id: "s2".into(),
            text: "回归".into(),
            ..answer.clone()
        };
        super::super::control::answer(&data, "requester-fiction", &second, Default::default())
            .unwrap();
        let rec = load(&data, &rec.id).unwrap();
        assert_eq!(rec.steps[1].confirmations[0].answer.as_ref(), Some(&answer));
        assert_eq!(rec.steps[2].confirmations[0].answer.as_ref(), Some(&second));
        assert!(super::super::control::answer(
            &data,
            "requester-fiction",
            &answer,
            Default::default()
        )
        .is_err());
        let updated = on_plan_update(&data, "next", "worker", Some(&[]), None).unwrap();
        assert_eq!(updated.steps.len(), 2);
        assert_eq!(updated.cursor, 0, "历史决策不重新加入执行游标");
        assert_eq!(updated.steps[0].n, 2);
        assert_eq!(updated.steps[0].confirmations, rec.steps[1].confirmations);
        assert_eq!(updated.steps[1].confirmations, rec.steps[2].confirmations);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn corrupt_file_is_skipped_not_fatal() {
        let data = tmp("bad");
        std::fs::create_dir_all(data.join("log/task")).unwrap();
        std::fs::write(data.join("log/task/bad.json"), b"{not json").unwrap();
        assert!(load(&data, "bad").is_none());
        assert!(list(&data).is_empty());
        assert!(load(&data, "../x").is_none());
    }

    #[test]
    fn job_chain_joins_one_task_with_log() {
        let data = tmp("chain");
        assert!(on_job(&data, &ev("c-0", "", "inflight", "")).is_none());
        let rec = on_job(&data, &ev("a-1", "", "inflight", "task")).unwrap();
        assert_eq!(rec.status, TaskStatus::Running);
        assert_eq!(rec.title, "回归用例");
        assert_eq!(rec.source.kind, SourceKind::Slash);
        let mut stop = ev("a-2", "a-1", "error", "task");
        stop.result = crate::protocol::STOPPED;
        let rec = on_job(&data, &stop).unwrap();
        assert_eq!(rec.id, "a-1");
        assert_eq!(rec.jobs, vec!["a-1", "a-2"]);
        assert_eq!(rec.status, TaskStatus::Cancelled);
        assert_eq!(read_log(&data, "a-1").len(), 2);
        let tasks = view(&data, &[row("a-1", "task", "inflight", "room")], "alice");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].jobs, ["a-1", "a-2"]);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn pause_reason_survives_terminal_receipts_until_explicit_resume_or_stop() {
        use crate::protocol::TaskAction;
        let data = tmp("pause-receipt");
        for phase in ["queued", "inflight"] {
            for terminal in ["error", "done"] {
                let id = format!("{phase}-{terminal}");
                on_job(&data, &ev(&id, "", phase, "task")).unwrap();
                super::super::control::record(&data, &id, TaskAction::Pause, "alice", &id).unwrap();
                // 迟到的运行态不撤销暂停请求。
                on_job(&data, &ev(&id, "", "inflight", "task")).unwrap();
                let mut receipt = ev(&id, "", terminal, "task");
                receipt.result = if terminal == "error" {
                    crate::protocol::STOPPED
                } else {
                    "执行完成"
                };
                let rec = on_job(&data, &receipt).unwrap();
                assert_eq!(rec.status, TaskStatus::Paused);
                assert_eq!(rec.result, "alice 手动暂停，可续跑");
                assert!(rec.pause_req);
                let mut row = row(&id, "task", terminal, "room");
                row.result = receipt.result.into();
                let shown = view(&data, &[row], "alice").remove(0);
                assert_eq!(shown.status, "paused");
                assert_eq!(shown.result, rec.result);

                receipt.phase = "error";
                receipt.result = crate::protocol::STOPPED;
                assert_eq!(on_job(&data, &receipt).unwrap().result, rec.result);
                super::super::control::record(&data, &id, TaskAction::Resume, "alice", &id)
                    .unwrap();
                let next = format!("{id}-next");
                let resumed = on_job(&data, &ev(&next, &id, "inflight", "task")).unwrap();
                assert_eq!(resumed.status, TaskStatus::Running);
                super::super::control::record(&data, &id, TaskAction::Stop, "alice", &next)
                    .unwrap();
                receipt.id = &next;
                assert_eq!(
                    on_job(&data, &receipt).unwrap().status,
                    TaskStatus::Cancelled
                );
            }
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn paused_resume_completion_validates_the_new_commit_receipt() {
        use crate::protocol::TaskAction;
        let data = tmp("paused-resume-completion");
        for phase in ["done", "accepted"] {
            let id = format!("fiction-{phase}");
            on_job(&data, &ev(&id, "", "inflight", "task")).unwrap();
            assert!(mark_paused_with_reason(&data, &id, DISCONNECT_NOTE));
            super::super::control::record(&data, &id, TaskAction::Resume, "alice", &id).unwrap();
            let child = format!("{id}-resume");
            let mut rec = on_job(&data, &ev(&child, &id, "inflight", "task")).unwrap();
            assert_eq!(rec.status, TaskStatus::Running);
            rec.goal = "【修复卡】虚构续跑".into();
            rec.acceptance = vec!["虚构定向测试通过".into()];
            rec.acceptance_result = vec![AcceptanceResult {
                text: rec.acceptance[0].clone(),
                result: "pass".into(),
                evidence: "fiction test passed".into(),
                ..Default::default()
            }];
            save(&data, &rec).unwrap();
            // 终态回传前再次断线，仍须用完整回执收口。
            assert!(mark_paused_with_reason(&data, &id, DISCONNECT_NOTE));
            let result = format!(
                "已验收\nRUMI_COMMIT {}",
                serde_json::json!({
                    "sha": "12e20ca73e9087eda08ea9beca1785ba84135558",
                    "message": format!("{id} 修复验收通过"),
                    "files": ["src/a.rs"]
                })
            );
            let rec = on_job(
                &data,
                &JobEvent {
                    result: &result,
                    ..ev(&child, &id, phase, "task")
                },
            )
            .unwrap();
            assert_eq!(rec.status, TaskStatus::Done);
            assert_eq!(rec.result, result);
            assert!(!rec.pause_req);
            assert!(completion_error(&rec).is_none());
            assert_eq!(load(&data, &id).unwrap().status, TaskStatus::Done);
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    fn paused_accepted_fixture(name: &str) -> (PathBuf, PathBuf, TaskRecord) {
        let data = tmp(name);
        let repo = data.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "--initial-branch=main"]);
        git(&["config", "user.name", "Fiction"]);
        git(&["config", "user.email", "fiction@example.invalid"]);
        std::fs::write(repo.join("change.rs"), "before\n").unwrap();
        git(&["add", "change.rs"]);
        git(&["commit", "-m", "虚构基线"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(repo.join("change.rs"), "after\n").unwrap();
        git(&["add", "change.rs"]);
        let message = "fiction-paused 修复验收通过";
        git(&["commit", "-m", message]);
        let sha = git(&["rev-parse", "HEAD"]);
        on_job(
            &data,
            &JobEvent {
                from: "alice",
                text: "【修复卡】虚构修复",
                ..ev("fiction-paused", "", "inflight", "task")
            },
        )
        .unwrap();
        super::super::persist_meta(
            &data,
            "fiction-paused",
            "alice",
            "max",
            "accepted",
            "【修复卡】虚构修复",
            "已验收并交付",
            20,
            "",
            1,
            "task",
            "room",
            "",
        );
        let mut rec = load(&data, "fiction-paused").unwrap();
        rec.status = TaskStatus::Paused;
        rec.result = DISCONNECT_NOTE.into();
        rec.commit_sha = sha;
        rec.commit_message = message.into();
        rec.commit_files = vec!["change.rs".into()];
        rec.acceptance = vec!["虚构定向测试通过".into()];
        rec.acceptance_result = vec![AcceptanceResult {
            text: rec.acceptance[0].clone(),
            result: "pass".into(),
            evidence: "fiction test passed".into(),
            ..Default::default()
        }];
        save(&data, &rec).unwrap();
        (data, repo, rec)
    }

    fn resumed_accepted_fixture(name: &str) -> (PathBuf, PathBuf, TaskRecord) {
        let (data, repo, mut rec) = paused_accepted_fixture(name);
        super::super::persist_meta(
            &data,
            "fiction-resumed",
            "alice",
            "max",
            "accepted",
            "manually resumed with a different prompt",
            "已验收并交付",
            30,
            &rec.id,
            2,
            "managed_task",
            "room",
            "",
        );
        rec.jobs.push("fiction-resumed".into());
        rec.pending.push(PendingContinuation {
            parent: rec.id.clone(),
            runner: "max".into(),
            text: "old automatic continuation".into(),
            ready_at_ms: 20,
            iter: 2,
            loop_on: true,
            ..Default::default()
        });
        save(&data, &rec).unwrap();
        (data, repo, rec)
    }

    #[test]
    fn accepted_projection_lists_and_shows_done_without_rewriting_paused_snapshots() {
        let (data, repo, rec) = resumed_accepted_fixture("accepted-projection");
        let output = std::process::Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        for with_pending in [false, true] {
            let mut snapshot = rec.clone();
            if !with_pending {
                snapshot.pending.clear();
            }
            save(&data, &snapshot).unwrap();
            for cached in [false, true] {
                if cached {
                    crate::jobs::enable_cache(&data);
                }
                let rows = super::super::query(
                    &data,
                    &super::super::JobQuery {
                        id: None,
                        limit: usize::MAX,
                    },
                );
                let projected = list_in_repo(&data, Some(&repo)).remove(0);
                assert_eq!(projected.status, TaskStatus::Done);
                assert!(projected.pending.is_empty());
                assert!(crate::task_cli::render_list_record(&projected).contains("done"));
                let detail = project_records(&data, vec![snapshot.clone()], Some(&repo)).remove(0);
                assert_eq!(detail.status, TaskStatus::Done);
                assert!(detail.pending.is_empty());
                assert!(crate::task_cli::render_record(&detail).contains("[done]"));
                let shown = view_in_repo(&data, &rows, "alice", Some(&repo), None).remove(0);
                assert_eq!(shown.status, "done");
                assert_eq!(load(&data, &rec.id).unwrap(), snapshot);
            }
        }
        reconcile_in_repo(&data, &repo).unwrap();
        let repaired = load(&data, &rec.id).unwrap();
        assert_eq!(repaired.status, TaskStatus::Done);
        assert!(repaired.pending.is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn accepted_projection_preserves_unexecuted_continuations() {
        let (data, repo, rec) = resumed_accepted_fixture("accepted-unexecuted");
        let output = std::process::Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        for unmatched in [
            "parent",
            "runner",
            "iteration",
            "newer",
            "manual",
            "answer",
            "review",
        ] {
            let mut snapshot = rec.clone();
            let pending = &mut snapshot.pending[0];
            match unmatched {
                "parent" => pending.parent = "another-parent".into(),
                "runner" => pending.runner = "another-runner".into(),
                "iteration" => pending.iter += 1,
                "newer" => pending.ready_at_ms = 31,
                "manual" => pending.loop_on = false,
                "answer" => pending.submission_id = "answer-submission".into(),
                "review" => pending.review_of = rec.id.clone(),
                _ => unreachable!(),
            }
            save(&data, &snapshot).unwrap();
            let projected = list_in_repo(&data, Some(&repo)).remove(0);
            assert_eq!(projected.status, TaskStatus::Paused, "{unmatched}");
            assert_eq!(projected.pending, snapshot.pending, "{unmatched}");
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn resumed_terminal_events_consume_started_automatic_continuations() {
        let (data, _repo, rec) = resumed_accepted_fixture("accepted-consume-pending");
        for phase in ["done", "accepted"] {
            save(&data, &rec).unwrap();
            let completed = on_job(
                &data,
                &JobEvent {
                    result: "已验收并交付",
                    ..ev("fiction-resumed", &rec.id, phase, "task")
                },
            )
            .unwrap();
            assert_eq!(completed.status, TaskStatus::Done, "{phase}");
            assert!(completed.pending.is_empty());
            assert!(completion_error(&completed).is_none());
            let saved = load(&data, &rec.id).unwrap();
            assert_eq!(saved.status, TaskStatus::Done);
            assert!(saved.pending.is_empty());
            assert_eq!(saved.result, completed.result);
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn reconcile_recovers_accepted_pushed_paused_tasks_only_after_verification() {
        let (data, repo, rec) = paused_accepted_fixture("paused-accepted-pushed");
        let output = std::process::Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        for blocked in [
            "manual-pause",
            "missing-evidence",
            "failed-check",
            "pending",
            "newer-job",
        ] {
            let mut blocked_rec = rec.clone();
            match blocked {
                "manual-pause" => blocked_rec.pause_req = true,
                "missing-evidence" => blocked_rec.acceptance_result[0].evidence.clear(),
                "failed-check" => blocked_rec.acceptance_result[0].result = "fail".into(),
                "pending" => blocked_rec.pending.push(PendingContinuation::default()),
                "newer-job" => blocked_rec.jobs.push("fiction-newer".into()),
                _ => unreachable!(),
            }
            save(&data, &blocked_rec).unwrap();
            reconcile_in_repo(&data, &repo).unwrap();
            assert_eq!(load(&data, &rec.id).unwrap(), blocked_rec, "{blocked}");
        }
        // 交付分支包含提交，但当前检出仍落后，也必须能收口。
        let output = std::process::Command::new("git")
            .args(["checkout", "--detach", "HEAD^"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        save(&data, &rec).unwrap();
        crate::jobs::enable_cache(&data);
        reconcile_in_repo(&data, &repo).unwrap();
        let repaired = load(&data, &rec.id).unwrap();
        assert_eq!(repaired.status, TaskStatus::Done);
        assert_eq!(repaired.result, "已验收并交付");
        reconcile_in_repo(&data, &repo).unwrap();
        assert_eq!(load(&data, &rec.id).unwrap(), repaired);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn reconcile_keeps_accepted_but_unpushed_tasks_paused() {
        let (data, repo, rec) = resumed_accepted_fixture("paused-accepted-unpushed");
        reconcile_in_repo(&data, &repo).unwrap();
        assert_eq!(load(&data, &rec.id).unwrap(), rec);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn plan_maps_to_steps_and_cursor() {
        let data = tmp("plan");
        on_job(&data, &ev("p-1", "", "inflight", "task")).unwrap();
        let todo = |id: &str, s| Todo {
            id: id.into(),
            title: id.into(),
            status: s,
            summary: if s == TodoStatus::Completed {
                "cargo test: passed".into()
            } else {
                String::new()
            },
            ..Default::default()
        };
        let rec = on_plan(
            &data,
            "p-1",
            "max",
            &[
                todo("a", TodoStatus::Completed),
                todo("b", TodoStatus::InProgress),
                todo("c", TodoStatus::Pending),
            ],
        )
        .unwrap();
        assert_eq!(rec.kind, TaskKind::Planned);
        assert_eq!(rec.cursor, 2);
        assert_eq!(rec.steps[0].status, StepStatus::Done);
        assert!(rec.steps[0].ended_ms > 0);
        assert_eq!(rec.steps[2].n, 3);
        assert!(on_plan(&data, "nobody", "max", &[]).is_none());
        let log = read_log(&data, "p-1");
        assert_eq!(log.last().unwrap()["event"], "plan");
        assert_eq!(log.last().unwrap()["note"], "1/3");
    }

    #[test]
    fn fictional_step_summary_is_shared_by_disk_load_and_task_projection() {
        let data = tmp("fiction-summary");
        let mut rec = on_job(&data, &ev("fiction-summary", "", "inflight", "task")).unwrap();
        rec.steps = vec![TaskStep {
            n: 1,
            title: "核对虚构产物".into(),
            status: StepStatus::Running,
            ..Default::default()
        }];
        save(&data, &rec).unwrap();
        for text in [
            "正在等模型（inflight）",
            "view 0s",
            "读取 src/fixture.rs",
            "#1 · 读取文件 fixture.rs · 过",
            "bash 0s",
            "执行 命令",
            "bash 1s",
            "bash 3s",
            "#1 · 执行命令 cargo test fixture · 过",
            "当前：已确认虚构产物，无需改动。",
        ] {
            on_progress(&data, "fiction-summary", text);
        }
        let mut rec = load(&data, "fiction-summary").unwrap();
        rec.steps[0].status = StepStatus::Done;
        save(&data, &rec).unwrap();
        let disk: TaskRecord = serde_json::from_slice(
            &std::fs::read(dir(&data).join("fiction-summary.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            disk.steps[0].summary,
            "读取 fixture.rs · 过\n执行 cargo test fixture · 过 · 3s\n当前：已确认虚构产物，无需改动。"
        );
        let loaded = load(&data, "fiction-summary").unwrap();
        let shown = view(
            &data,
            &[row("fiction-summary", "task", "inflight", "room")],
            "requester-fiction",
        );
        assert_eq!(disk.steps, loaded.steps);
        assert_eq!(shown[0].steps, loaded.steps);
        assert!(crate::task_cli::render_record(&loaded).contains(&format!(
            "     {}\n",
            loaded.steps[0].summary.replace('\n', "\n     ")
        )));
        // Legacy snapshots are normalized on read without rewriting the archive.
        let mut legacy = disk;
        legacy.steps[0].summary = "正在整理结果中\n#1 · 修改文件 src/fixture.rs · 过".into();
        let path = dir(&data).join("fiction-summary.json");
        let bytes = serde_json::to_vec(&legacy).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            load(&data, "fiction-summary").unwrap().steps[0].summary,
            "修改 fixture.rs · 过"
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn events_attach_to_current_plan_without_changing_its_size() {
        let data = tmp("plan-evidence");
        on_job(&data, &ev("fiction-plan", "", "inflight", "task")).unwrap();
        let items: Vec<_> = ["生成产物", "验证产物"]
            .into_iter()
            .enumerate()
            .map(|(index, title)| Todo {
                id: format!("s{index}"),
                title: title.into(),
                status: if index == 0 {
                    TodoStatus::InProgress
                } else {
                    TodoStatus::Pending
                },
                ..Default::default()
            })
            .collect();
        let plan = on_plan(&data, "fiction-plan", "worker-fiction", &items).unwrap();
        for (action, target, result) in [
            ("读取文件", "fixture.rs", "过"),
            ("修改文件", "fixture.rs", "过"),
            ("执行", "cargo test fixture", "失败"),
        ] {
            record_tool_event(
                &data,
                "fiction-plan",
                action,
                target,
                result,
                "worker-fiction",
            )
            .unwrap();
        }
        on_progress(&data, "fiction-plan", "当前：核对 fixture.rs");
        let record = load(&data, "fiction-plan").unwrap();
        assert_eq!(record.steps.len(), plan.steps.len());
        assert_eq!(record.events.len(), 4);
        assert_eq!(record.events[3].title, "当前：核对 fixture.rs");
        assert_eq!(record.cursor, 1);
        assert_eq!(record.steps[0].status, StepStatus::Running);
        assert!(record.steps[0].summary.contains("修改 fixture.rs · 过"));
        assert!(record.steps[0]
            .summary
            .contains("cargo test fixture · 失败"));
        assert!(record.steps[0].summary.contains("当前：核对 fixture.rs"));
        assert!(record.steps[1].summary.is_empty());
        let shown = view(
            &data,
            &[row("fiction-plan", "task", "inflight", "room")],
            "requester-fiction",
        );
        assert_eq!(shown[0].steps, record.steps);
        let restored = on_job(
            &data,
            &ev("next-fiction", "fiction-plan", "inflight", "task"),
        )
        .unwrap();
        assert_eq!(
            restored.steps, record.steps,
            "hydration must not duplicate evidence"
        );
        on_job(&data, &ev("simple-fiction", "", "inflight", "task")).unwrap();
        record_tool_event(
            &data,
            "simple-fiction",
            "读取文件",
            "fixture.rs",
            "过",
            "worker-fiction",
        )
        .unwrap();
        assert!(load(&data, "simple-fiction").unwrap().steps.is_empty());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn plan_revisions_record_add_remove_and_replace_but_not_status_updates() {
        let data = tmp("plan-revisions");
        on_job(&data, &ev("revision-fiction", "", "inflight", "task")).unwrap();
        let item = |n, title: &str| Todo {
            id: format!("s{n}"),
            n: Some(n),
            title: title.into(),
            ..Default::default()
        };
        let initial = [item(1, "生成产物"), item(2, "核对产物")];
        on_plan(&data, "revision-fiction", "worker-fiction", &initial).unwrap();
        let revised = [
            item(1, "生成产物"),
            item(2, "补充反向用例"),
            item(3, "核对产物"),
        ];
        let added = on_plan(&data, "revision-fiction", "worker-fiction", &revised).unwrap();
        assert_eq!(added.steps.len(), 3);
        assert!(added.steps[0].summary.contains("计划变更：+1 步，原因："));
        assert!(added.steps[0].summary.contains("补充反向用例"));
        let removed = on_plan(
            &data,
            "revision-fiction",
            "worker-fiction",
            &[revised[0].clone(), revised[2].clone()],
        )
        .unwrap();
        assert_eq!(removed.steps.len(), 2);
        assert!(removed.steps[0].summary.contains("计划变更：-1 步，原因："));
        let replaced = [item(1, "生成新产物"), item(3, "核对产物")];
        let changed = on_plan(&data, "revision-fiction", "worker-fiction", &replaced).unwrap();
        assert!(changed.steps[0]
            .summary
            .contains("计划变更：+0 步，原因：第1步：生成新产物"));
        let mut status_only = replaced;
        status_only[0].status = TodoStatus::InProgress;
        let stable = on_plan(&data, "revision-fiction", "worker-fiction", &status_only).unwrap();
        assert_eq!(stable.steps.len(), changed.steps.len());
        assert_eq!(
            read_log(&data, "revision-fiction")
                .iter()
                .filter(|entry| entry["event"] == "plan_change")
                .count(),
            3,
        );
        assert!(stable.steps.last().unwrap().title.starts_with("核对："));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn evidence_checks_complete_pending_steps_and_allow_done_without_manual_ticks() {
        let data = tmp("automatic-step-checks");
        on_job(&data, &ev("verify-fiction", "", "inflight", "task")).unwrap();
        let items: Vec<_> = ["生成产物", "验证产物"]
            .into_iter()
            .map(|title| Todo {
                id: title.into(),
                title: title.into(),
                status: TodoStatus::Completed,
                ..Default::default()
            })
            .collect();
        let mut meta = crate::protocol::PlanMeta {
            acceptance: vec!["产物存在".into(), "验证通过".into()],
            ..Default::default()
        };
        let pending = on_plan_update(
            &data,
            "verify-fiction",
            "worker-fiction",
            Some(&items),
            Some(&meta),
        )
        .unwrap();
        assert!(pending
            .steps
            .iter()
            .all(|step| step.status == StepStatus::Pending));
        meta.acceptance_result = Some(vec![
            AcceptanceResult {
                text: "产物存在".into(),
                result: "pass".into(),
                evidence: "fixture.rs:42".into(),
                step: 1,
            },
            AcceptanceResult {
                text: "验证通过".into(),
                result: "fail".into(),
                evidence: "cargo test fixture: failed".into(),
                step: 2,
            },
        ]);
        let partial =
            on_plan_update(&data, "verify-fiction", "worker-fiction", None, Some(&meta)).unwrap();
        assert_eq!(partial.steps[0].status, StepStatus::Done);
        assert_eq!(partial.steps[1].status, StepStatus::Failed);
        assert_eq!(partial.cursor, 2);
        assert!(completion_error(&partial).is_some());
        let result = &mut meta.acceptance_result.as_mut().unwrap()[1];
        result.result = "pass".into();
        result.evidence = "cargo test fixture: passed".into();
        let checked =
            on_plan_update(&data, "verify-fiction", "worker-fiction", None, Some(&meta)).unwrap();
        assert!(checked
            .steps
            .iter()
            .all(|step| step.status == StepStatus::Done));
        assert_eq!(checked.cursor, 0);
        assert_eq!(completion_error(&checked), None);
        let done = on_job(
            &data,
            &ev("finish-fiction", "verify-fiction", "done", "task"),
        )
        .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.steps.len(), 2);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn completed_steps_keep_first_ended_timestamp_when_checks_recompute() {
        let mut rec = TaskRecord {
            acceptance: vec!["产物存在".into()],
            acceptance_result: vec![crate::protocol::AcceptanceResult {
                text: "产物存在".into(),
                result: "pass".into(),
                evidence: "fixture.rs:42".into(),
                step: 1,
            }],
            steps: vec![TaskStep {
                n: 1,
                started_ms: 1_000,
                ended_ms: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        update_step_checks(&mut rec, 80_000);
        assert_eq!(rec.steps[0].status, StepStatus::Done);
        assert_eq!(rec.steps[0].ended_ms, 80_000);
        update_step_checks(&mut rec, 95_000);
        assert_eq!(rec.steps[0].status, StepStatus::Done);
        assert_eq!(rec.steps[0].ended_ms, 80_000);
    }

    #[test]
    fn terminal_tasks_fill_missing_ended_ms_and_do_not_grow_afterwards() {
        let data = tmp("terminal-step-ended-ms");
        let id = "terminal-step-ended-ms";
        on_job(&data, &ev(id, "", "inflight", "task")).unwrap();
        let mut rec = load(&data, id).unwrap();
        rec.steps = vec![
            TaskStep {
                n: 1,
                status: StepStatus::Running,
                started_ms: 100,
                ended_ms: 0,
                ..Default::default()
            },
            TaskStep {
                n: 2,
                status: StepStatus::Pending,
                started_ms: 200,
                ended_ms: 0,
                ..Default::default()
            },
            TaskStep {
                n: 3,
                status: StepStatus::Done,
                started_ms: 50,
                ended_ms: 300,
                ..Default::default()
            },
        ];
        save(&data, &rec).unwrap();
        let done = on_job(
            &data,
            &JobEvent {
                ts: 500,
                ..ev(id, "", "done", "task")
            },
        )
        .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.steps[0].ended_ms, 500);
        assert_eq!(done.steps[1].ended_ms, 500);
        assert_eq!(done.steps[2].ended_ms, 300);
        let done_again = on_job(
            &data,
            &JobEvent {
                ts: 900,
                ..ev(id, "", "done", "task")
            },
        )
        .unwrap();
        assert_eq!(done_again.steps[0].ended_ms, 500);
        assert_eq!(done_again.steps[1].ended_ms, 500);
        assert_eq!(done_again.steps[2].ended_ms, 300);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn merged_requirements_keep_original_and_survive_plan_updates() {
        let data = tmp("merge-requirements");
        let mut initial = on_job(&data, &ev("task-fiction", "", "inflight", "task")).unwrap();
        initial.acceptance.push("原验收".into());
        save(&data, &initial).unwrap();
        let update = RequirementUpdate {
            source: "round-fiction".into(),
            round: 2,
            text: "新增边界要求".into(),
            acceptance: "边界用例通过".into(),
        };
        let merged = merge_requirement(&data, &initial.id, update.clone()).unwrap();
        assert!(merged.goal.contains(&initial.goal));
        assert!(merged.goal.contains("新增边界要求"));
        assert_eq!(merged.acceptance, ["原验收", "边界用例通过"]);
        let repeated = merge_requirement(&data, &initial.id, update).unwrap();
        assert_eq!(merged, repeated);
        let after = on_plan_update(
            &data,
            &initial.id,
            "worker-fiction",
            None,
            Some(&crate::protocol::PlanMeta {
                goal: "不完整摘要".into(),
                acceptance: vec!["后续验收".into()],
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(after.goal, merged.goal);
        assert_eq!(after.title, "不完整摘要");
        assert_eq!(after.original_request, initial.original_request);
        assert_eq!(after.requirement_updates, merged.requirement_updates);
        assert_eq!(
            view(
                &data,
                &[row(&initial.id, "task", "inflight", "room")],
                "alice"
            )[0]
            .title,
            after.title
        );
        assert_eq!(after.acceptance, ["原验收", "边界用例通过", "后续验收"]);
        for title in ["二次摘要", "连续摘要"] {
            let after = on_plan_update(
                &data,
                &initial.id,
                "worker-fiction",
                None,
                Some(&crate::protocol::PlanMeta {
                    goal: format!("{title}\n仅供展示"),
                    ..Default::default()
                }),
            )
            .unwrap();
            assert_eq!(after.title, title);
            assert_eq!(after.goal, merged.goal);
            assert_eq!(after.original_request, initial.original_request);
            assert_eq!(after.requirement_updates, merged.requirement_updates);
            assert_eq!(after.acceptance.len(), 3);
            assert_eq!(
                view(
                    &data,
                    &[row(&initial.id, "task", "inflight", "room")],
                    "alice"
                )[0]
                .title,
                title
            );
        }
        let repeated_check = merge_requirement(
            &data,
            &initial.id,
            RequirementUpdate {
                source: "another-source".into(),
                round: 3,
                text: "同一验收的补充要求".into(),
                acceptance: "边界用例通过".into(),
            },
        )
        .unwrap();
        assert_eq!(
            repeated_check.acceptance,
            ["原验收", "边界用例通过", "后续验收"]
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn merged_requirement_history_does_not_restore_checks() {
        let data = tmp("merge-history");
        let mut initial = on_job(&data, &ev("task-fiction", "", "inflight", "task")).unwrap();
        initial.acceptance = vec!["原验收".into()];
        initial.requirement_updates.push(RequirementUpdate {
            source: "legacy-source".into(),
            round: 2,
            text: "旧追加要求".into(),
            acceptance: "旧过程摘要".into(),
        });
        save(&data, &initial).unwrap();
        let merged = merge_requirement(
            &data,
            &initial.id,
            RequirementUpdate {
                source: "new-source".into(),
                round: 3,
                text: "只有要求，没有新增验收".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(merged.acceptance, initial.acceptance);
        let after = on_plan_update(
            &data,
            &initial.id,
            "worker-fiction",
            None,
            Some(&crate::protocol::PlanMeta {
                acceptance: vec!["后续验收".into()],
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(after.acceptance, ["原验收", "后续验收"]);
        assert_eq!(after.requirement_updates, merged.requirement_updates);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn similar_requests_match_related_chinese_tasks_only() {
        assert!(similar_request(
            "Current 页面三个点下方要空一行",
            "三个点上下都应该要一行"
        ));
        assert!(!similar_request(
            "Current 页面三个点下方要空一行",
            "修复登录接口超时并补充重试"
        ));
        assert!(!similar_request(
            "first fictional job",
            "second unrelated work"
        ));
        assert!(!similar_request("one", "two"));
    }

    #[test]
    fn requirement_merge_rejects_missing_or_deleted_tasks() {
        let data = tmp("merge-invalid");
        let update = RequirementUpdate {
            text: "新增要求".into(),
            ..Default::default()
        };
        assert!(merge_requirement(&data, "missing-fiction", update.clone()).is_err());
        assert!(merge_requirement(&data, "missing-fiction", RequirementUpdate::default()).is_err());
        let mut record = on_job(&data, &ev("task-fiction", "", "done", "task")).unwrap();
        record.deleted = true;
        save(&data, &record).unwrap();
        let saved = load(&data, &record.id).unwrap();
        assert!(merge_requirement(&data, &record.id, update).is_err());
        assert_eq!(load(&data, &record.id).unwrap(), saved);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn phase_mapping_separates_pause_and_cancel() {
        assert_eq!(
            TaskStatus::from_phase("error", "断线取消"),
            Some(TaskStatus::Paused)
        );
        assert_eq!(
            TaskStatus::from_phase("error", crate::protocol::STOPPED),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(
            TaskStatus::from_phase("error", "x"),
            Some(TaskStatus::Failed)
        );
        assert_eq!(
            TaskStatus::from_phase("accepted", ""),
            Some(TaskStatus::Done)
        );
        assert_eq!(
            TaskStatus::from_phase("cleared", ""),
            Some(TaskStatus::Paused)
        );
    }

    fn row(id: &str, kind: &str, phase: &str, scope: &str) -> super::super::JobRecord {
        super::super::JobRecord {
            submission_id: String::new(),
            id: id.into(),
            from: "alice".into(),
            runner: "max".into(),
            phase: phase.into(),
            snippet: String::new(),
            task: format!("做 {id}"),
            result: String::new(),
            created_ms: 1,
            updated_ms: 1,
            parent: String::new(),
            iter: 1,
            kind: kind.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn terminal_jobs_settle_running_snapshots_and_keep_cleared_tasks_visible() {
        let data = tmp("fiction-terminal-state");
        let id = "fiction-terminal-task";
        on_job(&data, &ev(id, "", "inflight", "managed_task")).unwrap();
        let mut cleared = row("fiction-terminal-child", "managed_task", "cleared", "room");
        cleared.parent = id.into();
        cleared.updated_ms = 20;
        let rows = [row(id, "managed_task", "continue", "room"), cleared];
        let mut rec = load(&data, id).unwrap();
        rec.jobs.push("fiction-terminal-child".into());
        rec.acceptance = vec!["fiction verified outcome".into()];
        save(&data, &rec).unwrap();
        let shown = view(&data, &rows, "alice");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].status, "paused");
        assert_eq!(shown[0].job_id, "fiction-terminal-child");
        assert_eq!(load(&data, id).unwrap().status, TaskStatus::Running);

        let event = ev("fiction-terminal-child", id, "cleared", "managed_task");
        let paused = on_job(&data, &event).unwrap();
        assert_eq!(paused.status, TaskStatus::Paused);
        rec.acceptance_result = vec![AcceptanceResult {
            text: rec.acceptance[0].clone(),
            result: "pass".into(),
            evidence: "fiction test receipt".into(),
            ..Default::default()
        }];
        save(&data, &rec).unwrap();
        assert_eq!(view(&data, &rows, "alice")[0].status, "done");
        assert_eq!(on_job(&data, &event).unwrap().status, TaskStatus::Done);
        assert_eq!(
            on_job(
                &data,
                &JobEvent {
                    result: crate::protocol::STOPPED,
                    ..ev("fiction-terminal-child", id, "error", "managed_task")
                },
            )
            .unwrap()
            .status,
            TaskStatus::Done
        );
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn answered_question_without_confirmation_is_never_empty_blocked() {
        let data = tmp("fiction-answer-state");
        let id = "fiction-device-question";
        let mut rec = on_job(&data, &ev(id, "", "inflight", "managed_task")).unwrap();
        rec.status = TaskStatus::Blocked;
        rec.result = "fiction device answer".into();
        save(&data, &rec).unwrap();
        for phase in ["blocked", "done", "accepted"] {
            let mut answer = row(id, "managed_task", phase, "room");
            answer.result = rec.result.clone();
            let expected = match phase {
                "blocked" => "paused",
                _ => "done",
            };
            assert_eq!(view(&data, &[answer], "alice")[0].status, expected);
        }
        rec.acceptance = vec!["fiction device lookup receipt".into()];
        save(&data, &rec).unwrap();
        let answer = JobEvent {
            result: "fiction device answer",
            ..ev(id, "", "accepted", "managed_task")
        };
        assert_eq!(on_job(&data, &answer).unwrap().status, TaskStatus::Paused);
        assert_eq!(
            view(
                &data,
                &[row(id, "managed_task", "accepted", "room")],
                "alice"
            )[0]
            .status,
            "paused"
        );
        rec.acceptance_result = vec![AcceptanceResult {
            text: rec.acceptance[0].clone(),
            result: "pass".into(),
            evidence: "fiction live lookup receipt".into(),
            ..Default::default()
        }];
        save(&data, &rec).unwrap();
        assert_eq!(on_job(&data, &answer).unwrap().status, TaskStatus::Done);
        let mut orphan = view(
            &data,
            &[row(id, "managed_task", "inflight", "room")],
            "alice",
        )
        .remove(0);
        for status in ["inflight", "running", "continue", "handoff"] {
            orphan.status = status.into();
            assert!(pause_orphan(&mut orphan, false));
            assert_eq!(orphan.status, "paused");
            orphan.status = status.into();
            assert!(!pause_orphan(&mut orphan, true));
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn deleted_task_stays_gone_after_reload_and_is_not_revived() {
        use crate::protocol::TaskAction;
        let data = tmp("delete");
        let put = |id: &str, phase: &str, kind: &str, ts: u64| {
            super::super::persist_meta(
                &data, id, "bob", "max", phase, "目标", "", ts, "", 1, kind, "room", "",
            )
        };
        put("t-done", "done", "task", 10);
        put("t-run", "inflight", "task", 11);
        put("chat-run", "inflight", "", 12);
        save(
            &data,
            &TaskRecord {
                id: "t-done".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let load_view = || {
            let rows = super::super::query(
                &data,
                &super::super::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            view(&data, &rows, "bob")
                .into_iter()
                .map(|t| t.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(load_view().len(), 3);
        // 运行中拒绝；终态 / paused 可删；hub 里还活着也拒绝。
        assert!(super::super::control::check(TaskAction::Delete, "inflight", false).is_err());
        assert!(super::super::control::check(TaskAction::Delete, "queued", false).is_err());
        assert!(super::super::control::check(TaskAction::Delete, "paused", true).is_err());
        for s in ["done", "accepted", "error", "cancelled", "paused"] {
            assert!(
                super::super::control::check(TaskAction::Delete, s, false).is_ok(),
                "{s}"
            );
        }
        // 模拟 hub 删除：链上 cleared + 记录 deleted。
        put("t-done", "cleared", "", 20);
        super::super::control::record(&data, "t-done", TaskAction::Delete, "bob", "t-done")
            .unwrap();
        // kind 为空的 inflight 普通派发清掉后不被补充循环复活。
        put("chat-run", "cleared", "", 21);
        let ids = load_view();
        assert_eq!(ids, vec!["t-run".to_string()], "{ids:?}");
        assert!(load(&data, "t-done").unwrap().deleted);
        assert!(list(&data).iter().all(|r| r.id != "t-done"));
        // 只有 deleted 标记、链上没 cleared，也不显示。
        put("t-x", "done", "task", 30);
        save(
            &data,
            &TaskRecord {
                id: "t-x".into(),
                deleted: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!load_view().contains(&"t-x".to_string()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn view_refreshes_stale_cached_record_before_projecting_deleted_state() {
        let data = tmp("stale-cache-delete");
        super::super::cache::enable(&data);
        super::super::persist_meta(
            &data, "t-stale", "bob", "max", "done", "目标", "", 10, "", 1, "task", "room", "",
        );
        let mut rec = TaskRecord {
            id: "t-stale".into(),
            ..Default::default()
        };
        save(&data, &rec).unwrap();
        let load_view = || {
            let rows = super::super::query(
                &data,
                &super::super::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            view(&data, &rows, "bob")
                .into_iter()
                .map(|task| task.id)
                .collect::<Vec<_>>()
        };
        assert!(load_view().contains(&"t-stale".to_string()));
        rec.deleted = true;
        let bytes = serde_json::to_vec_pretty(&rec).unwrap();
        std::fs::write(dir(&data).join("t-stale.json"), bytes).unwrap();
        assert!(!load_view().contains(&"t-stale".to_string()));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn view_lists_empty_kind_inflight_and_overlays_steps() {
        let data = tmp("view");
        let rows = vec![
            row("chat-run", "", "inflight", "room"),
            row("chat-done", "", "done", "room"),
            row("dm-other", "", "inflight", "dm"),
            row("t-1", "task", "inflight", "room"),
        ];
        on_job(&data, &ev("t-1", "", "inflight", "task")).unwrap();
        on_plan(
            &data,
            "t-1",
            "max",
            &[Todo {
                id: "a".into(),
                title: "a".into(),
                status: TodoStatus::InProgress,
                ..Default::default()
            }],
        )
        .unwrap();
        let tasks = view(&data, &rows, "bob");
        let ids: Vec<_> = tasks.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"chat-run"), "{ids:?}");
        assert!(!ids.contains(&"chat-done"));
        assert!(!ids.contains(&"dm-other"));
        let t = tasks.iter().find(|t| t.id == "t-1").unwrap();
        assert_eq!(
            (t.kind.as_str(), t.cursor, t.steps.len()),
            ("planned", 1, 1)
        );
        let c = tasks.iter().find(|t| t.id == "chat-run").unwrap();
        assert_eq!(c.source, "chat");
    }

    #[test]
    fn titles_follow_repeated_plan_updates_and_survive_step_and_job_updates() {
        let data = tmp("titles");
        let initial = on_job(&data, &ev("titles", "", "inflight", "task")).unwrap();
        let rows = [row("titles", "task", "inflight", "room")];
        for title in ["A", "B", "C"] {
            let goal = format!("\n {title}\n完整目标 ");
            let rec = on_plan_update(
                &data,
                "titles",
                "worker",
                None,
                Some(&crate::protocol::PlanMeta {
                    goal,
                    ..Default::default()
                }),
            )
            .unwrap();
            assert_eq!(rec.title, title);
            assert_eq!(rec.goal, format!("{title}\n完整目标"));
            assert_eq!(rec.original_request, initial.original_request);
            assert_eq!(load(&data, "titles").unwrap(), rec);
            let shown = view(&data, &rows, "alice").remove(0);
            assert_eq!(shown.title, title);
            assert_eq!(shown.goal, rec.goal);
        }
        on_plan(&data, "titles", "worker", &[]).unwrap();
        on_plan_update(
            &data,
            "titles",
            "worker",
            None,
            Some(&crate::protocol::PlanMeta {
                goal: " \n ".into(),
                ..Default::default()
            }),
        )
        .unwrap();
        let rec = on_job(&data, &ev("child", "titles", "done", "task")).unwrap();
        assert_eq!(rec.title, "C");
        assert_eq!(rec.goal, "C\n完整目标");
        assert_eq!(view(&data, &rows, "alice")[0].title, "C");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn legacy_titles_fall_back_without_rewriting_records() {
        let data = tmp("legacy-title");
        let rows = [row("legacy", "task", "inflight", "room")];
        assert_eq!(view(&data, &rows, "alice")[0].title, "做 legacy");
        assert_eq!(
            view(&data, &rows, "alice")[0].context_bytes,
            Some((rows[0].task.len() + rows[0].result.len()) as u64)
        );
        for (title, goal, expected) in [
            ("旧标题", "\n 新目标\n完整正文", "新目标"),
            ("", "新目标", "新目标"),
            ("已存标题", "", "已存标题"),
            ("", "", "做 legacy"),
        ] {
            let rec = TaskRecord {
                id: "legacy".into(),
                title: title.into(),
                goal: goal.into(),
                ..Default::default()
            };
            save(&data, &rec).unwrap();
            assert_eq!(view(&data, &rows, "alice")[0].title, expected);
            assert_eq!(
                view(&data, &rows, "alice")[0].context_bytes,
                Some(crate::jobs::context::measured_bytes(&rec))
            );
            assert_eq!(load(&data, "legacy").unwrap(), rec);
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn view_wip_only_decorates_temporary_titles() {
        let data = tmp("view-wip");
        let mut rows = vec![
            row("chat-queued", "", "queued", "room"),
            row("chat-running", "", "inflight", "room"),
            row("chat-dm", "", "inflight", "dm"),
            row("chat-prefixed", "", "inflight", "room"),
            row("formal-queued", "task", "queued", "room"),
            row("formal-running", "task", "inflight", "room"),
            row("chat-done", "", "done", "room"),
        ];
        rows[3].task = "[WIP] existing".into();
        let tasks = view(&data, &rows, "alice");
        for id in ["chat-queued", "chat-running", "chat-dm"] {
            let task = tasks.iter().find(|task| task.id == id).unwrap();
            assert_eq!(task.title, format!("[WIP] 做 {id}"));
        }
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.id == "chat-prefixed")
                .unwrap()
                .title,
            "[WIP] existing"
        );
        for id in ["formal-queued", "formal-running"] {
            let task = tasks.iter().find(|task| task.id == id).unwrap();
            assert_eq!(task.title, format!("做 {id}"));
        }
        assert!(!tasks.iter().any(|task| task.id == "chat-done"));
        assert_eq!(rows[0].task, "做 chat-queued");
        assert!(list(&data).is_empty());
    }

    #[test]
    fn view_wip_disappears_when_promoted_or_finished() {
        let data = tmp("view-wip-promotion");
        let mut rows = vec![row("chat", "", "inflight", "room")];
        assert_eq!(view(&data, &rows, "alice")[0].title, "[WIP] 做 chat");
        let mut child = row("formal", "task", "inflight", "room");
        child.parent = "chat".into();
        child.updated_ms = 2;
        rows.push(child);
        let tasks = view(&data, &rows, "alice");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "chat");
        assert_eq!(tasks[0].job_id, "formal");
        assert_eq!(tasks[0].title, "做 chat");
        assert_eq!(rows[0].task, "做 chat");

        rows.pop();
        rows[0].phase = "done".into();
        assert!(view(&data, &rows, "alice").is_empty());
    }

    #[test]
    fn orphan_running_becomes_paused_not_error() {
        let data = tmp("orphan");
        let rows = vec![row("t-1", "task", "inflight", "room")];
        on_job(&data, &ev("t-1", "", "inflight", "task")).unwrap();
        let mut tasks = view(&data, &rows, "alice");
        assert!(!pause_orphan(&mut tasks[0], true));
        assert_eq!(tasks[0].status, "inflight");
        assert!(pause_orphan(&mut tasks[0], false));
        assert_eq!(tasks[0].status, "paused");
        assert_eq!(tasks[0].result, ORPHAN_NOTE);
        mark_paused(&data, "t-1");
        assert_eq!(load(&data, "t-1").unwrap().status, TaskStatus::Paused);
        let reopened = view(&data, &rows, "alice");
        assert_eq!(reopened[0].status, "paused");
        assert_eq!(reopened[0].result, ORPHAN_NOTE);
        mark_paused(&data, "t-1");
        assert_eq!(load(&data, "t-1").unwrap().result, ORPHAN_NOTE);
        let mut done = tasks[0].clone();
        done.status = "done".into();
        assert!(!pause_orphan(&mut done, false));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn commit_receipt_marker_updates_sha_and_file_list() {
        let data = tmp("commit-receipt");
        on_job(&data, &ev("commit-receipt", "", "queued", "task")).unwrap();
        let result = "已完成\nRUMI_COMMIT {\"sha\":\"12e20ca73e9087eda08ea9beca1785ba84135558\",\"files\":[\"src/a.rs\",\"src/b.rs\"]}";
        let mut event = ev("commit-receipt", "", "done", "task");
        event.result = result;
        let rec = on_job(&data, &event).unwrap();
        assert_eq!(rec.commit_sha, "12e20ca73e9087eda08ea9beca1785ba84135558");
        assert_eq!(rec.commit_files, vec!["src/a.rs", "src/b.rs"]);

        let mut event = ev("commit-receipt", "", "done", "task");
        event.result = "RUMI_COMMIT {\"sha\":\"bad\",\"files\":[]}";
        let rec = on_job(&data, &event).unwrap();
        assert_eq!(rec.commit_sha, "12e20ca73e9087eda08ea9beca1785ba84135558");
        assert_eq!(rec.commit_files, vec!["src/a.rs", "src/b.rs"]);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn fix_card_completion_requires_commit_message_with_task_id() {
        let mut rec = TaskRecord {
            id: "task-1".into(),
            goal: "【修复卡】".into(),
            commit_sha: "12e20ca".into(),
            commit_files: vec!["src/a.rs".into()],
            ..Default::default()
        };
        rec.commit_message = "fix: summary".into();
        assert!(completion_error(&rec)
            .unwrap()
            .contains("提交信息需包含任务卡号"));
        rec.commit_message = "task-1 fix: summary".into();
        assert_eq!(completion_error(&rec), None);
    }

    #[test]
    fn plan_meta_writes_record_and_done_steps_do_not_regress() {
        use crate::protocol::PlanMeta;
        let data = tmp("meta");
        on_job(&data, &ev("m-1", "", "inflight", "task")).unwrap();
        let meta = PlanMeta {
            goal: "目标G".into(),
            scope: "src/jobs".into(),
            no_go: vec!["不改 CI".into()],
            acceptance: vec!["测试通过".into()],
            ..Default::default()
        };
        // 简单任务：只写内容，不出步骤。
        let rec = on_plan_update(&data, "m-1", "w", None, Some(&meta)).unwrap();
        assert_eq!(
            (rec.goal.as_str(), rec.scope_note.as_str()),
            ("目标G", "src/jobs")
        );
        assert_eq!(rec.acceptance, vec!["测试通过".to_string()]);
        assert!(rec.steps.is_empty() && rec.kind == TaskKind::Simple);
        let step = |n: u32, s: TodoStatus, redo: bool| Todo {
            id: format!("s{n}"),
            n: Some(n),
            title: format!("步{n}"),
            status: s,
            summary: if s == TodoStatus::Completed {
                format!("完成{n}")
            } else {
                String::new()
            },
            redo,
            ..Default::default()
        };
        let first = [
            step(1, TodoStatus::Completed, false),
            step(2, TodoStatus::Completed, false),
            step(3, TodoStatus::InProgress, false),
        ];
        on_plan(&data, "m-1", "w", &first).unwrap();
        // 续跑后 agent 重写：1 标 pending、2 漏掉、3 运行中。
        let again = [
            step(1, TodoStatus::Pending, false),
            step(3, TodoStatus::InProgress, false),
        ];
        let rec = on_plan(&data, "m-1", "w", &again).unwrap();
        let st: Vec<_> = rec.steps.iter().map(|s| (s.n, s.status)).collect();
        assert_eq!(
            st,
            [
                (1, StepStatus::Done),
                (2, StepStatus::Done),
                (3, StepStatus::Running)
            ]
        );
        assert_eq!(rec.steps[0].summary, "完成1");
        assert_eq!(rec.cursor, 3);
        let log = read_log(&data, "m-1");
        assert!(log
            .iter()
            .any(|l| l["event"] == "keep_done" && l["note"].as_str().unwrap().contains("1、2")));
        // 明确 redo 才回退。
        let redo = [
            step(1, TodoStatus::Pending, true),
            step(2, TodoStatus::Completed, false),
        ];
        let rec = on_plan(&data, "m-1", "w", &redo).unwrap();
        assert_eq!(rec.steps[0].status, StepStatus::Pending);
        assert_eq!(rec.cursor, 1);
    }

    #[test]
    fn plan_update_closes_previous_running_step_with_ended_ms() {
        let data = tmp("close-previous-running");
        on_job(&data, &ev("close-previous-running", "", "inflight", "task")).unwrap();
        let step = |n: u32, status: TodoStatus| Todo {
            id: format!("s{n}"),
            n: Some(n),
            title: format!("步{n}"),
            status,
            ..Default::default()
        };
        on_plan(
            &data,
            "close-previous-running",
            "runner-fiction",
            &[
                step(1, TodoStatus::InProgress),
                step(2, TodoStatus::Pending),
            ],
        )
        .unwrap();
        let rec = on_plan(
            &data,
            "close-previous-running",
            "runner-fiction",
            &[
                step(1, TodoStatus::InProgress),
                step(2, TodoStatus::InProgress),
            ],
        )
        .unwrap();
        assert_eq!(
            rec.steps
                .iter()
                .filter(|step| step.status == StepStatus::Running)
                .count(),
            1
        );
        let step1 = rec.steps.iter().find(|step| step.n == 1).unwrap();
        let step2 = rec.steps.iter().find(|step| step.n == 2).unwrap();
        assert_eq!(step1.status, StepStatus::Done);
        assert!(step1.ended_ms > 0);
        assert_eq!(step1.ended_ms, step2.started_ms);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn progress_without_plan_persists_events_and_refreshes_updated_ms() {
        let data = tmp("progress-events");
        on_job(&data, &ev("p-1", "", "inflight", "task")).unwrap();
        let before = load(&data, "p-1").unwrap().updated_ms;
        on_progress(&data, "p-1", "当前：读取文件 src/main.rs");
        let rec = load(&data, "p-1").unwrap();
        assert!(rec.updated_ms >= before);
        assert_eq!(rec.events.len(), 1);
        assert_eq!(rec.events[0].title, "当前：读取文件 src/main.rs");
        assert_eq!(rec.events[0].status, StepStatus::Running);
        assert_eq!(rec.events[0].job_id, "p-1");
    }

    #[test]
    fn aide_wait_tick_progress_does_not_persist_step_or_event() {
        let data = tmp("aide-wait-tick");
        on_job(&data, &ev("w-1", "", "inflight", "task")).unwrap();
        on_progress(&data, "w-1", "AIDE 内建等待 1s");
        on_progress(&data, "w-1", "AIDE 内建等待 2s");
        let rec = load(&data, "w-1").unwrap();
        assert!(rec.events.is_empty());
        assert!(rec.steps.is_empty());
    }

    #[test]
    fn progress_brief_updates_only_three_fields_without_writing_task_log() {
        let data = tmp("brief-progress");
        on_job(&data, &ev("brief-1", "", "queued", "task")).unwrap();
        let before = read_log(&data, "brief-1").len();
        let changed = update_progress_brief(
            &data,
            "brief-1",
            "running",
            "等待 AIDE 会话 fictional-session 返回结果",
            "继续等待",
        )
        .unwrap();
        assert!(changed);
        let rec = load(&data, "brief-1").unwrap();
        assert_eq!(rec.progress_status, "running");
        assert_eq!(
            rec.progress_headline,
            "等待 AIDE 会话 fictional-session 返回结果"
        );
        assert_eq!(rec.progress_conclusion, "继续等待");
        assert!(rec.events.is_empty());
        assert_eq!(read_log(&data, "brief-1").len(), before);
    }

    #[test]
    fn old_record_without_progress_brief_fields_is_readable() {
        let value = serde_json::json!({
            "id":"legacy-fiction",
            "title":"legacy-title",
            "goal":"legacy-goal",
            "status":"running",
            "source":{"kind":"chat","from":"fiction-user","submission_id":""}
        });
        let record: TaskRecord = serde_json::from_value(value).unwrap();
        assert!(record.progress_status.is_empty());
        assert!(record.progress_headline.is_empty());
        assert!(record.progress_conclusion.is_empty());
    }

    #[test]
    fn view_uses_events_when_plan_steps_are_empty() {
        let data = tmp("view-events");
        on_job(&data, &ev("e-1", "", "inflight", "task")).unwrap();
        on_progress(&data, "e-1", "当前：执行命令 cargo test");
        let rows = vec![row("e-1", "task", "inflight", "room")];
        let shown = view(&data, &rows, "alice");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].steps.len(), 1);
        assert_eq!(shown[0].steps[0].title, "当前：执行命令 cargo test");
    }
}
