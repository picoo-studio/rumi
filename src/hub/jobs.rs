//! Hub jobs responsibility.
//! Continue 仅更新任务状态并续派，不向房间发布终态正文或续跑提示。
//! 边界：这里只负责 hub 侧实时派发/调度；派发留档、查询与任务模型在
//! `src/ledger/mod.rs`。
//! 职责分段：排队/抢占、runner 生命周期、任务发布投影。

const DISCONNECTED: &str = "断线取消";
const MAX_SESSION_UPDATES: usize = 2;
const SESSION_UPDATE_GAP: std::time::Duration = std::time::Duration::from_secs(12);
/// 整表任务快照的最小推送间隔。快照即便瘦身过也有几百 KB，逐条进度都推一次会把
/// 广域上行占满，对话只能排在后面。期间只保留最新一份，最终态必发。
const TASK_SNAPSHOT_GAP: std::time::Duration = std::time::Duration::from_secs(5);
/// 终态回报里的失败摘要限长：一行看完，不把执行日志搬进聊天历史。
const REPORT_REASON_CHARS: usize = 80;
/// 判死租约。心跳通道没有发送方，活性只能靠进度行与受理时间，所以按同一个租约判。
const RUNNER_HEARTBEAT_LEASE_MS: u64 = 180_000;
/// 同一张卡因执行端失联自动回排队的上限：超过就留在暂停，避免反复失联反复烧。
const EXECUTION_LOST_REQUEUE_MAX: usize = 2;
/// 失联回收后自动回排队的说明。
const REQUEUE_LOST_NOTE: &str = "执行端失联，已自动回到排队，下一轮接着走";
/// 失联但卡上已有结论：不重跑，只把下一步写清（R-任务卡：每轮要能读出下一步）。
const CONCLUDED_LOST_NOTE: &str =
    "执行端失联；卡上已有结论，未自动排队。下一步是 verify 结案，或说一声续跑";
/// 反复失联或执行者未接通时的停留说明。
const LOST_STAYED_NOTE: &str = "执行端失联；未自动排队（执行者未接通或已回排队 2 次），接上后续跑";
/// 「最近删除」一屏只放这么多条：够翻回误删的那几张，又不至于把一帧拖慢。
const DELETED_TASKS_LIMIT: usize = 20;
use super::*;

/// 同主题合并的结局：没找到唯一同主题卡 / 已并入 / 触到合并上限要另建卡。
enum MergeOutcome {
    AwaitingVerification(String),
    Failed(String),
    NotMerged,
    Merged(String),
    /// 原卡已达 1 次合并上限：新建卡，正文标注不并入原卡。
    Split(String),
}

pub(super) enum StartIndependentOutcome {
    Created {
        task_id: String,
        dispatch_id: Option<String>,
    },
    Reused {
        task_id: String,
        phase: &'static str,
    },
}

struct TaskJobView {
    runner: String,
    device: String,
    priority: i32,
    resources: Vec<String>,
    waiting: Option<String>,
    queue_order: u64,
}

struct TaskPublication {
    data: PathBuf,
    person: String,
    out: Outbox,
    packed: bool,
    jobs: HashMap<String, TaskJobView>,
    active: HashMap<String, String>,
    pool: rumi_core::protocol::TaskPool,
}

impl TaskPublication {
    fn message(&self) -> Result<ServerMsg, String> {
        let mut archived = HashMap::new();
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut tasks = crate::ledger::task::view(&self.data, &rows, &self.person);
        for task in &mut tasks {
            if task.status == "blocked"
                && crate::ledger::task::load(&self.data, &task.id)
                    .is_some_and(|record| record.awaiting_receipt_review())
            {
                task.queue_order = 0;
                continue;
            }
            if let Some(id) = self.active.get(&task.id) {
                task.job_id = id.clone();
                task.runner = self.jobs[id].runner.clone();
                task.status = "inflight".into();
            }
            if let Some(job) = self.jobs.get(&task.job_id) {
                task.execution_device = job.device.clone();
                task.priority = job.priority;
                task.resources = job.resources.clone();
                if let Some(waiting) = &job.waiting {
                    task.result = waiting.clone();
                }
                task.queue_order = job.queue_order;
            } else {
                task.queue_order = 0;
            }
            task.todos = crate::ledger::load_plan(&self.data, &task.job_id);
            crate::ledger::task::pause_orphan(task, self.jobs.contains_key(&task.job_id));
            apply_missing_assignee(&self.data, task, &mut archived);
        }
        if self.packed {
            slim_ended_detail(&mut tasks);
        }
        let pool = Some(self.pool.clone());
        if self.packed {
            if let Some(payload) = rumi_core::protocol::pack_tasks(&tasks, &pool)? {
                return Ok(ServerMsg::TasksPacked { payload });
            }
        }
        Ok(ServerMsg::Tasks { tasks, pool })
    }
}

type PendingPublication = Arc<StdMutex<Option<TaskPublication>>>;

/// 已结案的卡：列表里只要摘要，详情按需再拉。
fn ended_status(status: &str) -> bool {
    matches!(status, "done" | "cancelled" | "failed" | "not_executed")
}

/// 压缩订阅的是新客户端：列表快照只带摘要。结案卡的详情字段（`steps` 一项就占历史卡的
/// 七成体积）不跟着每条进度重发，打开详情时再按需取 [`ClientMsg::TaskDetail`]。
fn slim_ended_detail(tasks: &mut [rumi_core::protocol::Task]) {
    for task in tasks.iter_mut().filter(|task| ended_status(&task.status)) {
        task.steps = Vec::new();
        task.goal.clear();
        task.scope_note.clear();
        task.no_go.clear();
        task.acceptance.clear();
        task.acceptance_result.clear();
    }
}

fn queued_waiting_from_status(status: &str) -> Option<String> {
    let marker = "（排队中：";
    let (_, rest) = status.split_once(marker)?;
    Some(rest.trim_end_matches('）').to_string())
}

fn apply_missing_assignee(
    data: &std::path::Path,
    task: &mut rumi_core::protocol::Task,
    archived: &mut HashMap<String, bool>,
) {
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return;
    }
    let archived = *archived
        .entry(task.runner.clone())
        .or_insert_with(|| crate::executor::is_archived_name(data, &task.runner));
    if !archived {
        return;
    }
    let marker = crate::ledger::task::MISSING_ASSIGNEE;
    if task.result.contains(marker) {
        return;
    }
    let waiting = task.result.contains("执行者不")
        || task.result.contains("等待执行者")
        || task.result.starts_with("排队：")
        || task.result.trim().is_empty();
    task.result = if waiting {
        if task.status == "queued" && !task.result.starts_with("排队：") {
            format!("排队：{marker}")
        } else if task.result.starts_with("排队：") {
            format!("排队：{marker}")
        } else {
            marker.to_string()
        }
    } else {
        format!(
            "{}
{marker}",
            task.result.trim()
        )
    };
}

fn queue_task_publication(snapshot: TaskPublication) {
    struct PublicationGuard {
        pending: &'static StdMutex<HashMap<usize, PendingPublication>>,
        key: usize,
        slot: PendingPublication,
    }

    impl Drop for PublicationGuard {
        fn drop(&mut self) {
            let mut entries = self.pending.lock().unwrap();
            if entries
                .get(&self.key)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.slot))
            {
                entries.remove(&self.key);
            }
        }
    }

    static PENDING: std::sync::OnceLock<StdMutex<HashMap<usize, PendingPublication>>> =
        std::sync::OnceLock::new();
    let pending = PENDING.get_or_init(StdMutex::default);
    let key = Arc::as_ptr(&snapshot.out.inner) as usize;
    let mut entries = pending.lock().unwrap();
    if let Some(slot) = entries.get(&key) {
        *slot.lock().unwrap() = Some(snapshot);
        return;
    }
    let slot = Arc::new(StdMutex::new(Some(snapshot)));
    entries.insert(key, slot.clone());
    drop(entries);
    // Runtime shutdown must not leave a coalescing slot with no publisher.
    let guard = PublicationGuard {
        pending,
        key,
        slot: slot.clone(),
    };
    tokio::spawn(async move {
        let _guard = guard;
        loop {
            let snapshot = { slot.lock().unwrap().take() };
            if let Some(snapshot) = snapshot {
                let sent = tokio::task::spawn_blocking(move || match snapshot.message() {
                    Ok(message) => match deliver_if_changed(&snapshot.out, &message) {
                        Ok(sent) => sent,
                        Err(error) => {
                            crate::log_err_here(&format!("任务列表发布失败：{error}"));
                            false
                        }
                    },
                    Err(error) => {
                        crate::log_err_here(&format!("任务列表编码失败：{error}"));
                        false
                    }
                })
                .await
                .unwrap_or(false);
                // 没变化的那份不占带宽，也就不必等；真发出去一份再按间隔歇。
                if sent {
                    tokio::time::sleep(TASK_SNAPSHOT_GAP).await;
                }
            }
            let entries = pending.lock().unwrap();
            let more = { slot.lock().unwrap().is_some() };
            if !more {
                let mut entries = entries;
                entries.remove(&key);
                break;
            }
            drop(entries);
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
        }
    });
}

fn disconnect_pause_note(job: &Job, ts: u64) -> String {
    let device = if job.execution_device.trim().is_empty() {
        "未知设备"
    } else {
        job.execution_device.trim()
    };
    format!(
        "{}（断线设备：{}；时间戳：{}）",
        crate::ledger::task::DISCONNECT_NOTE,
        device,
        ts
    )
}

/// 执行失败的可见原因：用错误首行，别退回笼统措辞。
fn failure_reason(full: &str, fallback: &str) -> String {
    let line = crate::first_line(full);
    if line.is_empty() {
        fallback.to_string()
    } else {
        crate::clip_head(line, 200)
    }
}

/// 在历史里找到同 id 的发言，标成 `assign` 并写上卡号；返回重投需要的字段。
fn retag_in<'a, I>(
    items: I,
    id: &str,
    card_id: &str,
    mark: &str,
) -> Option<(String, String, Option<String>, u64, String)>
where
    I: Iterator<Item = &'a mut Hist>,
{
    for item in items {
        if let Hist::Msg {
            id: key,
            tag,
            task_id,
            text,
            from,
            to,
            ts,
            ..
        } = item
        {
            if key == id {
                // 已经是这颗卡：不重复重投。
                if *task_id == card_id
                    && (*tag == rumi_core::protocol::TAG_ASSIGN
                        || *tag == rumi_core::protocol::TAG_RELAY)
                {
                    return None;
                }
                // 派发行保持 `relay`：换成 `assign` 会被当成发起人自己说的话。
                if *tag != rumi_core::protocol::TAG_RELAY {
                    *tag = mark.to_string();
                }
                *task_id = card_id.to_string();
                return Some((text.clone(), from.clone(), to.clone(), *ts, tag.clone()));
            }
        }
    }
    None
}

/// 统计只落在交互 lane（会话与前台对话）的记录上；后台 lane 归任务卡管。
fn interactive_turn(job: &Job) -> Option<rumi_core::protocol::TurnStats> {
    if job.background() {
        return None;
    }
    job.turn
}

pub(super) enum LaunchResult {
    Handled,
    Blocked,
    QueueWriteFailed,
}

fn local_chat_event(job_id: &str, ev: crate::agent::llm::Ev) -> Option<LocalJobEvent> {
    match ev {
        crate::agent::llm::Ev::Status(text) => Some(LocalJobEvent::Prog {
            job_id: job_id.into(),
            phase: Phase::Thinking,
            text,
            gateway_diag: None,
        }),
        crate::agent::llm::Ev::Milestone(text) => Some(LocalJobEvent::Prog {
            job_id: job_id.into(),
            phase: Phase::Note,
            text,
            gateway_diag: None,
        }),
        crate::agent::llm::Ev::Delta(text) => Some(LocalJobEvent::Prog {
            job_id: job_id.into(),
            phase: Phase::Streaming,
            text,
            gateway_diag: None,
        }),
        crate::agent::llm::Ev::Replace(text) => Some(LocalJobEvent::Prog {
            job_id: job_id.into(),
            phase: Phase::Replace,
            text,
            gateway_diag: None,
        }),
        crate::agent::llm::Ev::Execution(state) => {
            serde_json::to_string(&state)
                .ok()
                .map(|text| LocalJobEvent::Prog {
                    job_id: job_id.into(),
                    phase: Phase::Pulse,
                    text,
                    gateway_diag: None,
                })
        }

        crate::agent::llm::Ev::TurnStats(stats) => {
            Some(LocalJobEvent::Client(ClientMsg::TurnStats {
                job_id: job_id.into(),
                stats,
            }))
        }
        crate::agent::llm::Ev::ToolEvent {
            action,
            target,
            result,
        } => Some(LocalJobEvent::TaskEvent {
            job_id: job_id.into(),
            action,
            target,
            result,
        }),
        crate::agent::llm::Ev::ReviewReceipt(receipt) => Some(LocalJobEvent::ReviewReceipt {
            job_id: job_id.into(),
            receipt,
        }),
        _ => None,
    }
}

pub(super) async fn forward_local_chat(
    job_id: &str,
    mut events: mpsc::Receiver<crate::agent::llm::Ev>,
    tx: &mpsc::UnboundedSender<LocalJobEvent>,
) {
    let mut updates = Vec::new();
    let mut last_update: Option<tokio::time::Instant> = None;
    while let Some(event) = events.recv().await {
        let event = match event {
            crate::agent::llm::Ev::SessionProgress(text) => {
                if updates.len() >= MAX_SESSION_UPDATES
                    || updates.contains(&text)
                    || last_update.is_some_and(|at| at.elapsed() < SESSION_UPDATE_GAP)
                {
                    continue;
                }
                updates.push(text.clone());
                last_update = Some(tokio::time::Instant::now());
                Some(LocalJobEvent::SessionUpdate {
                    job_id: job_id.into(),
                    text,
                })
            }
            other => local_chat_event(job_id, other),
        };
        if event.is_some_and(|event| tx.send(event).is_err()) {
            return;
        }
    }
}

fn current_receipt_review(
    data: &Path,
    review: &ReceiptReview,
) -> Option<crate::ledger::task::TaskRecord> {
    use crate::ledger::task::{self, TaskStatus};
    task::load(data, &review.task_id).filter(|record| {
        !record.deleted
            && !record.closed_off()
            && record.status == TaskStatus::Paused
            && record.confirmation.is_none()
            && record.awaiting_receipt_review()
            && record.receipt_ref().as_ref() == Some(&review.receipt)
            && record.acceptance == review.checks
            && !readable_receipt_checks(record).is_empty()
    })
}

fn readable_receipt_checks(record: &crate::ledger::task::TaskRecord) -> Vec<String> {
    record
        .current_acceptance_checks()
        .into_iter()
        .filter(|result| {
            result.result == "unverified" && independent_evidence_gap(&result.text).is_none()
        })
        .map(|result| result.text)
        .collect()
}

fn git_zero_match_checks(record: &crate::ledger::task::TaskRecord) -> Vec<(String, String)> {
    if !record
        .dispatch_spec
        .as_ref()
        .is_some_and(|spec| spec.output.reference.starts_with("worktree:"))
    {
        return Vec::new();
    }
    readable_receipt_checks(record)
        .into_iter()
        .filter_map(|check| {
            if !explicit_worktree_search(&check) {
                return None;
            }
            let literal = zero_match_literal(&check)?;
            let literal = literal.to_owned();
            Some((check, literal))
        })
        .collect()
}

async fn run_git_zero_match_checks(
    output: &Path,
    checks: Vec<(String, String)>,
) -> Vec<rumi_core::protocol::AcceptanceResult> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut results = Vec::with_capacity(checks.len());
    for (text, literal) in checks {
        let mut git = tokio::process::Command::new("git");
        git.current_dir(output).kill_on_drop(true).args([
            "--no-pager",
            "grep",
            "--quiet",
            "--fixed-strings",
            "--no-textconv",
            "--untracked",
            "--no-exclude-standard",
            "-e",
            &literal,
            "--",
            ".",
        ]);
        let (result, evidence) = match tokio::time::timeout_at(deadline, git.output()).await {
            Ok(Ok(run)) if run.status.success() => (
                "fail",
                format!("Hub 在本卡 worktree（含隐藏和忽略文件）找到 {literal:?}。"),
            ),
            Ok(Ok(run)) if run.status.code() == Some(1) && run.stderr.is_empty() => (
                "pass",
                format!("Hub 在本卡 worktree（含隐藏和忽略文件）检索 {literal:?}，零命中。"),
            ),
            Ok(Ok(run)) => (
                "unverified",
                format!("Git 全仓检索异常退出（{}）；不能判作零命中。", run.status),
            ),
            Ok(Err(error)) => ("unverified", format!("无法执行 Git 全仓检索：{error}。")),
            Err(_) => ("unverified", "Git 全仓检索超时；不能判作零命中。".into()),
        };
        results.push(rumi_core::protocol::AcceptanceResult {
            text,
            result: result.into(),
            evidence,
            step: 0,
        });
    }
    results
}

fn local_review_output(
    data: &Path,
    record: &crate::ledger::task::TaskRecord,
) -> Result<PathBuf, String> {
    local_review_output_from(&crate::agent::llm::cwd(), data, record)
}

fn review_worktree(data: &Path, record: &crate::ledger::task::TaskRecord) -> Option<PathBuf> {
    if !readable_receipt_checks(record)
        .iter()
        .any(|check| explicit_worktree_search(check))
    {
        return None;
    }
    record
        .dispatch_spec
        .as_ref()
        .filter(|spec| spec.output.reference.starts_with("worktree:"))?;
    crate::repo_policy::registered_worktree_output(
        &crate::agent::llm::cwd(),
        data,
        &record.id,
        Path::new("."),
    )
}

fn ledger_review_targets(
    record: &crate::ledger::task::TaskRecord,
) -> Result<Option<std::collections::HashSet<String>>, String> {
    match &record.dispatch_spec {
        Some(spec) => crate::ledger::task::ledger_targets(&spec.output.reference),
        None => Ok(None),
    }
}

const MISSING_REVIEW_OUTPUT: &str =
    "Hub 找不到本地交付物，请核对交付位置，或补交可独立回读的产物坐标；不必重跑。";

/// 两类读侧失败给可区分的文案：坐标写法不对要列出回落后的登记根；
/// 路径写法正确但产物缺失则明说缺失，不引导去改坐标写法。
fn review_output_error(error: crate::repo_policy::WorktreeOutputError) -> String {
    use crate::repo_policy::WorktreeOutputError;
    match error {
        WorktreeOutputError::MissingOutput => format!(
            "Hub 找不到本地交付物：交付路径写法正确，但产物缺失或越出本卡 worktree；\
             请核对交付位置，或补交可独立回读的产物坐标；不必重跑。"
        ),
        WorktreeOutputError::FallbackRootUnavailable { root } => {
            let root = root
                .map(|root| format!(" {}", root.display()))
                .unwrap_or_else(|| "（未能定位登记根）".into());
            format!(
                "Hub 找不到本地交付物：交付坐标不是可用路径写法，已回落到本卡登记 worktree 根{root}，\
                 但该根当前不可读；请核对 worktree 登记是否仍在，或补交可独立回读的产物坐标；不必重跑。"
            )
        }
    }
}

fn local_review_output_from(
    cwd: &Path,
    data: &Path,
    record: &crate::ledger::task::TaskRecord,
) -> Result<PathBuf, String> {
    let reference = &record
        .dispatch_spec
        .as_ref()
        .ok_or(MISSING_REVIEW_OUTPUT)?
        .output
        .reference;
    if reference.trim().is_empty() {
        return Err(MISSING_REVIEW_OUTPUT.into());
    }
    let lenient = || {
        crate::repo_policy::registered_worktree_output_lenient(cwd, data, &record.id, reference)
            .map_err(review_output_error)
    };
    let output = if let Some(relative) = reference.strip_prefix("worktree:") {
        crate::repo_policy::registered_worktree_output_lenient(cwd, data, &record.id, relative)
            .map_err(review_output_error)?
    } else if Path::new(reference).is_absolute() {
        // 绝对路径产物真实存在时仍按原坐标读；不存在则视为不可用写法，回落到登记根。
        match Path::new(reference).canonicalize() {
            Ok(path) => path,
            Err(_) => lenient()?,
        }
    } else {
        lenient()?
    };
    let meta = output.metadata().map_err(|_| MISSING_REVIEW_OUTPUT)?;
    if meta.is_file() || meta.is_dir() {
        Ok(output)
    } else {
        Err(MISSING_REVIEW_OUTPUT.into())
    }
}

/// 诊断→修复等交接：把 dispatch.input.reference 指向的本地产物正文带进任务上下文，
/// 不只给一个路径，免得下一棒还要自己回读。仅读文件，截断到 8000 字。
fn dispatch_input_excerpt(data: &Path, record: &crate::ledger::task::TaskRecord) -> Option<String> {
    let reference = record.dispatch_spec.as_ref()?.input.reference.trim();
    if reference.is_empty()
        || reference.starts_with("ledger:")
        || reference.starts_with("inline:")
    {
        return None;
    }
    let cwd = crate::agent::llm::cwd();
    let path = Path::new(reference);
    let resolved = if let Some(relative) = reference.strip_prefix("worktree:") {
        crate::repo_policy::registered_worktree_output(&cwd, data, &record.id, Path::new(relative))?
    } else if path.is_relative() {
        crate::repo_policy::registered_worktree_output(&cwd, data, &record.id, path)
            .or_else(|| cwd.join(path).canonicalize().ok())?
    } else {
        path.canonicalize().ok()?
    };
    if !resolved.is_file() {
        return None;
    }
    let body = std::fs::read_to_string(&resolved).ok()?;
    let body = body.trim();
    (!body.is_empty()).then(|| crate::clip_head(body, 8_000))
}

fn same_submission_contract(
    record: &crate::ledger::task::TaskRecord,
    flags: Option<&AskFlags>,
) -> bool {
    record.dispatch_spec.as_ref() == flags.and_then(|flags| flags.create_spec.as_ref())
        && record.depends_on == flags.map_or(&[][..], |flags| flags.depends_on.as_slice())
        && record.resources == flags.map_or(&[][..], |flags| flags.resources.as_slice())
        && flags.is_none_or(|flags| {
            record.priority == flags.priority
                && flags
                    .create_acceptance
                    .as_ref()
                    .is_none_or(|checks| &record.acceptance == checks)
        })
}

impl Inner {
    fn execution_device_of<'a>(&'a self, job: &'a Job) -> &'a str {
        if job.execution_device.trim().is_empty() {
            self.seats
                .get(&job.host)
                .map_or("", |seat| seat.device.as_str())
        } else {
            &job.execution_device
        }
    }

    fn task_inflight_alive(&self, task_id: &str, device: Option<&str>) -> bool {
        self.jobs.values().any(|job| {
            !interactive(&self.data, job)
                && card_owner(&self.data, job).as_deref() == Some(task_id)
                && device.is_none_or(|want| self.execution_device_of(job) == want)
        })
    }

    fn hold_task_queue(&mut self, task_id: &str) -> bool {
        let mut changed = false;
        for job in self.jobs.values_mut() {
            if job.life != Life::Queued
                || interactive(&self.data, job)
                || job.held
                || card_owner(&self.data, job).as_deref() != Some(task_id)
            {
                continue;
            }
            job.held = true;
            changed = true;
        }
        changed
    }

    fn latest_row_ts(&self, job_id: &str) -> Option<u64> {
        crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: Some(job_id.to_string()),
                limit: 1,
            },
        )
        .into_iter()
        .next()
        .map(|row| row.updated_ms)
    }

    fn latest_liveness_ts(&self, job: &Job) -> u64 {
        let progress = self.latest_row_ts(&job.id).unwrap_or(0);
        progress.max(job.heartbeat_ms).max(job.accepted_ms)
    }

    pub(super) fn reconcile_running_task_liveness(
        &mut self,
        device: Option<&str>,
        now: u64,
    ) -> bool {
        let stale_inflight: Vec<String> = self
            .jobs
            .values()
            .filter(|job| {
                // 交互线（前台/对话）独占一条 lane：它不判死，后面所有对话永远显示
                // 「等待对话任务 X」。所以判死必须覆盖 lane；有卡的一律算在内，
                // 后台仍只覆盖 task/managed。
                let lane = job.foreground || job.chat || carded(&self.data, job);
                if job.life != Life::Inflight || (!lane && !(job.task || job.managed)) {
                    return false;
                }
                device.is_none_or(|want| self.execution_device_of(job) == want)
                    && now.saturating_sub(self.latest_liveness_ts(job)) > RUNNER_HEARTBEAT_LEASE_MS
            })
            .map(|job| job.id.clone())
            .collect();

        let mut changed = false;
        let mut queue_changed = false;
        // 本轮刚回排队的卡：第二个循环（记录说 Running 但没有 job）不能再把它们按回 paused，
        // 那份快照取自本轮开始前，看到的还是失联前的状态。
        let mut requeued_tasks: Vec<String> = Vec::new();
        for job_id in stale_inflight {
            let Some(job) = self.jobs.remove(&job_id) else {
                continue;
            };
            let note = match card_owner(&self.data, &job) {
                // 卡片去向由 settle 决定；archive 只写 job 行，免得归档说明盖掉卡片上的去向。
                Some(task_id) => {
                    queue_changed |= self.hold_task_queue(&task_id);
                    let (queued, note) = self.settle_lost_task(&task_id, &mut requeued_tasks);
                    queue_changed |= queued;
                    self.archive_card(&job, "paused", &note, false, None);
                    changed = true;
                    continue;
                }
                None => crate::ledger::task::EXECUTION_LOST_NOTE,
            };
            self.archive(&job, "paused", note);
            changed = true;
        }

        let records = crate::ledger::task::matching(&self.data, |record| {
            !record.deleted && record.status == crate::ledger::task::TaskStatus::Running
        });
        for record in records {
            if requeued_tasks.iter().any(|id| id == &record.id) {
                continue;
            }
            if let Some(want) = device {
                if record.execution_device.trim() != want {
                    continue;
                }
            }
            if !record.pending.is_empty() || self.task_inflight_alive(&record.id, device) {
                continue;
            }
            if crate::ledger::task::mark_paused_with_reason(
                &self.data,
                &record.id,
                crate::ledger::task::EXECUTION_LOST_NOTE,
            ) {
                queue_changed |= self.hold_task_queue(&record.id);
                changed = true;
            }
        }
        if queue_changed {
            if let Err(error) = self.save_queue() {
                crate::log_err(
                    &self.data,
                    &format!("孤儿任务暂停后队列持久化失败：{error}"),
                );
            }
        }
        changed
    }

    /// 判死一条 job 之后卡片去哪，按「谁是决策者」排三种去向，返回（是否动了队列, 归档用说明）：
    /// 用户手动暂停的不动；卡上已有结论的不重跑、只写清下一步；其余回排队接着走。
    fn settle_lost_task(
        &mut self,
        task_id: &str,
        requeued_tasks: &mut Vec<String>,
    ) -> (bool, String) {
        use crate::ledger::task::{self, TaskStatus, EXECUTION_LOST_NOTE};
        use crate::ledger::task_fold;
        let Some(mut rec) = task::load(&self.data, task_id) else {
            return (false, EXECUTION_LOST_NOTE.to_string());
        };
        if rec.pause_req {
            // 手动暂停：卡片文案是用户暂停时留的那句，不要盖成「执行端失联」。
            return (false, rec.result.clone());
        }
        if !matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            return (false, EXECUTION_LOST_NOTE.to_string());
        }
        if card_concluded(&rec) {
            rec.status = TaskStatus::Paused;
            rec.result = task_fold::with_note(&rec.result, CONCLUDED_LOST_NOTE);
            rec.updated_ms = now_ms();
            let _ = task::save(&self.data, &rec);
            return (false, CONCLUDED_LOST_NOTE.to_string());
        }
        let attempts = task::read_log(&self.data, task_id)
            .iter()
            .filter(|line| line["event"] == "requeue_lost")
            .count();
        let runner = rec.runner.clone();
        let who = rec.source.from.clone();
        let requeued = if attempts >= EXECUTION_LOST_REQUEUE_MAX
            || runner.trim().is_empty()
            || self.runner_host(&runner).is_none()
        {
            None
        } else {
            // 先把卡片落成排队，再派 job：反过来的话，派发引发的调度会看到
            // 「卡片还在跑、却没有活着的 job」，又把它按回 paused。
            rec.status = TaskStatus::Queued;
            rec.pause_req = false;
            rec.result = task_fold::with_note(&rec.result, REQUEUE_LOST_NOTE);
            rec.updated_ms = now_ms();
            if task::save(&self.data, &rec).is_err() {
                None
            } else {
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = rec.jobs.last().cloned().unwrap_or_else(|| rec.id.clone());
                flags.goal = Some(rec.goal.clone());
                flags.priority = rec.priority;
                flags.resources = rec.resources.clone();
                flags.depends_on = rec.depends_on.clone();
                flags.edit = self.edit_granted(&who, &runner);
                let scope = if rec.scope == "dm" {
                    Scope::Dm
                } else {
                    Scope::Room
                };
                let peer = (scope == Scope::Dm).then(|| runner.clone());
                let text = crate::ledger::control::resume_prompt(
                    &rec.id,
                    &rec.goal,
                    &rec.result,
                    Some(&rec),
                );
                self.assign(&runner, scope, &who, peer, text, flags)
            }
        };
        let Some(job_id) = requeued else {
            rec.status = TaskStatus::Paused;
            rec.result = task_fold::with_note(&rec.result, LOST_STAYED_NOTE);
            rec.updated_ms = now_ms();
            let _ = task::save(&self.data, &rec);
            return (false, LOST_STAYED_NOTE.to_string());
        };
        requeued_tasks.push(task_id.to_string());
        task::append_log(
            &self.data,
            task_id,
            "requeue_lost",
            None,
            &job_id,
            REQUEUE_LOST_NOTE,
        );
        (true, REQUEUE_LOST_NOTE.to_string())
    }
}

/// 卡上是否已有可核对的结论：验收结论、步骤全完成，或结果正文不是失联/断线说明。
fn card_concluded(rec: &crate::ledger::task::TaskRecord) -> bool {
    use crate::ledger::task::{StepStatus, DISCONNECT_NOTE, EXECUTION_LOST_NOTE, ORPHAN_NOTE};
    if !rec.acceptance_result.is_empty() {
        return true;
    }
    if !rec.steps.is_empty()
        && rec
            .steps
            .iter()
            .all(|step| matches!(step.status, StepStatus::Done | StepStatus::Skipped))
    {
        return true;
    }
    let result = rec.result.trim();
    !result.is_empty()
        && ![EXECUTION_LOST_NOTE, DISCONNECT_NOTE, ORPHAN_NOTE]
            .iter()
            .any(|note| result == *note)
}

/// 只在 hub 启动后做一次。不可放进每次 settle/cron：会全量拉取 job 档案并在任务视图里走根节点，单线程运行时被占满后新登录全部超时。
pub(super) fn project_paused_task_jobs(data: &std::path::Path) {
    let rows = crate::ledger::query(
        data,
        &crate::ledger::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    if rows.is_empty() {
        return;
    }
    let records = crate::ledger::task::matching(data, |record| {
        !record.deleted && record.status == crate::ledger::task::TaskStatus::Paused
    });
    if records.is_empty() {
        return;
    }
    let ids: HashSet<_> = records
        .iter()
        .filter(|record| !record.source.from.trim().is_empty())
        .map(|record| record.id.as_str())
        .collect();
    if ids.is_empty() {
        return;
    }
    let views: HashMap<_, _> =
        crate::ledger::task::paused_recovery_views(data, &rows, |id| ids.contains(id))
            .into_iter()
            .map(|task| (task.id.clone(), task))
            .collect();
    let mut jobs = HashMap::with_capacity(rows.len());
    for row in &rows {
        jobs.entry(row.id.as_str()).or_insert(row);
    }
    for record in records {
        let person = record.source.from.trim();
        if person.is_empty() {
            continue;
        }
        let Some(task) = views.get(&record.id) else {
            continue;
        };
        // The unscoped projection puts the original runner in `peer`.
        if task.scope == Scope::Dm && task.from != person && task.peer.as_deref() != Some(person) {
            continue;
        }
        let Some(row) = jobs.get(task.job_id.as_str()) else {
            continue;
        };
        if !crate::ledger::is_unfinished_task_phase(&row.phase) {
            continue;
        }
        let result = if record.result.trim().is_empty() {
            crate::ledger::task::ORPHAN_NOTE.to_string()
        } else {
            record.result.clone()
        };
        crate::ledger::persist_meta(
            data,
            &row.id,
            &row.from,
            &row.runner,
            "paused",
            &row.task,
            &result,
            now_ms(),
            &row.parent,
            &row.kind,
            &row.scope,
            &row.submission_id,
        );
    }
}

impl Inner {
    pub(super) fn status_event(job: &Job) -> ServerMsg {
        ServerMsg::Prog {
            job_id: job.id.clone(),
            scope: job.scope,
            asker: job.asker.clone(),
            runner: shown_runner(job),
            to: job.to.clone(),
            phase: Phase::Thinking,
            text: job.status.clone(),
            ts: now_ms(),
            gateway_diag: None,
            details: None,
            tag: String::new(),
            task_id: String::new(),
        }
    }

    pub(super) fn update_status(&mut self, id: &str, text: String) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        job.status = text;
        if job.cron_only() {
            return;
        }
        let msg = Self::status_event(job);
        let watch = job.watch.clone();
        self.relay_prog(&msg, watch.as_deref());
    }

    fn send_job_cancel(&mut self, host: &str, job_id: String) {
        if host == HUB_CHAT_HOST {
            if let Some(cancel) = self.local_job_cancels.get(&job_id) {
                let _ = cancel.send(true);
            }
            return;
        }
        self.send_to(host, &ServerMsg::Cancel { job_id });
    }

    fn launch_local_chat(&mut self, job_id: &str, text: String, images: Vec<Image>) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.local_job_cancels.insert(job.id.clone(), cancel_tx);
        let asker = job.asker.clone();
        let runner = job.runner.clone();
        let scope = job.scope;
        let to = job.to.clone();
        let id = job.id.clone();
        let local_device = job.execution_device.clone();
        let event_tx = self.local_job_tx.clone();
        let review = job.receipt_review.clone();
        let session_mcp = self.session_mcp_granted(&asker);
        if !session_mcp {
            crate::log_err(
                &self.data,
                &format!("会话 MCP 未挂载：asker {asker} 既不是工作空间主人，也不是授权编辑者"),
            );
        }
        let executor_task_lookup: crate::agent::tools::task_read::TaskLookup = {
            let event_tx = event_tx.clone();
            let job_id = id.clone();
            std::sync::Arc::new(move |channel| {
                let event_tx = event_tx.clone();
                let job_id = job_id.clone();
                Box::pin(async move {
                    let (reply, tasks) = tokio::sync::oneshot::channel();
                    event_tx
                        .send(LocalJobEvent::ExecutorTasks {
                            job_id,
                            channel,
                            reply,
                        })
                        .map_err(|_| "Hub 无法接收执行器任务查询")?;
                    tasks
                        .await
                        .map_err(|_| "Hub 无法为当前会话查询执行器任务".into())
                })
            })
        };
        let session_key = if review.is_some() {
            format!("bg-receipt-review-{id}")
        } else {
            crate::agent::rig_memory::history_key(scope, &asker, to.as_deref(), &runner)
        };
        let data = self.data.clone();
        tokio::spawn(async move {
            let text = if let Some(review) = &review {
                use crate::security::perm::{self, Lane, PermissionPolicy};

                let Some(record) = current_receipt_review(&data, review) else {
                    let _ = event_tx.send(LocalJobEvent::Prog {
                        job_id: id,
                        phase: Phase::Error,
                        text: "回执或验收项已变更，已跳过旧复核".into(),
                        gateway_diag: None,
                    });
                    return;
                };
                if matches!(ledger_review_targets(&record), Ok(Some(_))) {
                    let _ = event_tx.send(LocalJobEvent::Prog {
                        job_id: id,
                        phase: Phase::Done,
                        text: "[]".into(),
                        gateway_diag: None,
                    });
                    return;
                }
                let output = match local_review_output(&data, &record) {
                    Ok(output) => output,
                    Err(reason) => {
                        let _ = event_tx.send(LocalJobEvent::Prog {
                            job_id: id,
                            phase: Phase::Error,
                            text: reason,
                            gateway_diag: None,
                        });
                        return;
                    }
                };
                let mut checks = readable_receipt_checks(&record);
                let worktree = review_worktree(&data, &record);
                if let Some(root) = worktree
                    .as_deref()
                    .filter(|_| perm::load(Some(&data), Lane::Session).allow("search"))
                {
                    let git_checks = tokio::select! {
                        biased;
                        _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                            let _ = event_tx.send(LocalJobEvent::Prog {
                                job_id: id,
                                phase: Phase::Error,
                                text: rumi_core::protocol::STOPPED.into(),
                                gateway_diag: None,
                            });
                            return;
                        },
                        checked = run_git_zero_match_checks(root, git_zero_match_checks(&record)) => checked,
                    };
                    if !git_checks.is_empty() {
                        checks
                            .retain(|check| !git_checks.iter().any(|result| &result.text == check));
                        if event_tx
                            .send(LocalJobEvent::ReviewChecks {
                                job_id: id.clone(),
                                checks: git_checks,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                if checks.is_empty() {
                    let _ = event_tx.send(LocalJobEvent::Prog {
                        job_id: id,
                        phase: Phase::Done,
                        text: "[]".into(),
                        gateway_diag: None,
                    });
                    return;
                }
                serde_json::json!({
                    "output": output,
                    "worktree": worktree,
                    "acceptance": checks,
                    "receipt_excerpt": crate::clip_head(record.current_delivery_result(), 8_000),
                })
                .to_string()
            } else {
                text
            };
            let (ev_tx, ev_rx) = mpsc::channel(32);
            let rec = review
                .is_none()
                .then(|| crate::agent::archive::open_turn(&data, &id, &asker, &text))
                .flatten();
            let source_device = local_device;
            let gateway_diag = std::sync::Arc::new(std::sync::Mutex::new(None));
            let (duty, rules_scope) = crate::executor::prompt_for(&data, RUMI);
            let opts = crate::agent::llm::Opts {
                command_only: false,
                command_args: None,
                omit_rumi_mcp: false,
                bin: crate::agent::llm::which_bin(),
                cwd: crate::agent::llm::cwd(),
                prompt: text,
                images,
                prompt_log: None,
                kind: if review.is_some() {
                    crate::agent::llm::RECEIPT_REVIEW
                } else {
                    "chat"
                },
                allow_tools: true,
                mcp_config: None,
                session_mcp_data: session_mcp.then(|| data.clone()),
                rec,
                source_device,
                source_role: "hub".into(),
                source_job_id: Some(id.clone()),
                history_key: session_key,
                history_peer: to.clone().unwrap_or_default(),
                asker: asker.clone(),
                runner: runner.clone(),
                gateway_diag: Some(gateway_diag.clone()),
                task_id: None,
                executor_task_lookup: review.is_none().then_some(executor_task_lookup),
                duty,
                rules_scope,
                session_options: None,
            };
            let forward = forward_local_chat(&id, ev_rx, &event_tx);
            let work = crate::agent::llm::run(opts, ev_tx, cancel_rx);
            let (result, _) = tokio::join!(work, forward);
            let (phase, text) = match result {
                Ok(text) => (Phase::Done, text),
                Err(error) => (Phase::Error, error),
            };
            let gateway_diag = gateway_diag.lock().ok().and_then(|mut slot| slot.take());
            let _ = event_tx.send(LocalJobEvent::Prog {
                job_id: id,
                phase,
                text,
                gateway_diag,
            });
        });
    }

    pub(super) fn on_local_job_event(&mut self, event: LocalJobEvent) {
        match event {
            LocalJobEvent::RoomMention {
                decision_id,
                mention,
                route,
            } => {
                self.finish_room_mention(&decision_id, mention, route);
            }
            LocalJobEvent::LoopReflection { turn, decision } => {
                self.finish_loop_reflection(turn, decision);
            }
            LocalJobEvent::Mull { seat, run, reply } => {
                if self
                    .mulling
                    .get(&seat)
                    .is_some_and(|(id, _)| id == &run)
                {
                    self.mulling.remove(&seat);
                    self.send_to(&seat, &reply);
                    self.schedule();
                }
            }
            LocalJobEvent::SessionUpdate { job_id, text } => {
                self.publish_session_update(&job_id, text);
            }
            LocalJobEvent::ExecutorTasks {
                job_id,
                channel,
                reply,
            } => {
                if let Some(job) = self
                    .jobs
                    .get(&job_id)
                    .filter(|job| job_host(job) == HUB_CHAT_HOST && job.life == Life::Inflight)
                {
                    let tasks = super::session_route::visible_executor_tasks(
                        self,
                        job.scope,
                        &job.asker,
                        channel.as_deref(),
                    );
                    let _ = reply.send(tasks);
                }
            }
            LocalJobEvent::Prog {
                job_id,
                phase,
                text,
                gateway_diag,
            } => self.on_job_prog(HUB_CHAT_HOST, job_id, phase, text, gateway_diag),
            LocalJobEvent::TaskEvent {
                job_id,
                action,
                target,
                result,
            } => {
                self.on_task_event(HUB_CHAT_HOST, &job_id, &action, &target, &result);
            }
            LocalJobEvent::ReviewReceipt { job_id, receipt } => {
                if let Some(review) = self
                    .jobs
                    .get_mut(&job_id)
                    .filter(|job| job_host(job) == HUB_CHAT_HOST && job.life == Life::Inflight)
                    .and_then(|job| job.receipt_review.as_mut())
                {
                    review.evidence.push(receipt);
                }
            }
            LocalJobEvent::ReviewChecks { job_id, checks } => {
                if let Some(review) = self
                    .jobs
                    .get_mut(&job_id)
                    .filter(|job| job_host(job) == HUB_CHAT_HOST && job.life == Life::Inflight)
                    .and_then(|job| job.receipt_review.as_mut())
                {
                    review.checked = checks;
                }
            }
            LocalJobEvent::Client(msg) => {
                self.on_client(HUB_CHAT_HOST, msg);
            }
        }
    }

    fn publish_session_update(&mut self, job_id: &str, text: String) {
        let Some(job) = self.jobs.get(job_id).filter(|job| {
            job_host(job) == HUB_CHAT_HOST
                && job.life == Life::Inflight
                && !job.isolated_stop
                && !job.cron
                && interactive(&self.data, job)
        }) else {
            return;
        };
        let scope = job.scope;
        let asker = job.asker.clone();
        let runner = shown_runner(job);
        let (from, to) = if scope == Scope::Dm {
            (job.to.clone().unwrap_or(runner), Some(asker.clone()))
        } else {
            (runner, None)
        };
        let hist = Hist::Msg {
            id: nid(),
            scope,
            from: from.clone(),
            to,
            text,
            ts: now_ms(),
            tag: rumi_core::protocol::TAG_SESSION_PROGRESS.into(),
            task_id: String::new(),
        };
        let Some(msg) = stored_msg(&hist) else {
            return;
        };
        if scope == Scope::Room {
            self.push_room(hist);
            self.fanout(&msg, None);
        } else {
            self.push_dm(&asker, &from, hist);
            self.send_person(&asker, &msg);
            if from != asker {
                self.send_person(&from, &msg);
            }
        }
    }

    /// 执行侧报上来的一轮统计：只记在 job 上，终态时用一次。
    pub(super) fn note_turn_stats(
        &mut self,
        host: &str,
        job_id: &str,
        stats: rumi_core::protocol::TurnStats,
    ) {
        let Some(job) = self.jobs.get_mut(job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        job.turn = Some(stats);
    }

    pub(super) fn on_job_prog(
        &mut self,
        host: &str,
        job_id: String,
        phase: Phase,
        text: String,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
    ) {
        let Some(job) = self.jobs.get(&job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        if job.receipt_review.is_some() {
            if matches!(phase, Phase::Done | Phase::Error) {
                self.finish_inflight(host, &job_id, phase, text, gateway_diag);
            }
            return;
        }
        if let Some(reason) = execution_report::guard_reason(&text).filter(|_| !job.cron_only()) {
            let job = job.clone();
            self.record_guard(&job, &reason);
            return;
        }
        match phase {
            Phase::Pulse => {
                self.update_execution(&job_id, &text);
                if let Some(job) = self.jobs.get(&job_id) {
                    self.touch_job_progress(job, now_ms());
                }
            }
            Phase::Streaming | Phase::Replace => {
                if let Some(job) = self.jobs.get_mut(&job_id) {
                    match phase {
                        Phase::Streaming => job.answer.push_str(&text),
                        Phase::Replace => job.answer = text,
                        _ => {}
                    }
                }
            }
            Phase::Thinking | Phase::Note => {
                if job.cron_only() {
                    if let Some(job) = self.jobs.get_mut(&job_id) {
                        job.status = text;
                    }
                    return;
                }
                if phase == Phase::Note {
                    crate::ledger::task::on_progress(&self.data, &job_id, &text);
                }
                let display_text = if phase == Phase::Note {
                    text.lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty())
                        .unwrap_or("")
                        .to_string()
                } else {
                    text
                };
                let ts = now_ms();
                if let Some(job) = self.jobs.get_mut(&job_id) {
                    let step = display_text.trim();
                    if !step.is_empty() {
                        job.status = step.to_string();
                    }
                }
                let Some(job) = self.jobs.get(&job_id) else {
                    return;
                };
                self.touch_job_progress(job, ts);
                self.publish_tasks();
                let watch = job.watch.clone();
                let msg = ServerMsg::Prog {
                    job_id,
                    scope: job.scope,
                    asker: job.asker.clone(),
                    runner: shown_runner(job),
                    to: job.to.clone(),
                    phase,
                    text: display_text,
                    ts,
                    gateway_diag: None,
                    details: None,
                    tag: String::new(),
                    task_id: String::new(),
                };
                self.relay_prog(&msg, watch.as_deref());
            }
            Phase::Other | Phase::Accepted | Phase::Blocked | Phase::Handoff | Phase::Continue => {
                // 卡可能是后来才建出来的：到这一刻再补标记，重复调用无副作用。
                self.tag_assign_for_job(&job_id);
            }
            Phase::Done | Phase::Error => {
                self.finish_inflight(host, &job_id, phase, text, gateway_diag);
                self.tag_assign_for_job(&job_id);
            }
        }
    }

    pub(super) fn duplicate_submission(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        images: &[Image],
        submission_id: &str,
        flags: Option<&AskFlags>,
    ) -> Option<String> {
        const RECENT_MS: u64 = 60_000;
        let duplicate = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && shown_runner(job) == runner
                    && job.scope == scope
                    && (job.asker == asker || scope == Scope::Room && job.chat)
                    && job.to.as_deref() == to
                    && job.chat == flags.is_none_or(|flags| flags.chat)
                    && job.text == text
                    && job.images == images
                    && job.accepted_ms != 0
                    && now_ms().saturating_sub(job.accepted_ms) < RECENT_MS
                    && crate::ledger::task::owner(&self.data, &job.id)
                        .and_then(|id| crate::ledger::task::load(&self.data, &id))
                        .as_ref()
                        .map_or_else(
                            || job.chat,
                            |record| {
                                !record.deleted
                                    && record.dispatch_id == job.dispatch_id
                                    && same_submission_contract(record, flags)
                            },
                        )
            })
            .max_by_key(|job| job.accepted_ms)
            .map(|job| {
                (
                    crate::ledger::task::owner(&self.data, &job.id).unwrap_or(job.id.clone()),
                    "",
                )
            });
        if let Some((_, tag)) = &duplicate {
            // A rejected submission is not an alias or continuation of the existing job.
            self.publish(
                ServerMsg::Prog {
                    job_id: submission_id.into(),
                    scope,
                    asker: asker.into(),
                    runner: runner.into(),
                    to: to.map(str::to_string),
                    phase: Phase::Done,
                    text: format!("{runner} 已有相同任务在处理（本句未派发）"),
                    ts: now_ms(),
                    gateway_diag: None,
                    details: None,
                    tag: (*tag).into(),
                    task_id: String::new(),
                },
                None,
                None,
                None,
                None,
            );
        }
        duplicate.map(|(id, _)| id)
    }

    pub(super) fn relay_prog(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        let ServerMsg::Prog {
            scope,
            asker,
            runner,
            to,
            gateway_diag: _,
            ..
        } = msg
        else {
            return;
        };
        if *scope == Scope::Room {
            self.fanout(msg, None);
            return;
        }
        self.send_person(runner, msg);
        if asker != runner {
            self.send_person(asker, msg);
        }
        if let Some(to) = to {
            if to != runner && to != asker {
                self.send_person(to, msg);
            }
        }
        if let Some(w) = watch {
            if w != runner && w != asker && to.as_deref() != Some(w) {
                self.send_to(w, msg);
            }
        }
    }

    pub(super) fn note_fallback_reason(&mut self, job_id: &str, reason: &str) {
        let reason = reason.trim();
        if reason.is_empty() {
            return;
        }
        let status = self
            .jobs
            .get(job_id)
            .map(|job| format!("{}；{reason}", shown_runner(job)))
            .unwrap_or_else(|| reason.to_string());
        crate::ledger::task::on_progress(&self.data, job_id, reason);
        self.update_status(job_id, status);
    }

    /// 追加到 log/jobs。不改房间、不改 log/chat、不改 hist.json。

    pub(super) fn find_line(&self, id: &str) -> Option<Hist> {
        let hit = |item: &&Hist| matches!(item, Hist::Msg { id: found, .. } if found == id);
        self.room.iter().find(hit).cloned().or_else(|| {
            self.dms
                .values()
                .flat_map(|log| log.iter())
                .find(hit)
                .cloned()
        })
    }

    pub(super) fn replay_line(
        &mut self,
        name: &str,
        who: &str,
        id: &str,
        scope: Scope,
        to: Option<&str>,
    ) -> bool {
        if id.starts_with("chat-v1-") && !id.starts_with(&format!("chat-v1-{}-", self.chat_epoch)) {
            self.reject_chat(name, id, "Hub 已切换或重启，未重发消息；请核对历史".into());
            return true;
        }
        let receipt = self.chat_receipts.get(id);
        if matches!(receipt, Some((_, None))) {
            self.reject_chat(name, id, "这条消息所属会话已清空，未重发".into());
            return true;
        }
        let stored = self
            .find_line(id)
            .or_else(|| receipt.and_then(|(_, item)| item.clone()));
        if stored.as_ref().is_some_and(|item| {
            !matches!(item, Hist::Msg { from, scope: saved, to: peer, .. }
                if from == who && *saved == scope && peer.as_deref() == to)
        }) {
            self.reject_chat(name, id, "消息 ID 已被占用".into());
            return true;
        }
        let job = self.jobs.values().find(|job| {
            job.submission_id == id
                && job.asker == who
                && job.scope == scope
                && job.to.as_deref() == to
        });
        if let Some(job) = job {
            let msg = stored
                .as_ref()
                .and_then(stored_msg)
                .unwrap_or_else(|| ServerMsg::Msg {
                    id: id.into(),
                    scope: job.scope,
                    from: job.asker.clone(),
                    to: job.to.clone(),
                    text: image_caption(&job.text, &job.images),
                    ts: now_ms(),
                    tag: String::new(),
                    task_id: String::new(),
                });
            let status = (!job.status.is_empty()).then(|| Self::status_event(job));
            self.send_to(name, &msg);
            if let Some(status) = status {
                self.send_to(name, &status);
            }
            return true;
        }
        let Some(item) = stored else {
            return false;
        };
        if let Some(msg) = stored_msg(&item) {
            self.send_to(name, &msg);
            true
        } else {
            false
        }
    }

    pub(super) fn remember_job(&self, id: &str, phase: &str, result: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let waiting = (phase == "queued" && result.is_empty())
            .then(|| self.waiting_reason(job))
            .flatten();
        self.archive(job, phase, waiting.as_deref().unwrap_or(result));
    }

    pub(super) fn touch_job_progress(&self, job: &Job, ts: u64) {
        if job.cron_only() {
            return;
        }
        let kind = job_kind(job);
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        crate::ledger::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &shown_runner(job),
            "inflight",
            &job.text,
            "",
            ts,
            &job.parent,
            kind,
            scope,
            &job.submission_id,
        );
    }

    pub(super) fn archive(&self, job: &Job, phase: &str, result: &str) {
        self.archive_card(job, phase, result, true, None);
    }

    /// `project_card=false`：只落 job 行与元数据，不动任务卡（卡片去向已由调用方写好）。
    pub(super) fn archive_card(
        &self,
        job: &Job,
        phase: &str,
        result: &str,
        project_card: bool,
        acceptance: Option<Vec<String>>,
    ) -> Option<crate::ledger::task::TaskRecord> {
        if job.cron_only() {
            return None;
        }
        let ts = now_ms();
        let kind = job_kind(job);
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        let runner = shown_runner(job);
        let isolated_stop = job.isolated_stop
            && result == STOPPED
            && crate::ledger::task::owner(&self.data, &job.id).is_some_and(|owner| {
                self.jobs.values().any(|other| {
                    other.id != job.id
                        && crate::ledger::task::owner(&self.data, &other.id).as_ref()
                            == Some(&owner)
                })
            });
        let requires_card = acceptance.is_some();
        let record = (project_card && !isolated_stop)
            .then(|| {
                crate::ledger::task::on_job_with_acceptance(
                    &self.data,
                    &crate::ledger::task::JobEvent {
                        id: &job.id,
                        parent: &job.parent,
                        from: &job.asker,
                        runner: &runner,
                        execution_device: &job.execution_device,
                        phase,
                        text: &job.text,
                        result,
                        kind,
                        scope,
                        submission_id: &job.submission_id,
                        dispatch_id: &job.dispatch_id,
                        goal: Some(&job.goal),
                        create_spec: job.create_spec.as_ref(),
                        review: false,
                        ts,
                    },
                    acceptance,
                    |record| {
                        if phase == "queued"
                            && self.jobs.values().any(|other| {
                                other.id != job.id
                                    && other.life == Life::Inflight
                                    && !other.foreground
                                    && crate::ledger::task::owner(&self.data, &other.id).as_deref()
                                        == Some(&record.id)
                            })
                        {
                            record.status = crate::ledger::task::TaskStatus::Running;
                        }
                        record.priority = job.priority;
                        record.resources.clone_from(&job.resources);
                        record.depends_on.clone_from(&job.depends_on);
                    },
                )
            })
            .flatten();
        if requires_card && record.is_none() {
            return None;
        }
        let rejected = record.as_ref().filter(|record| {
            matches!(phase, "done" | "accepted")
                && record.status != crate::ledger::task::TaskStatus::Done
        });
        let failure = rejected.map(unsettled_card_report);
        let phase = rejected.map_or(phase, |record| record.display_status());
        crate::ledger::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &runner,
            phase,
            &job.text,
            failure.as_deref().unwrap_or(result),
            ts,
            &job.parent,
            kind,
            scope,
            &job.submission_id,
        );
        // 普通对话进行中也列在 tasks 里，结束时要撤下，所以每次都推。
        self.publish_tasks();
        record
    }

    /// 详情按需：列表快照对已结束的卡只带摘要，打开时补一次完整记录。
    pub(super) fn send_task_detail(&mut self, name: &str, id: &str) {
        let person = self.person_of(name);
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(task) = crate::ledger::task::view_one(&self.data, &rows, &person, id) {
            self.send_to(name, &ServerMsg::TaskDetail { task });
        }
    }

    /// 最近删除只回给点开这一档的客户端：软删卡上百条，进常规快照会把推送撑大一个量级。
    pub(super) fn send_deleted_tasks(&mut self, name: &str) {
        let person = self.person_of(name);
        let tasks = crate::ledger::task::view_deleted(&self.data, &person, DELETED_TASKS_LIMIT);
        self.send_to(name, &ServerMsg::DeletedTasks { tasks });
    }

    pub(super) fn send_tasks(&self, name: &str) {
        if let Some(snapshot) = self.task_publication(name, &self.queue_positions()) {
            if tokio::runtime::Handle::try_current().is_ok() {
                queue_task_publication(snapshot);
            } else {
                match snapshot.message() {
                    Ok(message) => {
                        deliver(&snapshot.out, &message);
                    }
                    Err(error) => crate::log_err_here(&format!("任务列表编码失败：{error}")),
                }
            }
        }
    }

    fn task_publication(
        &self,
        name: &str,
        positions: &HashMap<&str, u64>,
    ) -> Option<TaskPublication> {
        let out = self.clients.get(name)?.clone();
        let person = self.person_of(name);
        let mut active = HashMap::new();
        let jobs = self
            .jobs
            .iter()
            .map(|(id, job)| {
                if job.life == Life::Inflight && !job.foreground && !job.chat {
                    if let Some(owner) = crate::ledger::task::owner(&self.data, id) {
                        active.insert(owner, id.clone());
                    }
                }
                (
                    id.clone(),
                    TaskJobView {
                        runner: shown_runner(job),
                        device: job.execution_device.clone(),
                        priority: job.priority,
                        resources: job.resources.clone(),
                        waiting: (job.life == Life::Queued).then(|| {
                            if !job.held {
                                if let Some(reason) = self.blocked_dependency(job) {
                                    return reason;
                                }
                            }
                            match queued_waiting_from_status(&job.status) {
                                Some(reason) => format!("排队：{reason}"),
                                None => self
                                    .waiting_reason(job)
                                    .map(|reason| format!("排队：{reason}"))
                                    .unwrap_or_else(|| "等待调度派发".into()),
                            }
                        }),
                        queue_order: positions.get(id.as_str()).copied().unwrap_or(0),
                    },
                )
            })
            .collect();
        Some(TaskPublication {
            data: self.data.clone(),
            pool: self.task_pool(&person),
            person,
            out,
            packed: self.packed_task_subscribers.contains(name),
            jobs,
            active,
        })
    }

    pub(super) fn publish_tasks(&self) {
        if self.task_subscribers.is_empty() {
            return;
        }
        if self.scheduling {
            self.task_publication_pending.set(true);
            return;
        }
        let positions = self.queue_positions();
        for name in &self.task_subscribers {
            if let Some(snapshot) = self.task_publication(name, &positions) {
                queue_task_publication(snapshot);
            }
        }
    }

    pub(super) fn relay_plan(&mut self, job_id: &str, items: Vec<rumi_core::protocol::Todo>) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (scope, asker, to) = (job.scope, job.asker.clone(), job.to.clone());
        let step = items
            .iter()
            .find(|item| item.status == rumi_core::protocol::TodoStatus::InProgress)
            .map(|item| item.title.clone());
        let event = ServerMsg::Plan {
            job_id: job_id.into(),
            scope,
            asker: asker.clone(),
            runner: shown_runner(job),
            to: to.clone(),
            items,
        };
        if scope == Scope::Room {
            self.fanout(&event, None);
        } else {
            self.send_person(&asker, &event);
            if let Some(to) = to {
                self.send_person(&to, &event);
            }
        }
        if let Some(step) = step {
            self.update_status(job_id, step);
        }
    }

    fn pinned_runner_for_resume(&self, task: &rumi_core::protocol::Task) -> String {
        if let Some(job) = self.jobs.get(&task.job_id) {
            return pinned_runner(job);
        }
        if let Some(job) = self.jobs.values().find(|job| {
            crate::ledger::task::owner(&self.data, &job.id).as_deref() == Some(task.id.as_str())
        }) {
            return pinned_runner(job);
        }
        pinned_runner_parts(
            &task.runner,
            &task.execution_device,
            rumi_core::protocol::is_rumi(&task.runner),
        )
    }

    /// `record` 为 false 时不往会话记录里写派发行（不构消息、不落库、不广播），
    /// 但仍生成 submission_id 供同一轮去重与合并定位；`assign` 入队与回执照旧。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_independent(
        &mut self,
        name: &str,
        who: &str,
        text: String,
        runner: String,
        to: Option<String>,
        chat: bool,
        priority: i32,
        resources: Vec<String>,
        depends_on: Vec<String>,
        fallback_reason: Option<String>,
        record: bool,
        create: Option<(Vec<String>, Option<rumi_core::protocol::TaskDispatchSpec>)>,
    ) -> Result<StartIndependentOutcome, String> {
        let (acceptance, dispatch) = if let Some((checks, dispatch)) = create {
            if checks.is_empty() {
                return Err("create 缺 acceptance：本次未建卡".into());
            }
            crate::ledger::task::validate_observable_checks(&checks)?;
            let dispatch = dispatch.ok_or("create 缺 dispatch：须指定唯一输入版本和产物坐标")?;
            crate::ledger::task::validate_dispatch_spec(&dispatch)?;
            if let Some(targets) = crate::ledger::task::ledger_targets(&dispatch.output.reference)?
            {
                crate::ledger::task::ledger_checks(&targets, &checks)?;
                if targets
                    .iter()
                    .any(|id| crate::ledger::task::ledger_target(&self.data, id).is_none())
                    || !crate::ledger::task::dependencies_visible(&self.data, who, &targets, true)
                {
                    return Err("账本交付须引用可见的房间任务完整 ID".into());
                }
            }
            (Some(checks), Some(dispatch))
        } else {
            (None, None)
        };
        let text = text.trim().to_string();
        let runner = runner.trim();
        let resources = match super::scheduler::normalize_resources(resources) {
            Ok(resources) => resources,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return Err("任务资源参数无效".into());
            }
        };
        let error = if text.is_empty() {
            Some("任务或对话不能为空".to_string())
        } else if to.as_ref().is_some_and(|to| to != runner || to == who) {
            Some("私信只能交给当前对方".to_string())
        } else if !runner.contains('/') && !rumi_core::protocol::valid_runner(runner) {
            Some("执行者名称不合法".to_string())
        } else {
            crate::executor::require_task_executor(&self.data, runner)
                .err()
                .or_else(|| self.assignee_rejection(runner))
        };
        if let Some(message) = error {
            self.send_to(
                name,
                &ServerMsg::Err {
                    message: message.clone(),
                },
            );
            return Err(message);
        }
        let depends_on = match self.validate_dependencies(who, "", depends_on) {
            Ok(dependencies) => dependencies,
            Err(message) => {
                self.send_to(name, &ServerMsg::Err { message });
                return Err("任务依赖参数无效".into());
            }
        };
        let mut flags = AskFlags::task(None);
        flags.task = !chat;
        flags.managed = !chat;
        flags.chat = chat;
        flags.priority = priority;
        flags.resources = resources;
        flags.depends_on = depends_on;
        flags.create_acceptance = acceptance;
        flags.create_spec = dispatch;
        flags.edit = !chat && self.edit_granted(who, runner);
        let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
        // submission_id 先建：去重与合并都靠它定位，无论是否落库都必须有值。
        let submission_id = nid();
        if record {
            let tag = self.source_tag(who).to_string();
            let line = ServerMsg::Msg {
                id: submission_id.clone(),
                scope,
                from: who.into(),
                to: to.clone(),
                text: format!("@{runner} {text}"),
                ts: now_ms(),
                tag,
                task_id: String::new(),
            };
            if let ServerMsg::Msg {
                id,
                scope,
                from,
                to,
                text,
                ts,
                tag,
                task_id,
            } = &line
            {
                let hist = Hist::Msg {
                    id: id.clone(),
                    scope: *scope,
                    from: from.clone(),
                    to: to.clone(),
                    text: text.clone(),
                    ts: *ts,
                    tag: tag.clone(),
                    task_id: task_id.clone(),
                };
                if *scope == Scope::Room {
                    self.push_room(hist);
                    self.fanout(&line, None);
                } else if let Some(peer) = to {
                    self.push_dm(who, peer, hist);
                    self.send_person(who, &line);
                    self.send_person(peer, &line);
                }
            }
        }
        flags.submission_id = submission_id;
        if let Some(task_id) = self.duplicate_submission(
            runner,
            scope,
            who,
            to.as_deref(),
            &text,
            &[],
            &flags.submission_id,
            Some(&flags),
        ) {
            return Ok(StartIndependentOutcome::Reused {
                task_id,
                phase: "duplicate",
            });
        }
        if chat {
            // 正文点名了一张正在跑的卡：直接插进那一轮，不另起轮次。
            if let Some(job_id) = self.inflight_card_in(&text) {
                self.attach_chat_followup(&job_id, who, &text, None);
                return Ok(StartIndependentOutcome::Created {
                    task_id: job_id.clone(),
                    dispatch_id: None,
                });
            }
        }
        let merge_runner = if runner.contains('/') {
            runner
        } else if flags.rumi || rumi_core::protocol::is_rumi(runner) {
            RUMI
        } else {
            runner
        };
        let mut text = text;
        if !chat {
            match self.merge_similar_task(
                name,
                merge_runner,
                scope,
                who,
                to.as_deref(),
                &text,
                &flags.submission_id,
                &flags,
            ) {
                MergeOutcome::AwaitingVerification(message) | MergeOutcome::Failed(message) => {
                    return Err(message);
                }
                MergeOutcome::Merged(task_id) => {
                    return Ok(StartIndependentOutcome::Reused {
                        task_id,
                        phase: "merged",
                    });
                }
                // 合并上限：原卡已经并过一次，这次另建卡并在正文里写明不并入谁。
                MergeOutcome::Split(original) => {
                    text = format!("{text}\n\n不并入 {original}（原卡已有 1 次合并）");
                }
                MergeOutcome::NotMerged => {}
            }
        }
        // A dispatch-bound create uses its initial job ID as the dispatch ID.
        let dispatch_bound = flags.create_spec.is_some();
        let job_id = self.assign_checked(runner, scope, who, to, text, flags)?;
        let dispatch_id = dispatch_bound.then(|| job_id.clone());
        if let Some(reason) = fallback_reason.as_deref() {
            self.note_fallback_reason(&job_id, reason);
        }
        let task_id = crate::ledger::task::owner(&self.data, &job_id).unwrap_or(job_id.clone());
        if self.silent.contains(name) {
            let mut receipt = self.created_task_receipt(&task_id, dispatch_id.as_deref(), runner);
            receipt["job_id"] = serde_json::json!(job_id);
            receipt["note"] = serde_json::json!("已创建后台任务；创建回执不代表执行器已接单");
            self.send_silent_create_receipt(name, receipt);
        }
        Ok(StartIndependentOutcome::Created {
            task_id,
            dispatch_id,
        })
    }

    pub(super) fn created_task_receipt(
        &self,
        task_id: &str,
        dispatch_id: Option<&str>,
        runner: &str,
    ) -> serde_json::Value {
        let mut receipt = serde_json::json!({
            "task_id": task_id,
            "dispatch_id": dispatch_id,
            "runner": runner,
            "phase": "created",
            "status": crate::ledger::task::load(&self.data, task_id).map(|card| card.status)
        });
        if let Some(warning) = crate::ledger::task::create_split_warning(&self.data, task_id) {
            receipt["split_warning"] = serde_json::json!(warning);
        }
        if let Some(usage) = crate::executor::read_usage(&self.data, runner) {
            receipt["assignee_usage"] = serde_json::json!(usage);
        }
        receipt
    }

    pub(super) fn send_silent_create_receipt(&mut self, name: &str, payload: serde_json::Value) {
        self.send_to(
            name,
            &ServerMsg::Sys {
                text: format!(
                    "{}{}",
                    crate::agent::tools::task::CREATE_RECEIPT_PREFIX,
                    payload
                ),
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            },
        );
    }

    fn merge_similar_task(
        &mut self,
        session: &str,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        text: &str,
        submission_id: &str,
        flags: &AskFlags,
    ) -> MergeOutcome {
        use crate::ledger::task::{self, RequirementUpdate, TaskStatus};

        let scope_name = if scope == Scope::Room { "room" } else { "dm" };
        let structured = flags.create_spec.is_some();
        let similar = |record: &crate::ledger::task::TaskRecord| {
            task::similar_request(&record.original_request, text)
                || record
                    .requirement_updates
                    .iter()
                    .any(|update| task::similar_request(&update.text, text))
        };
        let mut candidates = task::matching(&self.data, |record| {
            !record.deleted
                && record.source.from == asker
                && record.scope == scope_name
                && record.runner == runner
                && same_submission_contract(record, Some(flags))
                && (!structured || record.original_request.trim() == text)
        });
        if let Some(record) = candidates.iter().find(|record| {
            record.original_request.trim() == text && record.awaiting_receipt_review()
        }) {
            return MergeOutcome::AwaitingVerification(record.receipt_review_notice());
        }
        if !structured {
            candidates.retain(similar);
        }
        let mut candidates = task::project_list(&self.data, candidates)
            .into_iter()
            .filter(|record| {
                matches!(
                    record.status,
                    TaskStatus::Queued | TaskStatus::Running | TaskStatus::Paused
                ) && (!structured || record.original_request == text)
            });
        let Some(record) = candidates.next() else {
            return MergeOutcome::NotMerged;
        };
        if candidates.next().is_some() {
            return MergeOutcome::NotMerged;
        }
        if structured {
            return MergeOutcome::Merged(record.id);
        }
        // 合并上限：同一张卡只并一次。命中不并入，由建卡侧另建卡并标注原卡。
        if !record.requirement_updates.is_empty() {
            return MergeOutcome::Split(record.id);
        }
        let previous = record.clone();
        let update = RequirementUpdate {
            source: submission_id.to_string(),
            text: text.to_string(),
            acceptance: String::new(),
        };
        let merged = match task::merge_requirement(&self.data, &record.id, update) {
            Ok(record) => record,
            Err(message) => {
                if !self.silent.contains(session) {
                    self.send_to(
                        session,
                        &ServerMsg::Err {
                            message: message.clone(),
                        },
                    );
                }
                return MergeOutcome::Failed(message);
            }
        };

        let mut related: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                !job.foreground
                    && !job.chat
                    && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
            })
            .cloned()
            .collect();
        related.sort_by_key(|job| job.seq);

        if let Some(job) = related.iter().rev().find(|job| job.life == Life::Queued) {
            let id = job.id.clone();
            let old_text = job.text.clone();
            let old_goal = job.goal.clone();
            let queued = self.jobs.get_mut(&id).unwrap();
            queued.text = merged.goal.clone();
            queued.goal = merged.goal.clone();
            if let Err(message) = self.save_queue() {
                let queued = self.jobs.get_mut(&id).unwrap();
                queued.text = old_text;
                queued.goal = old_goal;
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                if !self.silent.contains(session) {
                    self.send_to(
                        session,
                        &ServerMsg::Err {
                            message: message.clone(),
                        },
                    );
                }
                return MergeOutcome::Failed(message);
            }
            self.remember_job(&id, "queued", "");
        } else {
            let mut flags = AskFlags::task(None);
            if let Some(job) = related.iter().rev().find(|job| job.life == Life::Inflight) {
                flags.parent = job.id.clone();
                flags.watch = job.watch.clone();
                flags.edit = job.edit;
                flags.rumi = job.rumi;
            } else {
                flags.parent = record.id.clone();
            }
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(merged.goal.clone());
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.submission_id = submission_id.to_string();
            let followup = crate::prompts::task::merged_followup(&text, &merged.goal);
            if self
                .assign(
                    runner,
                    scope,
                    asker,
                    to.map(str::to_string),
                    followup,
                    flags,
                )
                .is_none()
            {
                if let Err(error) = task::save(&self.data, &previous) {
                    crate::log_err(&self.data, &format!("归并回滚失败：{error}"));
                }
                return MergeOutcome::Failed("归并后的任务未能派发".into());
            }
        }

        // 工具建卡已不再写派发行，走不到这里；这一处补的是「用户手打、被并进
        // 现有卡」那条真消息：它留在发起人名下且 tag 为空，显示端就按 `from`
        // 认成他自己打的字，回执旁边多冒一颗正文气泡。合并成功时在这一处补标，
        // 正文与可见性不动。
        self.retag_msg(
            scope,
            submission_id,
            asker,
            to,
            &record.id,
            rumi_core::protocol::TAG_RELAY,
        );
        let notice = format!("已并入 {}", record.id);
        let ts = now_ms();
        let tag = rumi_core::protocol::TAG_DISPATCH;
        if scope == Scope::Room {
            self.note_tagged(&notice, tag, &record.id);
        } else if let Some(peer) = to {
            self.push_dm(
                asker,
                peer,
                Hist::Sys {
                    text: notice.clone(),
                    ts,
                    tag: tag.into(),
                    task_id: record.id.clone(),
                },
            );
            let message = ServerMsg::Sys {
                text: notice,
                ts,
                tag: tag.into(),
                task_id: record.id.clone(),
            };
            self.send_person(asker, &message);
            self.send_person(peer, &message);
        }
        self.publish_tasks();
        MergeOutcome::Merged(record.id)
    }

    pub(super) fn answer_task(
        &mut self,
        who: &str,
        answer: &rumi_core::protocol::TaskAnswer,
    ) -> Result<(), rumi_core::protocol::TaskAnswerError> {
        use crate::ledger::{control, task};
        let record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        let confirmation = record.confirmation.as_ref().unwrap();
        if super::scheduler::legacy_queue_confirmation(confirmation) {
            return Err("旧排队确认已停用；可在任务卡上查看状态或取消".into());
        }
        if self.jobs.values().any(|job| {
            !job.foreground
                && !job.chat
                && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
        }) {
            return Err("原任务仍在执行或排队，不能回答".into());
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let parent = &confirmation.question.id;
        let source = rows
            .iter()
            .find(|row| &row.id == parent)
            .ok_or("任务链不完整")?;
        let option = answer.choice.as_ref().and_then(|id| {
            confirmation
                .question
                .options
                .iter()
                .find(|option| &option.id == id)
        });
        let mut text =
            control::resume_prompt(&record.id, &record.goal, &record.result, Some(&record));
        text.push_str(&crate::prompts::task::confirmation_answer_header(
            &record.id,
            &answer.question_id,
            &answer.version,
            &answer.submission_id,
            &confirmation.question.prompt,
        ));
        if let Some(option) = option {
            text.push_str(&crate::prompts::task::confirmation_answer_option(
                &option.id,
                &option.label,
                &option.cost,
            ));
        }
        if !answer.text.trim().is_empty() {
            text.push_str(&crate::prompts::task::confirmation_answer_input(
                &answer.text,
            ));
        }
        text.push_str(&crate::prompts::task::confirmation_answer_footer(
            &record.acceptance,
        ));
        let reroute = rows
            .iter()
            .find(|row| row.id == record.id)
            .is_some_and(|root| source.from != root.from);
        let runner = if reroute {
            text.push_str(crate::prompts::task::HANDOFF_CONTINUATION);
            RUMI.to_string()
        } else {
            source.runner.clone()
        };
        control::answer(
            &self.data,
            who,
            answer,
            task::PendingContinuation {
                parent: parent.clone(),
                runner: runner.clone(),
                text,
                edit: self.edit_granted(who, &runner),
                rumi: rumi_core::protocol::is_rumi(&runner),
                submission_id: answer.submission_id.clone(),
                to: (record.scope == "dm").then(|| record.runner.clone()),
                ..Default::default()
            },
        )?;
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn withdraw_task_answer(
        &mut self,
        who: &str,
        answer: &rumi_core::protocol::TaskAnswer,
    ) -> Result<(), String> {
        use crate::ledger::task;
        let mut record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        if record.source.from != who {
            return Err("只能由原任务提出人撤回".into());
        }
        if record.deleted || record.status == task::TaskStatus::Cancelled {
            return Err("任务已删除或停止，不能撤回".into());
        }
        let confirmation = record.confirmation.as_ref().ok_or("该问题已处理")?;
        if confirmation.question.id != answer.question_id
            || confirmation.question.version != answer.version
        {
            return Err("问题已更新，不能撤回旧回复".into());
        }
        if confirmation.answer.as_ref() != Some(answer) {
            return Err("回复绑定不匹配，不能撤回".into());
        }
        if confirmation.withdrawn {
            return Ok(());
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let matching: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.submission_id == answer.submission_id)
            .collect();
        if matching.iter().any(|job| job.life != Life::Queued)
            || rows
                .iter()
                .any(|row| row.submission_id == answer.submission_id && row.phase != "queued")
            || (matching.is_empty()
                && !record
                    .pending
                    .iter()
                    .any(|pending| pending.submission_id == answer.submission_id))
        {
            return Err("任务已执行，不能撤回".into());
        }
        let queued: Vec<_> = matching.iter().map(|job| job.id.clone()).collect();
        record.confirmation.as_mut().unwrap().withdrawn = true;
        for confirmation in record
            .steps
            .iter_mut()
            .flat_map(|step| &mut step.confirmations)
        {
            if confirmation.answer.as_ref() == Some(answer) {
                confirmation.withdrawn = true;
            }
        }
        record
            .pending
            .retain(|pending| pending.submission_id != answer.submission_id);
        record.status = if record.pending.is_empty() {
            task::TaskStatus::Paused
        } else {
            task::TaskStatus::Queued
        };
        record.result = "回复已撤回，旧链接已失效".into();
        record.updated_ms = now_ms();
        task::save(&self.data, &record).map_err(|error| {
            let message = format!("撤回保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })?;
        // The persisted withdrawal also guards dispatch if queue cleanup fails.
        for id in queued {
            self.jobs.remove(&id);
        }
        if let Err(message) = self.save_queue() {
            self.review_error(who, &format!("撤回已保存，队列清理失败：{message}"));
        }
        task::append_log(
            &self.data,
            &record.id,
            "confirmation:withdraw",
            None,
            "",
            &answer.submission_id,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn cancel_job(&mut self, who: &str, id: &str) -> Result<(), String> {
        let row = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: Some(id.into()),
                limit: 1,
            },
        )
        .into_iter()
        .next()
        .ok_or("job 不存在；请指定完整 job id")?;
        if !crate::ledger::control::same_requester_identity(&row.from, who) {
            return Err("只能由 job 发起人取消".into());
        }
        if row.result == STOPPED {
            return Ok(());
        }
        if !self.jobs.contains_key(id)
            && !matches!(row.phase.as_str(), "queued" | "blocked" | "paused")
        {
            return Err("job 已结束，不能取消".into());
        }
        let owner = crate::ledger::task::owner(&self.data, id);
        let only_job = owner.as_ref().is_some_and(|owner| {
            !self.jobs.values().any(|job| {
                job.id != id
                    && crate::ledger::task::owner(&self.data, &job.id).as_ref() == Some(owner)
            })
        });
        let queued = self
            .jobs
            .get(id)
            .filter(|job| job.life == Life::Queued)
            .cloned();
        if queued.is_some() {
            self.jobs.remove(id);
            if let Err(error) = self.save_queue() {
                self.jobs.insert(id.into(), queued.unwrap());
                return Err(error);
            }
        }
        if only_job {
            if let Err(error) = crate::ledger::control::record(
                &self.data,
                owner.as_deref().unwrap(),
                rumi_core::protocol::TaskAction::Stop,
                who,
                id,
                None,
            ) {
                if let Some(job) = queued {
                    self.jobs.insert(id.into(), job);
                    self.save_queue()?;
                }
                return Err(error);
            }
        }
        if let Some(job) = self.jobs.get_mut(id) {
            job.isolated_stop = true;
            let host = job_host(job).to_string();
            self.send_job_cancel(&host, id.into());
        } else if let Some(mut job) = queued {
            job.isolated_stop = true;
            self.emit_terminal(&job, Phase::Error, STOPPED.into());
        } else {
            crate::ledger::persist_meta(
                &self.data,
                id,
                &row.from,
                &row.runner,
                "error",
                &row.task,
                STOPPED,
                now_ms(),
                &row.parent,
                &row.kind,
                &row.scope,
                &row.submission_id,
            );
        }
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn control_task(
        &mut self,
        who: &str,
        id: &str,
        action: rumi_core::protocol::TaskAction,
        text: Option<&str>,
    ) -> Result<String, String> {
        use rumi_core::protocol::TaskAction;
        let canonical = crate::task_ops::resolve_task_id(&self.data, id);
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        // 带软删卡：删过的卡也要能 stop/pause 收口，不能只报「任务不存在或不可见」。
        let tasks = crate::ledger::task::view_with_deleted(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| {
                canonical.as_deref() == Some(&task.id)
                    || task.id == id
                    || task.job_id == id
                    || task.jobs.iter().any(|job| job == id)
            })
            .cloned()
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let held = live.as_ref().is_some_and(|id| self.jobs[id].held);
        if held && action == TaskAction::Delete {
            return Err("任务仍有暂停的待执行项，请先停止该任务再删除".into());
        }
        let alive = live.is_some() && !held;
        if let Some(id) = live {
            task.job_id = id;
            task.status = if held {
                "paused"
            } else if self.jobs[&task.job_id].life == Life::Inflight {
                "inflight"
            } else {
                "queued"
            }
            .into();
        }
        // 与 tasks 页一致：hub 里已没有的排队/执行任务按 paused 算（可删除）。
        let mut shown = task.clone();
        crate::ledger::task::pause_orphan(&mut shown, alive);
        let status = if action == TaskAction::Delete {
            &shown.status
        } else {
            &task.status
        };
        crate::ledger::control::check(action, status, alive)?;
        let rec = crate::ledger::task::load(&self.data, &task.id);
        if matches!(action, TaskAction::Start | TaskAction::Resume) {
            if rec
                .as_ref()
                .is_some_and(|record| record.has_retired_adapter())
            {
                return Err(crate::ledger::task::RETIRED_ADAPTER.into());
            }
            if let Some(record) = rec
                .as_ref()
                .filter(|record| record.awaiting_receipt_review())
            {
                return Err(record.receipt_review_notice());
            }
        }
        match action {
            TaskAction::Delete => {
                // 链上记 cleared（task_list / view / pending_tasks 都认），记录标 deleted；落盘后重启也不回来。
                let ts = now_ms();
                let mut ids = vec![task.job_id.clone()];
                if task.id != task.job_id {
                    ids.push(task.id.clone());
                }
                for job_id in &ids {
                    crate::ledger::persist_meta(
                        &self.data, job_id, "", "", "cleared", "", "", ts, "", "", "", "",
                    );
                }
                if rec.is_none() {
                    crate::ledger::task::save(
                        &self.data,
                        &crate::ledger::task::TaskRecord {
                            id: task.id.clone(),
                            title: task.title.clone(),
                            runner: task.runner.clone(),
                            created_ms: ts,
                            ..Default::default()
                        },
                    )
                    .map_err(|error| format!("删除记录保存失败：{error}"))?;
                }
                crate::ledger::control::record(
                    &self.data,
                    &task.id,
                    action,
                    who,
                    &task.job_id,
                    None,
                )?;
                self.publish_tasks();
            }
            TaskAction::Stop | TaskAction::Pause => {
                let queued: Vec<_> = self
                    .jobs
                    .values()
                    .filter(|job| {
                        job.life == Life::Queued
                            && (job.id == task.job_id
                                || crate::ledger::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id))
                    })
                    .cloned()
                    .collect();
                for job in &queued {
                    if action == TaskAction::Pause && job.id != task.job_id {
                        self.jobs.get_mut(&job.id).unwrap().held = true;
                    } else {
                        self.jobs.remove(&job.id);
                    }
                }
                let persist = self.save_queue().and_then(|()| {
                    crate::ledger::control::record(
                        &self.data,
                        &task.id,
                        action,
                        who,
                        &task.job_id,
                        // 结案理由只给 stop 用；pause 照旧记「手动暂停」。
                        if action == TaskAction::Stop {
                            text
                        } else {
                            None
                        },
                    )
                });
                if let Err(error) = persist {
                    for job in queued {
                        self.jobs.insert(job.id.clone(), job);
                    }
                    self.save_queue()?;
                    return Err(error);
                }
                for job in &queued {
                    if !self.jobs.contains_key(&job.id) {
                        self.emit_terminal(job, Phase::Error, STOPPED.into());
                    }
                }
                if let Some(job) = self.jobs.get_mut(&task.job_id) {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_job_cancel(&host, job_id);
                } else {
                    self.promote(&task.runner);
                }
                self.publish_tasks();
            }
            TaskAction::Resume | TaskAction::Start => {
                if held {
                    let ids: Vec<_> = self
                        .jobs
                        .values()
                        .filter(|job| {
                            job.held
                                && crate::ledger::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id)
                        })
                        .map(|job| job.id.clone())
                        .collect();
                    for id in &ids {
                        self.jobs.get_mut(id).unwrap().held = false;
                    }
                    let persist = self.save_queue().and_then(|()| {
                        crate::ledger::control::record(
                            &self.data,
                            &task.id,
                            action,
                            who,
                            &task.job_id,
                            None,
                        )
                    });
                    if let Err(error) = persist {
                        for id in &ids {
                            self.jobs.get_mut(id).unwrap().held = true;
                        }
                        self.save_queue()?;
                        return Err(error);
                    }
                    self.schedule();
                    self.publish_tasks();
                    return Ok(crate::ledger::task::load(&self.data, &task.id)
                        .map(|record| record.status.as_str().to_string())
                        .unwrap_or_default());
                }
                let origin = crate::ledger::root(&rows, &task.job_id);
                let snapshot = rec.as_ref().filter(|record| {
                    !record.goal.trim().is_empty() && !record.source.from.trim().is_empty()
                });
                let (goal, original_asker) = snapshot
                    .map(|record| (record.goal.as_str(), record.source.from.as_str()))
                    .or_else(|| origin.map(|row| (row.task.as_str(), row.from.as_str())))
                    .ok_or("任务链不完整，且缺少可恢复的任务快照")?;
                let reroute = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .is_some_and(|row| {
                        origin.is_some_and(|origin| !row.from.is_empty() && row.from != origin.from)
                    });
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = if origin.is_none() {
                    task.id.clone()
                } else {
                    task.job_id.clone()
                };
                flags.goal = Some(goal.to_string());
                if let Some(record) = &rec {
                    flags.priority = record.priority;
                    flags.resources = record.resources.clone();
                    flags.depends_on = record.depends_on.clone();
                }
                // 代主人续跑：以原提出人的身份入队，不改掉任务的提出人。
                let asker = if !crate::ledger::control::same_requester_identity(original_asker, who)
                    && self.acts_for_owner(who, original_asker)
                {
                    original_asker.to_string()
                } else {
                    who.to_string()
                };
                let who = asker.as_str();
                flags.edit = self.edit_granted(who, &task.runner);
                let text = crate::ledger::control::resume_prompt(
                    &task.id,
                    goal,
                    &task.result,
                    rec.as_ref(),
                );
                let mut text = text;
                let runner = if reroute {
                    text.push_str(crate::prompts::task::HANDOFF_CONTINUATION);
                    RUMI.to_string()
                } else {
                    self.pinned_runner_for_resume(&task)
                };
                let (scope, peer, job_id) = (task.scope, task.peer.clone(), task.job_id.clone());
                let id = task.id.clone();
                if self
                    .assign(&runner, scope, who, peer, text, flags)
                    .is_none()
                {
                    return Err("执行者不在线，任务未恢复".into());
                }
                crate::ledger::control::record(&self.data, &id, action, who, &job_id, None)?;
            }
        }
        Ok(crate::ledger::task::load(&self.data, &task.id)
            .map(|record| record.status.as_str().to_string())
            .unwrap_or_default())
    }

    pub(super) fn reassign_task(
        &mut self,
        who: &str,
        id: &str,
        runner: &str,
        note: Option<&str>,
    ) -> Result<(), String> {
        use crate::ledger::task;
        let canonical = crate::task_ops::resolve_task_id(&self.data, id);
        let result = self.apply_reassign(who, id, canonical.as_deref(), runner, note);
        if let Some(mut record) = canonical.and_then(|id| task::load(&self.data, &id)) {
            if self.is_workspace_owner(who)
                || crate::ledger::control::same_requester_identity(&record.source.from, who)
                || rumi_core::protocol::is_rumi(who)
            {
                record.last_reassign = Some(task::ReassignReceipt {
                    runner: crate::clip_head(runner.trim(), 96),
                    error: result
                        .as_ref()
                        .err()
                        .map(|error| crate::clip_head(error, 256)),
                    at_ms: now_ms(),
                });
                if let Err(error) = task::save(&self.data, &record) {
                    crate::log_err(
                        &self.data,
                        &format!("改派回执保存失败 {}：{error}", record.id),
                    );
                }
            }
        }
        result
    }

    fn apply_reassign(
        &mut self,
        who: &str,
        id: &str,
        canonical: Option<&str>,
        runner: &str,
        note: Option<&str>,
    ) -> Result<(), String> {
        let runner = runner.trim();
        let note = note.map(str::trim).filter(|note| !note.is_empty());
        if runner.is_empty() {
            return Err("请指定要改派的执行者".into());
        }
        let resolved = self.resolve_runner(Some(runner))?;
        let runner = resolved.as_str();
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = crate::ledger::task::view(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| {
                canonical == Some(task.id.as_str())
                    || task.id == id
                    || task.job_id == id
                    || task.jobs.iter().any(|job| job == id)
            })
            .cloned()
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        if matches!(
            task.status.as_str(),
            "done" | "accepted" | "cleared" | "not_executed"
        ) {
            return Err("已结束的任务不能改派".into());
        }
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let held = live.as_ref().is_some_and(|id| self.jobs[id].held);
        if let Some(id) = live.as_ref() {
            task.job_id = id.clone();
            task.status = if held {
                "paused"
            } else if self.jobs[id].life == Life::Inflight {
                "inflight"
            } else {
                "queued"
            }
            .into();
        }
        let alive = live.is_some() && !held;
        if alive
            && live
                .as_ref()
                .is_some_and(|id| self.jobs[id].life == Life::Inflight)
        {
            return Err("请先停止任务再改派".into());
        }
        if !held && matches!(task.status.as_str(), "inflight" | "running" | "tool-wait") {
            return Err("请先停止任务再改派".into());
        }
        let rec = crate::ledger::task::load(&self.data, &task.id);
        let current = rec
            .as_ref()
            .map(|record| record.runner.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(task.runner.as_str());
        let same_runner = current == runner && !self.assignee_missing(current);
        if !self.is_workspace_owner(who)
            && !crate::ledger::control::same_requester_identity(&task.from, who)
            && !rumi_core::protocol::is_rumi(who)
        {
            return Err("只有工作区主人、任务发起人或 rumi 可以改派".into());
        }
        if rec
            .as_ref()
            .is_some_and(|record| record.has_retired_adapter())
        {
            return Err(crate::ledger::task::RETIRED_ADAPTER.into());
        }
        if rec.is_none() {
            return Err("旧任务缺少账本记录，无法安全改派；请按现行要求重新建卡".into());
        }
        if let Some(record) = rec
            .as_ref()
            .filter(|record| record.awaiting_receipt_review())
        {
            if !record.has_verified_failure() || note.is_none() {
                return Err(record.receipt_review_notice());
            }
            if same_runner {
                self.ensure_independent_verify_allowed(who, record)?;
            }
        } else if same_runner {
            return Err("已经是这个执行者".into());
        }

        let queued: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && (job.id == task.job_id
                        || crate::ledger::task::owner(&self.data, &job.id).as_deref()
                            == Some(task.id.as_str()))
            })
            .cloned()
            .collect();
        for job in &queued {
            self.jobs.remove(&job.id);
        }
        if let Err(error) = self.save_queue() {
            for job in queued {
                self.jobs.insert(job.id.clone(), job);
            }
            return Err(error);
        }

        let mut rec = rec;
        if let Some(record) = rec.as_mut() {
            let previous = record.runner.clone();
            record.runner = runner.to_string();
            record.begin_dispatch(nid());
            record.pause_req = false;
            record.needs_orchestrator = false;
            if record.status != crate::ledger::task::TaskStatus::Running {
                record.status = crate::ledger::task::TaskStatus::Queued;
            }
            if let Some(note) = note {
                record
                    .requirement_updates
                    .push(crate::ledger::task::RequirementUpdate {
                        source: who.to_string(),
                        text: format!("改派说明：{note}"),
                        acceptance: String::new(),
                    });
            }
            record.updated_ms = now_ms();
            if let Err(error) = crate::ledger::task::save(&self.data, record) {
                for job in queued {
                    self.jobs.insert(job.id.clone(), job);
                }
                let _ = self.save_queue();
                return Err(format!("任务记录保存失败：{error}"));
            }
            crate::ledger::task::append_log(
                &self.data,
                &task.id,
                "control:reassign",
                (record.cursor > 0).then_some(record.cursor),
                &task.job_id,
                &format!("{who} 将执行者从 {previous} 改为 {runner}"),
            );
        }

        let origin = crate::ledger::root(&rows, &task.job_id);
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.parent = if task.job_id.is_empty() {
            task.id.clone()
        } else {
            task.job_id.clone()
        };
        let goal = rec
            .as_ref()
            .map(|record| record.goal.as_str())
            .filter(|goal| !goal.is_empty())
            .or_else(|| origin.as_ref().map(|row| row.task.as_str()))
            .unwrap_or(task.title.as_str());
        flags.goal = Some(goal.to_string());
        if let Some(record) = &rec {
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
        }
        flags.edit = self.edit_granted(who, runner);
        let last = if task.result.contains(crate::ledger::task::MISSING_ASSIGNEE)
            || task.result.contains("执行者不在")
            || task.result.contains("等待执行者")
            || task.result.starts_with("排队：")
        {
            ""
        } else {
            task.result.as_str()
        };
        let mut text = crate::ledger::control::resume_prompt(&task.id, goal, last, rec.as_ref());
        if let Some(note) = note {
            text.push_str(&format!("\n\n改派说明：{note}"));
        }
        let (scope, peer) = (task.scope, task.peer.clone());
        if self.assign(runner, scope, who, peer, text, flags).is_none() {
            self.publish_tasks();
            return Err("任务已改派，但新执行者尚未入队".into());
        }
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn review_error(&mut self, asker: &str, message: &str) {
        crate::log_err(&self.data, message);
        self.send_person(
            asker,
            &ServerMsg::Err {
                message: message.to_string(),
            },
        );
    }

    pub(super) fn note(&mut self, text: &str) {
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.to_string(),
            ts,
            tag: String::new(),
            task_id: String::new(),
        });
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts,
                tag: String::new(),
                task_id: String::new(),
            },
            None,
        );
    }

    /// 真建卡之后才把发起发言标成 `assign` + 卡号；没卡就不动。
    /// job id 只是执行链号，写进 `task_id` 会让 `t` 跳卡报「找不到任务」。
    pub(super) fn tag_assign_for_job(&mut self, job_id: &str) {
        self.tag_card_for_job(job_id, rumi_core::protocol::TAG_ASSIGN);
    }

    fn tag_card_for_job(&mut self, job_id: &str, tag: &str) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        if job.submission_id.is_empty() {
            return;
        }
        let Some(card_id) = crate::ledger::task::owner(&self.data, job_id) else {
            return;
        };
        let (scope, id, from, peer) = (
            job.scope,
            job.submission_id.clone(),
            job.asker.clone(),
            job.to.clone(),
        );
        self.retag_msg(scope, &id, &from, peer.as_deref(), &card_id, tag);
    }

    /// 客户端按 id 命中已有的那颗气泡，只换标记，正文与他人可见性不动。
    pub(super) fn retag_msg(
        &mut self,
        scope: Scope,
        id: &str,
        from: &str,
        peer: Option<&str>,
        card_id: &str,
        tag: &str,
    ) {
        let touched = match scope {
            Scope::Room => retag_in(self.room.iter_mut(), id, card_id, tag),
            Scope::Dm => match self
                .dms
                .get_mut(&super::util::pair(from, peer.unwrap_or_default()))
            {
                Some(log) => retag_in(log.iter_mut(), id, card_id, tag),
                None => None,
            },
        };
        let Some((text, from, to, ts, tag)) = touched else {
            return;
        };
        self.save();
        let msg = ServerMsg::Msg {
            id: id.to_string(),
            scope,
            from: from.clone(),
            to: to.clone(),
            text,
            ts,
            tag,
            task_id: card_id.to_string(),
        };
        match scope {
            Scope::Room => self.fanout(&msg, None),
            Scope::Dm => {
                self.send_person(&from, &msg);
                if let Some(to) = to.as_deref() {
                    self.send_person(to, &msg);
                }
            }
        }
    }

    /// 带机器可识别标记的房间提示：`tag`／`task_id` 按来源写进历史与广播，
    /// TUI 靠它把这一行默认收成一条系统提示。
    pub(super) fn note_tagged(&mut self, text: &str, tag: &str, task_id: &str) {
        let ts = now_ms();
        self.push_room(Hist::Sys {
            text: text.to_string(),
            ts,
            tag: tag.to_string(),
            task_id: task_id.to_string(),
        });
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts,
                tag: tag.to_string(),
                task_id: task_id.to_string(),
            },
            None,
        );
    }

    /// 只广播、不写历史：后台 lane 的提示以系统消息即时可见，但不进 hist.json，
    /// 不污染聊天上下文，也不给对方聊天会话增加任何一行。
    pub(super) fn note_live(&mut self, text: &str) {
        self.fanout(
            &ServerMsg::Sys {
                text: text.to_string(),
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            },
            None,
        );
    }

    pub(super) fn record_guard(&mut self, job: &Job, reason: &str) {
        self.record_guard_notice(&job.id, &shown_runner(job), reason);
    }

    fn record_guard_notice(&mut self, source: &str, runner: &str, reason: &str) {
        let id =
            crate::ledger::task::owner(&self.data, source).unwrap_or_else(|| source.to_string());
        if crate::ledger::task::read_log(&self.data, &id)
            .iter()
            .any(|line| {
                line["event"] == "guard" && line["job_id"] == source && line["note"] == reason
            })
        {
            return;
        }
        crate::ledger::task::append_log(&self.data, &id, "guard", None, source, reason);
        self.note(&format!("{runner}：{reason}"));
    }

    /// 正文里点名了一张正在跑的卡，返回该 job id。
    ///
    /// 只认存活的 job：卡已结束就照常走新轮次，不把消息投进死通道。
    fn inflight_card_in(&self, text: &str) -> Option<String> {
        text.split_whitespace()
            .map(|token| token.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '-'))
            .filter(|token| super::lane_yield::is_card_id(token))
            .find(|token| {
                self.jobs
                    .get(*token)
                    .is_some_and(|job| job.life == Life::Inflight)
            })
            .map(str::to_string)
    }

    /// Match the session identity before choosing an in-flight turn.
    pub(super) fn running_session_job(
        &self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<&str>,
        exclude: Option<&str>,
    ) -> Option<&Job> {
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && Some(job.id.as_str()) != exclude
                    && job.runner == runner
                    && job.scope == scope
                    && job.asker == asker
                    && job.to.as_deref() == to
                    && interactive(&self.data, job)
            })
            .min_by_key(|job| job.seq)
    }

    /// 让位交接卡的释放：被让位的那一轮真的收口了才把卡放出去。
    ///
    /// 判据只看一条：老 job 是否还在跑。老 job 在工具边界收口之前，它手上那个
    /// 工具调用还会跑完；卡这时候动手就是同一件事做两遍——建会话、写笔记这类
    /// 写操作不留文件落点，重复执行就等于多做一次。
    ///
    /// 事实清单也在这里重算：收口之后 `tool_event_lines` 才含老 job 的全部落点。
    /// 每次调度都扫一遍，自然也是重启后的自愈：老 job 不在队列里就当场放卡。
    ///
    /// 返回这一轮是否放出过卡（调用方据此广播任务视图）。
    pub(super) fn release_yielded_cards(&mut self) -> bool {
        use crate::ledger::task::{self, TaskStatus};
        let ready: Vec<String> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued)
            .filter(|job| {
                super::lane_yield::yielded_job_of(&job.submission_id).is_some_and(|old| {
                    !self
                        .jobs
                        .get(old)
                        .is_some_and(|old| old.life == Life::Inflight)
                })
            })
            .map(|job| job.id.clone())
            .collect();
        let mut released = false;
        for job_id in ready {
            let Some(card_id) = task::owner(&self.data, &job_id) else {
                continue;
            };
            let Some(mut record) = task::load(&self.data, &card_id) else {
                continue;
            };
            // 已经放出去过的卡不再重算：正文一改，接手者手上的现场就对不上了。
            if record.status != TaskStatus::Planned {
                continue;
            }
            let Some(old_id) = self
                .jobs
                .get(&job_id)
                .and_then(|job| super::lane_yield::yielded_job_of(&job.submission_id))
                .map(str::to_string)
            else {
                continue;
            };
            let facts =
                super::lane_yield::landed_facts(&task::tool_event_lines(&self.data, &old_id));
            record.goal = super::lane_yield::refresh_facts(&record.goal, &facts);
            record.original_request = record.goal.clone();
            record.status = TaskStatus::Queued;
            record.result = "被让位的那一轮已收口，交接卡放行开跑".into();
            record.updated_ms = now_ms();
            if let Err(error) = task::save(&self.data, &record) {
                crate::log_err(
                    &self.data,
                    &format!("让位交接卡释放失败 {card_id}: {error}"),
                );
                continue;
            }
            task::append_log(
                &self.data,
                &card_id,
                "lane_yield_release",
                None,
                &old_id,
                &format!(
                    "老 job {old_id} 已收口，交接卡放行（落点 {} 条）",
                    facts.len()
                ),
            );
            if let Some(job) = self.jobs.get_mut(&job_id) {
                // 卡还没开跑，改正文不影响任何在途的东西。
                job.text = record.goal.clone();
                job.goal = record.goal.clone();
            }
            released = true;
        }
        released
    }

    pub(super) fn assign(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        flags: AskFlags,
    ) -> Option<String> {
        self.assign_checked(runner, scope, asker, to, text, flags)
            .ok()
    }

    pub(super) fn assign_checked(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        mut flags: AskFlags,
    ) -> Result<String, String> {
        if (flags.task || flags.managed) && !flags.parent.is_empty() {
            use crate::ledger::task;
            let owner =
                task::owner(&self.data, &flags.parent).unwrap_or_else(|| flags.parent.clone());
            if let Some(record) =
                task::load(&self.data, &owner).filter(|record| record.awaiting_receipt_review())
            {
                return Err(record.receipt_review_notice());
            }
        }
        let runner = if let Some((_, _, agent)) = rumi_core::protocol::device_agent_parts(runner) {
            flags.rumi = rumi_core::protocol::is_rumi(&agent);
            runner.trim()
        } else if flags.rumi || rumi_core::protocol::is_rumi(runner) {
            flags.rumi = true;
            RUMI
        } else {
            runner.trim()
        };
        if !flags.chat {
            crate::executor::require_task_executor(&self.data, runner)?;
        }
        if flags.chat
            && flags.receipt_review.is_none()
            && !flags.task
            && !flags.managed
            && flags.watch.is_none()
            && flags.parent.is_empty()
            && flags.images.is_empty()
        {
            if let Some(id) = self
                .running_session_job(runner, scope, asker, to.as_deref(), None)
                .map(|job| job.id.clone())
            {
                self.attach_chat_followup(&id, asker, &text, Some(&flags.submission_id));
                return Ok(id);
            }
        }
        let host = match self.runner_host(runner) {
            Some(host) => host,
            None => {
                if let Some(why) = self.assignee_rejection(runner) {
                    let message = format!("{why}；任务未入队");
                    self.review_error(asker, &message);
                    return Err(message);
                }
                String::new()
            }
        };
        if !flags.chat && host == HUB_CHAT_HOST && self.uses_external_executor(runner) {
            let check = self
                .external_backend(runner)
                .and_then(|backend| match backend {
                    super::external_executor::Backend::Process(_, process) => {
                        process.argv(&text).map(|_| ())
                    }
                    super::external_executor::Backend::Python(_) => Ok(()),
                });
            if let Err(error) = check {
                self.review_error(asker, &error);
                return Err(error);
            }
        }
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let dispatch_id = if flags.create_spec.is_some() || flags.require_new_card {
            job_id.clone()
        } else if flags.task || flags.managed {
            crate::ledger::task::owner(&self.data, &flags.parent)
                .or_else(|| (!flags.parent.is_empty()).then(|| flags.parent.clone()))
                .and_then(|id| crate::ledger::task::load(&self.data, &id))
                .map_or_else(String::new, |record| record.dispatch_id)
        } else {
            String::new()
        };
        self.jobs.insert(
            job_id.clone(),
            Job {
                id: job_id.clone(),
                scope,
                asker: asker.to_string(),
                runner: runner.to_string(),
                host,
                execution_device: String::new(),
                to,
                goal: flags.goal.unwrap_or_else(|| text.clone()),
                text,
                room_context: flags.room_context,
                sent_text: String::new(),
                reflection_followup: String::new(),
                images: flags.images,
                answer: String::new(),
                status: String::new(),
                execution: rumi_core::protocol::ExecutionState::Running,
                session_id: String::new(),
                life: Life::Queued,
                seq,
                edit: flags.edit,
                rumi: flags.rumi,
                watch: flags.watch,
                parent: flags.parent,
                task: flags.task,
                chat: flags.chat,
                isolated_stop: false,
                managed: flags.managed,
                cron: flags.cron,
                submission_id: flags.submission_id,
                dispatch_id,
                create_spec: flags.create_spec,
                receipt_review: flags.receipt_review,
                accepted_ms: now_ms(),
                heartbeat_ms: 0,
                foreground: flags.foreground,
                priority: flags.priority,
                resources: flags.resources,
                depends_on: flags.depends_on,
                held: false,
                turn: None,
            },
        );
        let acceptance = flags
            .create_acceptance
            .or_else(|| flags.require_new_card.then(Vec::new));
        if acceptance.is_some() || !interactive(&self.data, &self.jobs[&job_id]) {
            if let Err(message) = self.save_queue() {
                self.jobs.remove(&job_id);
                self.send_person(
                    asker,
                    &ServerMsg::Err {
                        message: message.clone(),
                    },
                );
                return Err(message);
            }
        }
        if let Some(acceptance) = acceptance {
            let job = &self.jobs[&job_id];
            let waiting = self.waiting_reason(job);
            if self
                .archive_card(
                    job,
                    "queued",
                    waiting.as_deref().unwrap_or(""),
                    true,
                    Some(acceptance),
                )
                .is_none()
            {
                self.jobs.remove(&job_id);
                if let Err(message) = self.save_queue() {
                    self.review_error(asker, &message);
                }
                let message = "任务卡或验收清单保存失败，未派发";
                self.review_error(asker, message);
                return Err(message.into());
            }
        } else {
            self.remember_job(&job_id, "queued", "");
        }
        if self.jobs[&job_id].receipt_review.is_none() {
            let runner = shown_runner(self.jobs.get(&job_id).unwrap());
            self.update_status(&job_id, format!("{runner} 已排队，等待调度"));
        }
        // Cron must persist its run ID before anything can launch.
        if !flags.defer_schedule && !self.jobs[&job_id].cron_only() {
            self.schedule();
        }
        Ok(job_id)
    }

    pub(super) fn launch(&mut self, id: &str) -> LaunchResult {
        if self
            .jobs
            .get(id)
            .is_some_and(|job| job.life == Life::Queued && !self.eligible(job))
        {
            return LaunchResult::Blocked;
        }
        self.launch_eligible(id)
    }

    pub(super) fn launch_eligible(&mut self, id: &str) -> LaunchResult {
        let Some(job) = self.jobs.get(id) else {
            return LaunchResult::Handled;
        };
        let queued = job.life == Life::Queued;
        let persist_dequeue = queued && !interactive(&self.data, job);
        let asker = job.asker.clone();
        let (host, request) = match self.job_request(id) {
            Ok(Some(request)) => request,
            Ok(None) => return LaunchResult::Blocked,
            Err(message) => {
                crate::log_err(&self.data, &message);
                self.send_person(
                    &asker,
                    &ServerMsg::Err {
                        message: message.clone(),
                    },
                );
                if let Some(job) = self.jobs.remove(id) {
                    self.settle(
                        job,
                        Phase::Error,
                        format!("{}{message}", crate::agent::llm::STARTUP_FAILED),
                        None,
                    );
                }
                return LaunchResult::Handled;
            }
        };
        let local_device = self.local_execution_device().unwrap_or_default().to_owned();
        let job = self.jobs.get_mut(id).unwrap();
        job.life = Life::Inflight;
        job.host = host.clone();
        job.execution_device = if host == HUB_CHAT_HOST {
            local_device
        } else {
            self.seats
                .get(&host)
                .map(|seat| seat.device.clone())
                .unwrap_or_default()
        };
        if persist_dequeue {
            if let Err(message) = self.save_queue() {
                let job = self.jobs.get_mut(id).unwrap();
                job.life = Life::Queued;
                job.execution_device.clear();
                self.send_person(&asker, &ServerMsg::Err { message });
                return LaunchResult::QueueWriteFailed;
            }
        }
        if queued {
            self.remember_job(id, "inflight", "");
        }
        if self.jobs[id].receipt_review.is_none() {
            let runner = shown_runner(&self.jobs[id]);
            let status = match &request {
                Some(ServerMsg::Job { text, .. }) => {
                    format!("{runner} 正在接通（{}）", crate::agent::llm::one_line(text))
                }
                _ => format!("{runner} 正在处理（Hub 直达）"),
            };
            self.update_status(id, status);
        }
        let Some(request) = request else {
            self.launch_local_chat(id, self.jobs[id].text.clone(), Vec::new());
            return LaunchResult::Handled;
        };
        if self.jobs.get(id).is_some_and(|job| job.chat) {
            let ServerMsg::Job { text, images, .. } = request else {
                return LaunchResult::Handled;
            };
            self.launch_local_chat(id, text, images);
            return LaunchResult::Handled;
        }
        if host == HUB_CHAT_HOST {
            self.launch_local_job(id, request);
            return LaunchResult::Handled;
        }
        self.send_to(&host, &request);
        LaunchResult::Handled
    }

    pub(super) fn uses_external_executor(&self, executor: &str) -> bool {
        !rumi_core::protocol::is_rumi(executor) && !self.has_local_turn_manifest(executor)
    }

    fn external_backend(&self, runner: &str) -> Result<super::external_executor::Backend, String> {
        use super::external_executor::Backend;
        if let Some((directory, process)) = crate::executor::local_process(&self.data, runner)? {
            return Ok(Backend::Process(directory, process));
        }
        crate::executor::python_adapter(&self.data, runner)?
            .map(Backend::Python)
            .ok_or_else(|| format!("执行器 {runner} 未登记，任务未执行"))
    }

    fn launch_local_job(&mut self, id: &str, request: ServerMsg) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.local_job_cancels.insert(job.id.clone(), cancel_tx);
        let event_tx = self.local_job_tx.clone();
        let runner = job.runner.clone();
        let execution_device = job.execution_device.clone();
        let edit = job.edit;
        if self.uses_external_executor(&runner) {
            let backend = self.external_backend(&runner);
            tokio::spawn(super::external_executor::run(
                id.into(),
                backend,
                request,
                cancel_rx,
                event_tx,
            ));
            return;
        }
        tokio::spawn(async move {
            let (net_tx, mut net_rx) = mpsc::channel(64);
            let forward = async {
                while let Some(msg) = net_rx.recv().await {
                    if event_tx.send(LocalJobEvent::Client(msg)).is_err() {
                        break;
                    }
                }
            };
            let work = crate::client::execution::run_from_server_job(
                request,
                &runner,
                execution_device,
                cancel_rx,
                net_tx,
                edit,
            );
            tokio::join!(work, forward);
        });
    }

    /// Direct session actions need a host but no executor message.
    pub(super) fn job_request(
        &self,
        id: &str,
    ) -> Result<Option<(String, Option<ServerMsg>)>, String> {
        let Some(job) = self.jobs.get(id) else {
            return Ok(None);
        };
        if !job.chat {
            crate::executor::require_task_executor(&self.data, &job.runner)?;
        }
        let Some(host) = self.runner_host_for_job(job) else {
            return Ok(None);
        };
        let runner = job.runner.clone();
        let local_voice = (host == HUB_CHAT_HOST)
            .then(|| self.local_turn_alias(&runner))
            .flatten();
        let voice = if let Some(voice) = local_voice.or_else(|| self.qualified_voice(&runner)) {
            voice
        } else if job.chat {
            shown_runner(job)
        } else if host == runner || job.rumi {
            String::new()
        } else {
            runner.clone()
        };
        let scope = job.scope;
        let asker = job.asker.clone();
        let to = job.to.clone();
        let mut text = job.text.clone();
        let mcp_config = if job.chat {
            None
        } else {
            self.mcp_configs
                .get(&asker)
                .map(|config| config.raw().to_owned())
        };
        let runner_device = self
            .seats
            .get(&host)
            .map(|seat| seat.device.trim().to_string())
            .filter(|device| !device.is_empty())
            .or_else(|| {
                rumi_core::protocol::device_agent_parts(&runner).map(|(_, device, _)| device)
            })
            .unwrap_or_default();
        if let Some(hint) =
            super::link_mcp::executor_hint_sentence(&self.data, &runner_device, &text)
        {
            text.push_str("\n\n");
            text.push_str(&hint);
        }
        if let Some(context) = &job.room_context {
            text.push_str("\n\n【房间上下文，仅供参考】\n");
            text.push_str(context);
        }
        let images = job.images.clone();
        let edit = job.edit;
        let rumi = job.rumi;
        let chat = job.chat;
        let task =
            job.managed || job.cron_only() || job.submission_id.starts_with("manual-continue:");
        let foreground = job.foreground;
        // 只给前台执行器带最近聊天；Hub 会话读自己的归档，后台任务读任务线。
        let mut transcript = if foreground && !chat {
            self.transcript(scope, &asker, &runner)
        } else {
            Vec::new()
        };
        if scope == Scope::Room
            && !chat
            && !(host == HUB_CHAT_HOST && self.uses_external_executor(&runner))
        {
            let owner = crate::ledger::job_root_sender(&self.data, id);
            let agents: Vec<_> = self
                .backend_rows()
                .into_iter()
                .map(|backend| {
                    let duty = if backend.name == RUMI {
                        None
                    } else {
                        crate::executor::read_duty(&self.data, &backend.name)
                            .map(|body| crate::clip_head(&body, 600))
                    };
                    serde_json::json!({"name": backend.name, "state": backend.state, "duty": duty})
                })
                .collect();
            // 只交代本任务自己，不附带同一个人的其他任务，避免执行时串到别的任务。
            transcript.push(Line {
                from: crate::hub::TASK_FROM.into(),
                text: serde_json::json!({
                    "request_id": id, "from": owner.as_deref().unwrap_or(&asker),
                    "related_task": job.parent, "goal": job.goal,
                    "agents": agents,
                })
                .to_string(),
            });
        }
        if !chat && !foreground {
            let manual = job
                .submission_id
                .starts_with(crate::task_ops::CONTINUE_SUBMISSION_PREFIX);
            let record = crate::ledger::task::owner(&self.data, id)
                .and_then(|task_id| crate::ledger::task::load(&self.data, &task_id))
                .or_else(|| crate::ledger::task::load(&self.data, id));
            if record
                .as_ref()
                .is_some_and(|record| record.has_retired_adapter())
                || (manual
                    && crate::task_ops::ContinueRequest::decode(&job.text)?.is_some_and(
                        |request| {
                            !matches!(request.kind.as_str(), "llm" | crate::task_ops::THREAD_KIND)
                        },
                    ))
            {
                return Err(crate::ledger::task::RETIRED_ADAPTER.into());
            }
            if manual {
                transcript.push(Line {
                    from: crate::task_ops::CONTINUE_FROM.into(),
                    text: job.text.clone(),
                });
            }
            if let Some(record) = record {
                let mut state = crate::ledger::context::task_state(&record);
                if let Some(body) = dispatch_input_excerpt(&self.data, &record) {
                    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&state) {
                        value["input_body"] = serde_json::json!(body);
                        state = value.to_string();
                    }
                }
                transcript.push(Line {
                    from: crate::ledger::context::STATE_FROM.into(),
                    text: state,
                });
            }
        }
        let prior = if rumi && !task && !chat {
            self.peer_progress(id, &runner)
        } else {
            String::new()
        };
        let (duty, rules_scope) =
            crate::executor::executor_prompt(&self.data, rumi, &voice, &runner)?;
        Ok(Some((
            host,
            Some(ServerMsg::Job {
                job_id: id.to_string(),
                scope,
                asker,
                to,
                text,
                mcp_config,
                images,
                transcript,
                edit,
                rumi,
                review: false,
                voice,
                prior,
                duty,
                rules_scope,
                chat,
                task,
                foreground,
                cron: job.cron,
            }),
        )))
    }

    pub(super) fn peer_progress(&self, id: &str, runner: &str) -> String {
        self.jobs
            .values()
            .filter(|j| j.id != id && j.runner == runner && j.rumi && j.life == Life::Inflight)
            .min_by_key(|j| j.seq)
            .map(progress_line)
            .unwrap_or_default()
    }

    pub(super) fn promote(&mut self, _runner: &str) {
        if let Err(message) = self.save_queue() {
            self.note(&message);
            return;
        }
        self.schedule();
    }

    pub(super) fn emit_terminal(&mut self, job: &Job, phase: Phase, text: String) {
        self.emit_terminal_with_archive_detail(job, phase, text, None, None);
    }

    fn emit_terminal_with_archive_detail(
        &mut self,
        job: &Job,
        phase: Phase,
        text: String,
        archive_detail: Option<&str>,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
    ) -> Phase {
        self.emit_terminal_as(job, phase, text, archive_detail, gateway_diag, None)
    }

    fn emit_terminal_as(
        &mut self,
        job: &Job,
        mut phase: Phase,
        mut text: String,
        archive_detail: Option<&str>,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
        card_phase: Option<&str>,
    ) -> Phase {
        if job.cron_only() {
            self.settle_cron_job(job, phase, &text);
            return phase;
        }
        let record = self.archive_card(
            job,
            card_phase.unwrap_or_else(|| crate::ledger::phase_name(phase)),
            archive_detail.unwrap_or(&text),
            true,
            None,
        );
        let rejected = record.as_ref().filter(|record| {
            phase == Phase::Done
                && !job.chat
                && record.status != crate::ledger::task::TaskStatus::Done
        });
        if let Some(record) = rejected {
            let should_review = record.delivery_job == job.id
                && record.awaiting_receipt_review()
                && record.confirmation.is_none()
                && !record.has_verified_failure();
            phase = Phase::Error;
            text = unsettled_card_report(record);
            if should_review {
                match self.queue_receipt_recheck(&record.source.from, record, true) {
                    Ok(_) => {
                        text = format!(
                            "任务 {} 已收到回执，自动只读复核已排队；不重跑原执行。",
                            record.id
                        );
                    }
                    Err(reason) => {
                        text = format!(
                            "任务 {} 本轮未结案（{}）：已收到回执，原执行不重跑；自动只读复核未派发：{reason}",
                            record.id, record.display_status(),
                        );
                        if let Some(receipt) = record.receipt_ref() {
                            self.note_receipt_review(&record.id, &receipt, &text);
                        }
                    }
                }
            }
        }
        if card_phase.is_some()
            && record.as_ref().map(|record| record.display_status()) != card_phase
        {
            text = format!("结案状态未确认，请核对任务卡：{text}");
        }
        let watch = job.watch.clone();
        let lane = Some(hidden_report(job));
        let report = self.terminal_report(job, phase, &text);
        let (tag, task_id) = self.result_marker(job);
        self.publish(
            ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: report,
                ts: now_ms(),
                gateway_diag,
                details: None,
                tag,
                task_id,
            },
            watch.as_deref(),
            lane,
            interactive_turn(job),
            rejected.map(|record| record.display_status()).or_else(|| {
                card_phase.and_then(|_| record.as_ref().map(|record| record.display_status()))
            }),
        );
        phase
    }

    pub(super) fn check_receipt_review(
        &self,
        record: &crate::ledger::task::TaskRecord,
    ) -> Result<(), String> {
        use crate::security::perm::{self, Lane, PermissionPolicy};

        let readable = readable_receipt_checks(record);
        if readable.is_empty() {
            let manual: Vec<_> = record
                .current_acceptance_checks()
                .into_iter()
                .filter(|item| item.result == "unverified")
                .filter_map(|item| {
                    independent_evidence_gap(&item.text)
                        .map(|reason| format!("{} — {reason}", item.text))
                })
                .collect();
            let notice = "没有可自动只读复核的验收项；请由独立验收方引用当前回执提交 rumi_task.verify，原执行不重跑。";
            return Err(if manual.is_empty() {
                notice.into()
            } else {
                format!("{notice}\n{}", manual.join("\n"))
            });
        }
        if let Some(ids) = ledger_review_targets(record)? {
            if crate::ledger::task::ledger_checks(&ids, &record.acceptance)?
                .iter()
                .any(|(check, _)| readable.iter().any(|text| text == check))
            {
                return Ok(());
            }
            return Err("账本状态已核对；其余验收项请由独立验收方补证。".into());
        }
        if record
            .dispatch_spec
            .as_ref()
            .is_some_and(|spec| spec.output.reference.starts_with("inline:"))
        {
            return Err("内联交付没有本地文件；请独立核对当前回执或绑定会话后补验。".into());
        }
        if let Err(reason) = local_review_output(&self.data, record) {
            return Err(reason);
        }
        let policy = perm::load(Some(&self.data), Lane::Session);
        if !policy.allow("read") && !policy.allow("search") {
            return Err("会话权限未放行 read 或 search。".into());
        }
        if policy.allow("search")
            && !git_zero_match_checks(record).is_empty()
            && review_worktree(&self.data, record).is_some()
        {
            return Ok(());
        }
        if !crate::agent::model_gateway::config_from(&self.data)?
            .is_some_and(|config| config.enable_rig_loop)
        {
            return Err("未配置或启用 Rig 只读复核。".into());
        }
        Ok(())
    }

    fn note_receipt_review(
        &self,
        id: &str,
        receipt: &rumi_core::protocol::TaskReceiptRef,
        note: &str,
    ) {
        if let Err(error) = crate::ledger::task::note_receipt_review(&self.data, id, receipt, note)
        {
            crate::log_err(&self.data, &format!("任务 {id} 复核状态保存失败：{error}"));
        }
    }

    /// 回灌行的身份：任务类 job 的终态结论是系统提示，不是人发言。
    ///
    /// 写入端一次定性，显示端就不必再从正文里猜——猜法每来一个新写入方就要加一条。
    /// 卡号有就带上（通知行靠它取卡名）；没有卡的维护类 job 也照样标成结果行。
    fn result_marker(&self, job: &Job) -> (String, String) {
        if !(job.task || job.managed) {
            return (String::new(), String::new());
        }
        let card = crate::ledger::task::owner(&self.data, &job.id).unwrap_or_default();
        (rumi_core::protocol::TAG_RESULT.to_string(), card)
    }

    /// 客户端/执行者断线。任务类 job 落成 paused（可续跑，不记 error）；
    /// 普通派发仍记「断线取消」，由客户端重连后重发，避免出现第二条链。
    /// 线上仍推 Error「断线取消」给在线客户端，旧客户端据此停止跟踪。
    pub(super) fn end_disconnected(&mut self, job: &Job) {
        if !(job.task || job.managed) {
            self.emit_terminal(job, Phase::Error, DISCONNECTED.into());
            return;
        }
        // Prog 也会进 hist；ts 取在落盘之前，合并时同 id 以更晚/同时的 log/jobs 为准。
        let ts = now_ms();
        self.archive(job, "paused", &disconnect_pause_note(job, ts));
        let report = DISCONNECTED.to_string();
        self.publish(
            ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase: Phase::Error,
                text: report,
                ts,
                gateway_diag: None,
                details: None,
                tag: String::new(),
                task_id: String::new(),
            },
            job.watch.as_deref(),
            Some(hidden_report(job)),
            None,
            None,
        );
    }

    /// `/stop` 和普通终态分开。停不进闭环。

    pub(super) fn finish_inflight(
        &mut self,
        host: &str,
        job_id: &str,
        mut phase: Phase,
        mut text: String,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
    ) {
        self.local_job_cancels.remove(job_id);
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        if job_host(job) != host || job.life != Life::Inflight {
            return;
        }
        if job.isolated_stop {
            phase = Phase::Error;
            text = STOPPED.into();
        }
        if job.cron_only() || job.receipt_review.is_some() {
            if phase == Phase::Done && text.is_empty() {
                text = job.answer.clone();
            }
            let job = self.jobs.remove(job_id).expect("validated inflight job");
            self.followups.remove(job_id);
            self.settle(job, phase, text, gateway_diag);
            return;
        }
        // cron 卡在客户端本地队列等太久被跳过：落 paused，不记 error——定时任务下一轮
        // 自己会再来，计一次失败只会污染台账。文本前缀由客户端专属发送，模型不会产出。
        if phase == Phase::Error && text.starts_with(rumi_core::protocol::QUEUE_SKIPPED) {
            let Some(job) = self.jobs.remove(job_id) else {
                return;
            };
            let runner = job.runner.clone();
            self.archive(&job, "paused", &text);
            let ts = now_ms();
            self.publish(
                ServerMsg::Prog {
                    job_id: job.id.clone(),
                    scope: job.scope,
                    asker: job.asker.clone(),
                    runner: shown_runner(&job),
                    to: job.to.clone(),
                    phase,
                    text,
                    ts,
                    gateway_diag,
                    details: None,
                    tag: String::new(),
                    task_id: String::new(),
                },
                job.watch.as_deref(),
                Some(hidden_report(&job)),
                None,
                None,
            );
            self.promote(&runner);
            return;
        }
        if phase == Phase::Error
            && text == crate::agent::llm::EXECUTION_TOOLS_REQUIRED
            && !job.chat
            && !job.foreground
        {
            self.reject_toolless_job(host, job_id);
            return;
        }
        if phase == Phase::Done && text.is_empty() {
            text = job.answer.clone();
        }
        if !job.submission_id.starts_with("manual-continue:") {
            if let Some(reason) = execution_report::guard_reason(&text) {
                let job = job.clone();
                self.record_guard(&job, &reason);
                return;
            }
        }
        if phase == Phase::Done
            && (job.managed || job.task)
            && !job.chat
            && !job.foreground
            && !job
                .submission_id
                .starts_with(crate::task_ops::CONTINUE_SUBMISSION_PREFIX)
        {
            if let Some(report) = execution_report::not_executed_report(&text) {
                let card = self.task_record_for_gate(job).filter(|card| {
                    card.status == crate::ledger::task::TaskStatus::Running
                        && card.dispatch_id == job.dispatch_id
                        && !self.jobs.values().any(|other| {
                            other.id != job.id
                                && card_owner(&self.data, other).as_deref()
                                    == Some(card.id.as_str())
                        })
                });
                if let Some(card) = card {
                    let result = report.and_then(|report| {
                        crate::ledger::task::check_not_executed(&self.data, &card, job_id)?;
                        Ok(report)
                    });
                    let (status, report) = match result {
                        Ok(report) => ("not_executed", report),
                        Err(reason) => ("failed", format!("未执行回执未采纳：{reason}")),
                    };
                    let job = self.jobs.remove(job_id).expect("inflight job");
                    self.followups.remove(job_id);
                    self.emit_terminal_as(
                        &job,
                        Phase::Error,
                        report,
                        None,
                        gateway_diag,
                        Some(status),
                    );
                    self.promote(&job.runner);
                    return;
                }
                phase = Phase::Error;
                text = "未执行回执未采纳：不属于当前独占执行批次".into();
            }
        }
        if phase == Phase::Done && !job.chat && (job.managed || job.task) {
            if let Some(claim) =
                crate::ledger::task::unsupported_completion(&self.data, job_id, &text)
            {
                if let Some(task_id) = card_owner(&self.data, job) {
                    crate::ledger::task::append_log(
                        &self.data,
                        &task_id,
                        "unverified_executor_report",
                        None,
                        job_id,
                        &text,
                    );
                }
                phase = Phase::Error;
                text = format!("完成声明未验证：{claim}缺少本轮对应的成功工具回执");
            }
        }
        let stop = phase == Phase::Error && text == STOPPED;
        let Some(job) = self.jobs.remove(job_id) else {
            return;
        };
        // 没确认插入的追问：被停止的轮次留在任务线里不再续跑，正常结束的在同一任务线上续跑一轮。
        let leftovers = self.followups.remove(job_id).unwrap_or_default();
        let runner = job.runner.clone();
        if stop && !job.chat && !job.submission_id.starts_with("manual-continue:") {
            self.emit_terminal(&job, phase, text);
            self.promote(&runner);
            return;
        }
        self.settle(job, phase, text, gateway_diag);
        if !stop && !leftovers.is_empty() {
            self.requeue_followups(leftovers);
        }
    }

    pub(super) fn settle(
        &mut self,
        mut job: Job,
        phase: Phase,
        full: String,
        gateway_diag: Option<rumi_core::protocol::GatewayDiag>,
    ) {
        if let Some(review) = &job.receipt_review {
            self.settle_receipt_review(&job, review, phase, &full);
            self.promote(&job.runner);
            return;
        }
        if job.cron_only() {
            self.settle_cron_job(&job, phase, &full);
            self.promote(&job.runner);
            return;
        }
        let gateway_archive_detail = gateway_diag
            .as_ref()
            .filter(|_| phase == Phase::Error)
            .map(|diag| gateway_diag_archive_detail(&full, diag));
        if job.submission_id.starts_with("manual-continue:") {
            let request = crate::task_ops::ContinueRequest::decode(&job.text);
            match request {
                Ok(Some(request)) => {
                    let conclusion = full.clone();
                    let reported = self.emit_terminal_with_archive_detail(
                        &job,
                        phase,
                        conclusion.clone(),
                        gateway_archive_detail.as_deref(),
                        gateway_diag.clone(),
                    );
                    if let Some(mut record) =
                        crate::ledger::task::load(&self.data, &request.task_id)
                    {
                        let conclusion = if reported == phase {
                            conclusion
                        } else {
                            unsettled_card_report(&record)
                        };
                        let note = format!(
                            "你说了什么：\n{}\n→ 得到什么结论：\n{conclusion}",
                            request.text
                        );
                        crate::ledger::task::append_log(
                            &self.data,
                            &record.id,
                            "continue_result",
                            None,
                            &job.id,
                            &note,
                        );
                        let n = record
                            .events
                            .last()
                            .map_or(1, |event| event.n.saturating_add(1));
                        record.events.push(crate::ledger::task::TaskStep {
                            n,
                            title: "手动继续：输入 → 结论".into(),
                            summary: note,
                            job_id: job.id.clone(),
                            agent: job.runner.clone(),
                            status: if reported == Phase::Done {
                                crate::ledger::task::StepStatus::Done
                            } else {
                                crate::ledger::task::StepStatus::Failed
                            },
                            started_ms: job.accepted_ms,
                            ended_ms: now_ms(),
                            ..Default::default()
                        });
                        if let Err(error) = crate::ledger::task::save(&self.data, &record) {
                            crate::log_err(&self.data, &format!("继续结论保存失败：{error}"));
                            self.send_person(
                                &job.asker,
                                &ServerMsg::Err {
                                    message: format!("继续结论保存失败：{error}"),
                                },
                            );
                        }
                    } else {
                        let message = "原任务记录丢失，继续结论未能回写".to_string();
                        crate::log_err(&self.data, &message);
                        self.send_person(&job.asker, &ServerMsg::Err { message });
                    }
                    self.publish_tasks();
                }
                _ => {
                    self.emit_terminal_with_archive_detail(
                        &job,
                        Phase::Error,
                        "手动继续请求损坏，未自动续跑".into(),
                        gateway_archive_detail.as_deref(),
                        gateway_diag.clone(),
                    );
                }
            }
            self.promote(&job.runner);
            return;
        }
        if let Some(reason) = execution_report::guard_reason(&full) {
            self.record_guard(&job, &reason);
            return;
        }
        if job.chat {
            let report = if phase == Phase::Done {
                crate::ledger::task::chat_task_report(&self.data, &job.id, &full)
                    .unwrap_or_else(|| full.clone())
            } else {
                full.clone()
            };
            self.emit_terminal_with_archive_detail(
                &job,
                phase,
                report.clone(),
                gateway_archive_detail.as_deref(),
                gateway_diag.clone(),
            );
            if phase == Phase::Done {
                self.retire_superseded_queued_jobs(&job);
                let question = if job.reflection_followup.is_empty() {
                    std::borrow::Cow::Borrowed(job.text.as_str())
                } else {
                    std::borrow::Cow::Owned(format!(
                        "{}\n\n执行中追问：{}",
                        crate::clip_head(&job.text, 900),
                        job.reflection_followup,
                    ))
                };
                self.reflect_on_chat(&job.asker, &job.id, &question, &report);
            }
            if interactive(&self.data, &job) {
                self.schedule();
            } else {
                self.promote(&job.runner);
            }
            return;
        }
        if phase == Phase::Error && full.starts_with(crate::agent::llm::STARTUP_FAILED) {
            self.emit_terminal_with_archive_detail(
                &job,
                phase,
                full,
                gateway_archive_detail.as_deref(),
                gateway_diag.clone(),
            );
            self.promote(&job.runner);
            return;
        }
        let empty = full.trim().is_empty();
        let blocked = if phase == Phase::Error {
            Some(failure_reason(&full, "执行任务失败"))
        } else if empty && (job.task || job.managed || !job.parent.is_empty()) {
            Some("执行未返回交付回执".into())
        } else {
            None
        };
        job.task |= phase == Phase::Error;
        if let Some(reason) = blocked {
            self.emit_terminal(&job, Phase::Error, room_line(full.trim(), &reason));
            self.mark_blocked(&job, &reason);
            if let Some(task_id) = crate::ledger::task::owner(&self.data, &job.id) {
                self.stop_chain_on_pending_gate(&task_id, &job.id);
            }
        } else {
            let shown = room_line(&full, if empty { "已完成" } else { "已验收" });
            let reported = self.emit_terminal_with_archive_detail(
                &job,
                phase,
                shown.clone(),
                gateway_archive_detail.as_deref(),
                gateway_diag,
            );
            if reported == Phase::Done {
                if job.task && !empty {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, &shown);
                }
                self.retire_superseded_queued_jobs(&job);
            }
        }
        self.promote(&job.runner);
    }

    fn settle_receipt_review(
        &mut self,
        job: &Job,
        review: &ReceiptReview,
        phase: Phase,
        text: &str,
    ) {
        use crate::ledger::task::{self, TaskStatus};
        let Some(record) = current_receipt_review(&self.data, review) else {
            self.archive_card(
                job,
                "cleared",
                "回执或验收项已变更，已跳过旧复核",
                false,
                None,
            );
            return;
        };
        let reported = if phase == Phase::Done {
            parse_receipt_review_results(text)
        } else {
            Err(crate::clip_head(text, 300))
        };
        let outcome = (|| -> Result<task::TaskRecord, String> {
            if let Some(ids) = ledger_review_targets(&record)? {
                reported.as_ref().map_err(Clone::clone)?;
                let checks = task::ledger_checks(&ids, &record.acceptance)?;
                let results = task::review_ledger_delivery(&self.data, &record, &ids, checks)?;
                return self
                    .apply_task_verification(
                        &job.asker,
                        &review.task_id,
                        results,
                        Some(review.receipt.clone()),
                    )
                    .map(|(record, _)| record);
            }
            if review.checked.is_empty() {
                if let Err(reason) = &reported {
                    return Err(reason.clone());
                }
            }
            let output = local_review_output(&self.data, &record).ok();
            let worktree = review_worktree(&self.data, &record);
            let mut results = review_results(
                &record,
                reported.as_deref().unwrap_or(&[]),
                &review.evidence,
                output.as_deref(),
                worktree.as_deref(),
            );
            if output.is_some() {
                for result in &mut results {
                    if let Some(checked) = review.checked.iter().find(|row| row.text == result.text)
                    {
                        *result = checked.clone();
                    }
                }
            }
            self.apply_task_verification(
                &job.asker,
                &review.task_id,
                results,
                Some(review.receipt.clone()),
            )
            .map(|(record, _)| record)
        })();
        let note = match &outcome {
            Ok(verified) if verified.status == TaskStatus::Done => {
                "独立只读复核通过，任务已结案。".into()
            }
            Ok(verified) => {
                let message = if let Err(reason) = &reported {
                    format!("已保留可独立核实的结果；其余复核未完成：{reason}")
                } else {
                    "独立只读复核已回写".into()
                };
                let note = format!("{message}，任务仍为 {}。", verified.status.as_str());
                self.note_receipt_review(&verified.id, &review.receipt, &note);
                format!("{note}\n{}", verified.verification_gap_summary())
            }
            Err(reason) => {
                let note =
                    format!("独立只读复核未完成：{reason}；可重试 /verify，或由独立验收方补证。");
                self.note_receipt_review(&record.id, &review.receipt, &note);
                note
            }
        };
        let status = if outcome.is_ok() { "done" } else { "failed" };
        self.archive_card(job, status, &note, false, None);
        task::append_log(
            &self.data,
            &record.id,
            "receipt_recheck",
            None,
            &job.id,
            &note,
        );
        self.publish_tasks();
    }

    /// 同任务已有更新的执行项完成时，清理更早入队且仍在排队的旧 job，避免之后被再次拉起造成双答。
    fn retire_superseded_queued_jobs(&mut self, completed: &Job) {
        let owner = crate::ledger::task::owner(&self.data, &completed.id);
        let stale_ids: Vec<String> = self
            .jobs
            .values()
            .filter(|other| {
                other.id != completed.id
                    && other.life == Life::Queued
                    && other.seq < completed.seq
                    && ((!completed.parent.is_empty()
                        && (other.id == completed.parent || other.parent == completed.parent))
                        || owner.as_deref().is_some_and(|root| {
                            other.id == root
                                || crate::ledger::task::owner(&self.data, &other.id).as_deref()
                                    == Some(root)
                        }))
            })
            .map(|other| other.id.clone())
            .collect();
        if stale_ids.is_empty() {
            return;
        }
        for id in &stale_ids {
            self.jobs.remove(id);
            self.followups.remove(id);
        }
        if let Err(error) = self.save_queue() {
            crate::log_err(&self.data, &format!("清理旧排队任务失败：{error}"));
        }
    }

    fn task_record_for_gate(&self, job: &Job) -> Option<crate::ledger::task::TaskRecord> {
        for owner in [job.id.as_str(), job.parent.as_str()]
            .into_iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| crate::ledger::task::owner(&self.data, id))
        {
            if let Some(record) = crate::ledger::task::load(&self.data, &owner) {
                return Some(record);
            }
        }
        crate::ledger::task::load(&self.data, &job.id)
    }

    /// 门禁打回只在卡上真有待确认问题时才停同链：没有待决只是这一条卡住，不该连坐。
    /// 早先是无条件取消，一次误判就把同链在途任务一起停掉了。
    fn stop_chain_on_pending_gate(&mut self, task_id: &str, requester_job: &str) {
        let confirmed = crate::ledger::task::load(&self.data, task_id)
            .is_some_and(|record| record.confirmation.is_some());
        if !confirmed {
            return;
        }
        let cancelled = self.cancel_task_chain_for_followup(task_id, requester_job);
        if cancelled > 0 {
            crate::ledger::task::append_log(
                &self.data,
                task_id,
                "pending_gate",
                None,
                requester_job,
                &format!("检测到待决，已停止同链 {} 条在途任务", cancelled),
            );
        }
    }

    fn cancel_task_chain_for_followup(&mut self, task_id: &str, requester_job: &str) -> usize {
        let mut cancelled = 0usize;
        let mut queued = Vec::new();
        for (id, job) in &self.jobs {
            if job.id == requester_job
                || job.foreground
                || job.chat
                || crate::ledger::task::owner(&self.data, id).as_deref() != Some(task_id)
            {
                continue;
            }
            queued.push((id.clone(), job.life == Life::Inflight));
        }
        for (id, inflight) in queued {
            if inflight {
                if let Some(job) = self.jobs.get_mut(&id) {
                    job.isolated_stop = true;
                    let host = job_host(job).to_string();
                    let job_id = job.id.clone();
                    self.send_job_cancel(&host, job_id);
                    cancelled += 1;
                }
                continue;
            }
            if let Some(job) = self.jobs.remove(&id) {
                self.emit_terminal(&job, Phase::Error, STOPPED.into());
                cancelled += 1;
            }
        }
        if cancelled > 0 {
            if let Err(error) = self.save_queue() {
                crate::log_err(&self.data, &format!("重发前取消旧任务保存失败：{error}"));
            }
        }
        cancelled
    }

    pub(super) fn task_has_pending_gate(&self, task_id: &str) -> bool {
        self.pending_task_question(task_id).is_some()
    }

    fn pending_task_question(&self, task_id: &str) -> Option<rumi_core::protocol::TaskQuestion> {
        let record = crate::ledger::task::load(&self.data, task_id)?;
        crate::ledger::control::pending_confirmation(&record).map(|c| c.question.clone())
    }

    fn pending_gate_notice(
        &mut self,
        job: &Job,
        task_id: &str,
        question: &rumi_core::protocol::TaskQuestion,
    ) {
        let reason = format!("{} 待确认", question.prompt);
        let key = format!("{}：{reason}", question.version);
        let seen = crate::ledger::task::read_log(&self.data, task_id)
            .iter()
            .any(|line| {
                line["event"] == "confirmation_notice"
                    && line["job_id"] == question.id
                    && line["note"] == key
            });
        if !seen {
            crate::ledger::task::append_log(
                &self.data,
                task_id,
                "confirmation_notice",
                None,
                &question.id,
                &key,
            );
            self.note(&reason);
        }
        self.tell(job, Phase::Blocked, &question.prompt);
    }

    pub(super) fn mark_blocked(&mut self, job: &Job, reason: &str) {
        let pending = crate::ledger::task::owner(&self.data, &job.id).and_then(|id| {
            self.pending_task_question(&id)
                .map(|question| (id, question))
        });
        // 卡上已经折写过「已做」段时不吞掉交付摘要：原因前置，原摘要原样留在后面。
        let summary = crate::ledger::task::owner(&self.data, &job.id)
            .and_then(|id| crate::ledger::task::load(&self.data, &id))
            .map(|record| record.result)
            .filter(|result| crate::ledger::task_fold::has_done_section(result));
        let result = match summary {
            Some(summary) => format!("{reason}\n\n{}", summary.trim()),
            None => reason.to_string(),
        };
        self.archive(job, "blocked", &result);
        if let Some((id, question)) = pending {
            self.pending_gate_notice(job, &id, &question);
        } else {
            self.tell(job, Phase::Blocked, reason);
        }
    }

    /// 只打给静默派发方。房间正文仍是 Done / Error 那一行。

    pub(super) fn tell(&mut self, job: &Job, phase: Phase, text: &str) {
        let Some(watch) = job.watch.as_deref() else {
            return;
        };
        self.send_to(
            watch,
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: text.to_string(),
                ts: now_ms(),
                gateway_diag: None,
                details: None,
                tag: String::new(),
                task_id: String::new(),
            },
        );
    }

    /// `lane`：终态的调用方带上 job 离开 jobs 表之前的 lane 判定，别指望这里再查一次表。
    /// `turn`：本轮统计，只在交互 lane 带上，落进 hist.json 供 scripts/session-stats.py 统计。
    pub(super) fn publish(
        &mut self,
        mut msg: ServerMsg,
        watch: Option<&str>,
        lane: Option<bool>,
        turn: Option<rumi_core::protocol::TurnStats>,
        card_status: Option<&str>,
    ) {
        let ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
            gateway_diag,
            tag,
            task_id,
            details,
        } = &mut msg
        else {
            return;
        };
        // 后台 lane 的输不写聊天历史（hist.json 零新增）：定时、任务执行、agent 派发
        // 各自走任务线/日志，只在任务页与关注该 job 的会话里展示。
        let hidden = self.report_hidden(job_id, lane);
        if !hidden {
            if *scope == Scope::Room && matches!(phase, Phase::Done | Phase::Error) {
                match super::room_result::for_chat(&self.data, text) {
                    Ok(Some(reference)) => *text = reference,
                    Ok(None) => {}
                    Err(error) => {
                        crate::log_err(&self.data, &format!("保存房间长回复失败：{error}"));
                    }
                }
            }
            let tool_actions = if matches!(phase, Phase::Done | Phase::Error) {
                crate::ledger::task::tool_history(&self.data, job_id)
            } else {
                Vec::new()
            };
            *details = rumi_core::protocol::TurnDetails::new(turn, tool_actions.clone());
            let hist = Hist::Prog {
                job_id: job_id.clone(),
                scope: *scope,
                asker: asker.clone(),
                runner: runner.clone(),
                to: to.clone(),
                phase: *phase,
                text: text.clone(),
                ts: *ts,
                gateway_diag: gateway_diag.clone(),
                turn,
                tool_actions,
                card_status: card_status.map(str::to_string),
                tag: tag.clone(),
                task_id: task_id.clone(),
            };
            if *scope == Scope::Room {
                self.push_room(hist);
            } else if let Some(other) = to.as_deref().or(Some(asker.as_str())) {
                self.push_dm(asker, other, hist);
            }
        }
        self.relay_prog(&msg, watch);
    }

    /// 这条回报要不要挡在聊天历史之外。job 还在表里就按来源判；已经落幕的 job 由调用方
    /// 带上离开表前的判定（`lane`，见 `hidden_report`）；两者都缺席时按 `ledger`
    /// 归属兜底——卡上那几类一律算后台，免得「已停止」这类回报漏进房间。
    fn report_hidden(&self, job_id: &str, lane: Option<bool>) -> bool {
        if let Some(hidden) = lane {
            return hidden;
        }
        if let Some(job) = self.jobs.get(job_id) {
            return hidden_report(job);
        }
        matches!(
            crate::ledger::find(&self.data, job_id),
            crate::ledger::Found::One(row)
                if row.kind == "review"
                    || (row.kind == "managed_task"
                        && row
                            .submission_id
                            .starts_with(crate::ledger::task::CRON_SUBMISSION))
        )
    }

    /// 终态回报自己带出处：`phase=error` 只剩「已停止」「断线取消」或空串时，补上卡号与
    /// 失败摘要，别让记录里只剩两个字。归档仍用原文本，卡片状态判定不变。
    fn terminal_report(&self, job: &Job, phase: Phase, text: &str) -> String {
        if phase != Phase::Error {
            return text.to_string();
        }
        let head = text.trim();
        if !head.is_empty() && head != STOPPED && head != DISCONNECTED {
            return text.to_string();
        }
        let head = if head.is_empty() { STOPPED } else { head };
        let card =
            crate::ledger::task::owner(&self.data, &job.id).unwrap_or_else(|| job.id.clone());
        let reason = crate::agent::llm::one_line(job.status.trim());
        let reason = if reason.is_empty() {
            "执行者没给失败原因".to_string()
        } else {
            crate::clip_prefix_with_ellipsis(&reason, REPORT_REASON_CHARS)
        };
        format!("{head}：{card}｜{reason}")
    }
}

#[derive(Debug, Deserialize)]
struct ReviewResult {
    #[serde(flatten)]
    check: rumi_core::protocol::AcceptanceResult,
    #[serde(default)]
    receipt_id: String,
}

fn review_results(
    record: &crate::ledger::task::TaskRecord,
    reported: &[ReviewResult],
    receipts: &[crate::agent::llm::ReviewReceipt],
    output: Option<&Path>,
    worktree: Option<&Path>,
) -> Vec<rumi_core::protocol::AcceptanceResult> {
    use crate::agent::llm::ReviewTool;
    use rumi_core::protocol::validate_acceptance_results;

    record
        .current_acceptance_checks()
        .into_iter()
        .filter(|check| check.result == "unverified")
        .map(|mut check| {
            let normalized = crate::ledger::task::normalize_check(&check.text);
            let mut matching = reported.iter().filter(|item| {
                crate::ledger::task::normalize_check(&item.check.text) == normalized
            });
            let item = matching.next().filter(|_| matching.next().is_none());
            let result = (|| {
                if let Some(reason) = independent_evidence_gap(&check.text) {
                    return Err(reason.into());
                }
                let item = item.ok_or("没有唯一的逐项复核结果；请重新复核此项")?;
                let result = &item.check;
                if result.step != 0
                    || validate_acceptance_results(std::slice::from_ref(result)).is_err()
                {
                    return Err("逐项复核结果无效；请重新复核此项".into());
                }
                if result.result == "unverified" {
                    return Err(crate::clip_head(
                        if result.evidence.trim().is_empty() {
                            "现有只读工具无法确认；由验收方补验"
                        } else {
                            result.evidence.trim()
                        },
                        300,
                    ));
                }
                let output = output.ok_or("Hub 无法定位本地交付物；由验收方核对原产物")?;
                // 交付坐标指向单个报告文件时，复核范围按所在交付目录算：验收项常点名
                // 报告同目录的兄弟交付物（如 AGENTS.md、docs/、archive/），只回读报告本身
                // 无法逐项独立核对。目录坐标仍按原目录；越出交付树的回执照旧拒绝。
                let output_scope = if output.is_file() {
                    output.parent().unwrap_or(output)
                } else {
                    output
                };
                let whole_repo = whole_repo_check(&check.text);
                let scope = if explicit_worktree_search(&check.text) {
                    worktree.unwrap_or(output_scope)
                } else {
                    output_scope
                };
                let receipt = receipts
                    .iter()
                    .find(|receipt| receipt.id == item.receipt_id)
                    .ok_or("缺少本轮成功的 read/search 回执；请重新复核此项")?;
                if !receipt.path.starts_with(scope) {
                    return Err("工具回执不属于指定交付物；请重新核对交付路径".into());
                }
                if whole_repo && (receipt.tool != ReviewTool::Search || receipt.path != scope) {
                    return Err("全仓验收需要覆盖交付根目录的 search 回执".into());
                }
                if zero_match_check(&check.text) {
                    let literal = zero_match_literal(&check.text);
                    if receipt.tool != ReviewTool::Search
                        || literal.is_none()
                        || receipt.search_pattern.as_deref() != literal
                    {
                        return Err("零匹配验收缺少与验收项指定词一致的 search 回执".into());
                    }
                    if result.result == "pass"
                        && (!receipt.unfiltered_no_matches || receipt.path != scope)
                    {
                        return Err(
                            "零匹配验收需要交付根目录无过滤、无读取错误的 search 回执".into()
                        );
                    }
                }
                let path = receipt
                    .path
                    .strip_prefix(crate::agent::llm::cwd())
                    .unwrap_or(&receipt.path);
                Ok((
                    result.result.clone(),
                    format!(
                        "{} [{}] {}；{}",
                        receipt.tool.name(),
                        receipt.id,
                        path.display(),
                        crate::clip_head(result.evidence.trim(), 300)
                    ),
                ))
            })();
            match result {
                Ok((result, evidence)) => {
                    check.result = result;
                    check.evidence = evidence;
                }
                Err(reason) => check.evidence = reason,
            }
            check
        })
        .collect()
}

fn whole_repo_check(check: &str) -> bool {
    ["全仓", "全库", "整个仓库"]
        .iter()
        .any(|hint| check.contains(hint))
}

fn explicit_worktree_search(check: &str) -> bool {
    ["全仓库", "全仓", "全库", "整个仓库"]
        .iter()
        .find_map(|prefix| check.trim_start().strip_prefix(prefix))
        .is_some_and(|tail| {
            let tail = tail.trim_start();
            tail.starts_with("搜索") || tail.starts_with("检索")
        })
}

fn zero_match_check(check: &str) -> bool {
    ["0 处", "0处", "零匹配", "零处", "零命中", "0 命中", "0命中"]
        .iter()
        .any(|hint| check.contains(hint))
}

fn zero_match_literal(check: &str) -> Option<&str> {
    let target = ["搜索", "检索"]
        .iter()
        .find_map(|verb| check.split_once(verb))?
        .1
        .trim_start();
    let (literal, rest) = if let Some(quoted) = target.strip_prefix('`') {
        quoted.split_once('`')?
    } else {
        let boundary =
            target.find(|ch: char| ch.is_whitespace() || matches!(ch, '(' | '（' | '，' | ','))?;
        target.split_at(boundary)
    };
    if literal.is_empty()
        || !literal
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '，' | ','));
    let rest = ["（含隐藏文件）", "(含隐藏文件)"]
        .iter()
        .find_map(|hint| rest.strip_prefix(hint))
        .unwrap_or(rest);
    let tail: String = rest
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '。' | '.'))
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let predicate = tail.strip_prefix("结果为").unwrap_or(&tail);
    matches!(predicate, "零命中" | "0命中" | "零匹配" | "0处" | "零处").then_some(literal)
}

fn independent_evidence_gap(check: &str) -> Option<&'static str> {
    if requires_execution_evidence(check) {
        return Some(
            "需要独立构建或测试回执；请在本卡交付版本运行约定命令，记录版本、命令及退出结果后提交 verify",
        );
    }
    if check.contains("worktree")
        && check.contains("落地")
        && check.contains("提交")
        && ["哈希", "hash", "SHA", "改动文件清单"]
            .iter()
            .any(|hint| check.contains(hint))
    {
        return Some(
            "请由独立验收方在本卡 worktree 核对 Git 提交和改动文件；仅回读方案或执行者自述不能证明",
        );
    }
    if check.contains("未提交")
        && ["保持", "保留", "不动", "未动", "不改变", "未改"]
            .iter()
            .any(|word| check.contains(word))
    {
        return Some("需要对照变更前基线和 Git 差异，当前只读内容不能证明其他未提交改动未变");
    }
    None
}

fn requires_execution_evidence(check: &str) -> bool {
    let tokens: Vec<_> = check
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|token| !token.is_empty())
        .collect();
    tokens.windows(2).any(|pair| {
        matches!(
            pair,
            ["cargo", "build" | "check" | "test" | "nextest" | "clippy"]
                | ["npm" | "pnpm" | "yarn" | "go" | "make", "build" | "test"]
        )
    }) || tokens
        .iter()
        .any(|token| matches!(*token, "pytest" | "ctest"))
        || [
            "编译通过",
            "编译成功",
            "构建通过",
            "构建成功",
            "测试通过",
            "测试成功",
        ]
        .iter()
        .any(|hint| check.contains(hint))
}

fn parse_receipt_review_results(text: &str) -> Result<Vec<ReviewResult>, String> {
    fn decode(text: &str) -> Option<Vec<ReviewResult>> {
        let rows: Vec<serde_json::Value> = serde_json::from_str(text).ok()?;
        let empty = rows.is_empty();
        let results: Vec<_> = rows
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        (empty || !results.is_empty()).then_some(results)
    }

    let text = text.trim();
    if let Some(results) = decode(text) {
        return Ok(results);
    }

    let mut candidates: Vec<&str> = Vec::new();
    collect_receipt_review_json_candidates(text, &mut candidates);
    for candidate in candidates {
        if let Some(results) = decode(candidate.trim()) {
            return Ok(results);
        }
    }
    Err(format!(
        "复核未返回有效的逐项 JSON 结论；复核输出前300字符：{}",
        crate::clip_head(text, 300)
    ))
}

fn collect_receipt_review_json_candidates<'a>(text: &'a str, out: &mut Vec<&'a str>) {
    let mut rest = text;
    while let Some(open) = rest.find("```") {
        let body = &rest[(open + 3)..];
        let Some(close) = body.find("```") else {
            break;
        };
        let block = strip_json_fence_lang(&body[..close]);
        if !block.trim().is_empty() {
            out.push(block);
        }
        rest = &body[(close + 3)..];
    }

    let mut from = 0usize;
    while let Some(rel) = text[from..].find('[') {
        let start = from + rel;
        let Some(end) = matching_json_array_end(text, start) else {
            break;
        };
        out.push(&text[start..=end]);
        from = end.saturating_add(1);
        if from >= text.len() {
            break;
        }
    }
}

fn strip_json_fence_lang(block: &str) -> &str {
    let block = block.trim_start_matches('\r').trim_start_matches('\n');
    let Some(line_end) = block.find('\n') else {
        return block;
    };
    let (first, rest) = block.split_at(line_end);
    if first.trim().eq_ignore_ascii_case("json") {
        rest.trim_start_matches('\r').trim_start_matches('\n')
    } else {
        block
    }
}

fn matching_json_array_end(text: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(start + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn unsettled_card_report(record: &crate::ledger::task::TaskRecord) -> String {
    let status = record.display_status();
    if record.awaiting_receipt_review() {
        return format!("本轮未结案（{status}）：{}", record.receipt_review_notice());
    }
    let reason = crate::ledger::task::completion_error(record).unwrap_or("任务尚未结案");
    let reference = record.verification_return().map_or_else(
        || format!("completion:{}", record.id),
        |reference| reference.to_string(),
    );
    format!(
        "本轮未结案：{}（{status}）｜{reason}｜引用：{reference}",
        record.id
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_snapshot_keeps_detail_only_for_open_cards() {
        let task = |id: &str, status: &str| -> rumi_core::protocol::Task {
            serde_json::from_value(serde_json::json!({
                "id": id, "job_id": id, "scope": "room", "from": "alice", "runner": "mac/rumi",
                "title": "标题", "status": status, "result": "", "updated_ms": 1,
                "goal": "目标全文", "scope_note": "范围", "no_go": ["不要动线上"],
                "acceptance": ["构建通过"],
                "steps": [{"n": 1, "title": "第一步"}]
            }))
            .unwrap()
        };
        let mut tasks = vec![
            task("done-card", "done"),
            task("cancelled-card", "cancelled"),
            task("running-card", "inflight"),
        ];
        slim_ended_detail(&mut tasks);

        for ended in &tasks[..2] {
            assert!(ended.steps.is_empty(), "{} 不该带 steps", ended.id);
            assert!(ended.goal.is_empty() && ended.acceptance.is_empty());
        }
        assert_eq!(tasks[2].steps.len(), 1);
        assert_eq!(tasks[2].goal, "目标全文");
    }

    #[test]
    fn startup_pauses_live_rows_for_visible_cards_only() {
        use crate::ledger::task::{self, TaskRecord, TaskSource, TaskStatus};

        let data = std::env::temp_dir().join(format!("rumi-paused-recovery-{}", nid()));
        let cases = [
            ("room", "room", "alice", "running", "paused"),
            ("private", "dm", "bob", "running", "paused"),
            ("hidden", "dm", " outsider ", "running", "running"),
            ("continued", "room", "alice", "continue", "paused"),
            ("handed-off", "room", "alice", "handoff", "paused"),
            ("scheduled", "room", "alice", "scheduled", "scheduled"),
            ("finished", "room", "alice", "done", "done"),
        ];
        for (id, scope, owner, phase, _) in cases {
            task::save(
                &data,
                &TaskRecord {
                    id: id.into(),
                    dispatch_id: format!("{id}-dispatch"),
                    source: TaskSource {
                        from: owner.into(),
                        ..Default::default()
                    },
                    scope: scope.into(),
                    status: TaskStatus::Paused,
                    ..Default::default()
                },
            )
            .unwrap();
            crate::ledger::persist_meta(
                &data, id, owner, "runner", phase, "work", "", 100, "", "task", scope, "",
            );
        }

        project_paused_task_jobs(&data);
        for (id, _, _, _, expected) in cases {
            let rows = crate::ledger::query(
                &data,
                &crate::ledger::JobQuery {
                    id: Some(id.into()),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].phase, expected, "{id}");
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn whole_worktree_zero_hit_checks_include_hidden_ignored_files_and_fail_closed() {
        let root = std::env::temp_dir().join(format!("rumi-zero-check-{}", nid()));
        std::fs::create_dir(&root).unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(root);
        let repo = fixture.0.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let run = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
        };
        git(&["init", "--quiet", "-b", "main"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ]);
        let data = fixture.0.join("data");
        std::fs::create_dir(&data).unwrap();
        let worktree =
            crate::repo_policy::prepare_local_task_worktree(&repo, "workerone-card", &data)
                .unwrap();
        std::fs::write(worktree.join(".gitignore"), ".hidden-probe\n").unwrap();
        std::fs::write(worktree.join(".hidden-probe"), "retired_api\n").unwrap();
        std::fs::write(repo.join("report.md"), "absent_api\n").unwrap();
        std::fs::write(worktree.join("report.md"), "task output\n").unwrap();
        let check = |name| format!("全仓库搜索 {name}（含隐藏文件）零命中");
        let mut record = crate::ledger::task::TaskRecord {
            id: "workerone-card".into(),
            runner: "workerone".into(),
            acceptance: vec![
                check("retired_api"),
                check("absent_api"),
                "cargo test 通过".into(),
                "全仓搜索 first_api 和 second_api 均零命中".into(),
            ],
            dispatch_spec: Some(
                serde_json::from_value(serde_json::json!({
                    "input":{"reference":"worktree:.","version":"fixture"},
                    "output":{"reference":"worktree:.","subject":"fixture"}
                }))
                .unwrap(),
            ),
            ..Default::default()
        };
        let resolved = local_review_output_from(&repo, &data, &record).unwrap();
        assert_eq!(resolved, worktree);
        let candidates = git_zero_match_checks(&record);
        let results = run_git_zero_match_checks(&resolved, candidates.clone()).await;
        assert_eq!(
            results
                .iter()
                .map(|row| row.result.as_str())
                .collect::<Vec<_>>(),
            ["fail", "pass"]
        );
        let missing = run_git_zero_match_checks(&repo.join("missing"), candidates).await;
        assert!(missing.iter().all(|row| row.result == "unverified"));
        record.dispatch_spec.as_mut().unwrap().output.reference = "worktree:report.md".into();
        assert_eq!(git_zero_match_checks(&record).len(), 2);
        assert_eq!(
            local_review_output_from(&repo, &data, &record),
            Ok(worktree.join("report.md"))
        );
        // 非路径写法（描述、绝对路径不存在）回落到登记根，交付物按整棵树算。
        for reference in [
            "rumi 仓库 main 分支".to_string(),
            "worktree:rumi 仓库 main 分支".to_string(),
            repo.join("absent.md").display().to_string(),
        ] {
            record.dispatch_spec.as_mut().unwrap().output.reference = reference.clone();
            assert_eq!(
                local_review_output_from(&repo, &data, &record),
                Ok(worktree.clone()),
                "{reference}"
            );
        }
        // 绝对路径产物真实存在时仍按原坐标精确读。
        record.dispatch_spec.as_mut().unwrap().output.reference =
            repo.join("report.md").display().to_string();
        assert_eq!(
            local_review_output_from(&repo, &data, &record),
            Ok(repo.join("report.md").canonicalize().unwrap())
        );
        // 相对路径写法正确但产物缺失：报错明说缺失，与「坐标写法不对」区分。
        record.dispatch_spec.as_mut().unwrap().output.reference = "missing.txt".into();
        let missing = local_review_output_from(&repo, &data, &record).unwrap_err();
        assert!(missing.contains("产物缺失"), "{missing}");
        assert!(!missing.contains("回落"), "{missing}");
        // 坐标写法不对且登记根不可用：报错列出回落后的根路径。
        record.id = "different-card".into();
        record.dispatch_spec.as_mut().unwrap().output.reference = "rumi 仓库 main 分支".into();
        let fallback = local_review_output_from(&repo, &data, &record).unwrap_err();
        assert!(fallback.contains("坐标不是可用路径写法"), "{fallback}");
        assert!(fallback.contains("回落"), "{fallback}");
        let expected_root = worktree.parent().unwrap().join("different-card");
        assert!(
            fallback.contains(&expected_root.display().to_string()),
            "{fallback}"
        );
        record.dispatch_spec.as_mut().unwrap().output.reference = "worktree:report.md".into();
        assert!(local_review_output_from(&repo, &data, &record).is_err());
    }

    #[test]
    fn worktree_review_keeps_artifact_scope_and_separates_independent_git_evidence() {
        use crate::agent::llm::{ReviewReceipt, ReviewTool};
        let output = Path::new("/worktrees/card/docs/plan.md");
        let root = Path::new("/worktrees/card");
        let checks = [
            "全仓搜索 old_api（含隐藏文件）零命中",
            "方案文档列出全仓改动范围",
            "高优先级改进在 worktree 落地，回传实际提交哈希与改动文件清单",
            "worktree 内 cargo test --locked --workspace 通过",
        ];
        let record = crate::ledger::task::TaskRecord {
            acceptance: checks.map(str::to_string).to_vec(),
            ..Default::default()
        };
        let reports = checks.map(|text| ReviewResult {
            check: rumi_core::protocol::AcceptanceResult {
                text: text.into(),
                result: "pass".into(),
                evidence: "独立核对".into(),
                step: 0,
            },
            receipt_id: "root-search".into(),
        });
        let results = review_results(
            &record,
            &reports,
            &[ReviewReceipt {
                id: "root-search".into(),
                tool: ReviewTool::Search,
                path: root.to_owned(),
                search_pattern: Some("old_api".into()),
                unfiltered_no_matches: true,
            }],
            Some(output),
            Some(root),
        );
        assert_eq!(results[0].result, "pass");
        assert!(results[1].evidence.contains("指定交付物"));
        assert!(results[2].evidence.contains("Git 提交和改动文件"));
        assert!(results[3].evidence.contains("约定命令"));
        assert!(results[1..].iter().all(|row| row.result == "unverified"));
    }

    #[test]
    fn file_output_review_covers_sibling_deliverables_named_by_checks() {
        use crate::agent::llm::{ReviewReceipt, ReviewTool};
        let root = std::env::temp_dir().join(format!("rumi-file-scope-{}", nid()));
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let report = root.join("docs-restructure-report.md");
        std::fs::write(&report, "report\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "agents\n").unwrap();
        std::fs::write(docs.join("ARCHITECTURE.md"), "arch\n").unwrap();
        // 交付树之外的同名文件：回执引用它仍须被拒。
        let outside = std::env::temp_dir().join(format!("rumi-file-scope-out-{}", nid()));
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("AGENTS.md"), "elsewhere\n").unwrap();

        let checks = [
            "`AGENTS.md` 含三节且内容可读",
            "`docs/ARCHITECTURE.md` 内容保持完整可读",
            "`AGENTS.md` 含三节（引用交付树外回执）",
        ];
        let record = crate::ledger::task::TaskRecord {
            acceptance: checks.map(str::to_string).to_vec(),
            ..Default::default()
        };
        let receipts = [
            ReviewReceipt {
                id: "read-agents".into(),
                tool: ReviewTool::Read,
                path: root.join("AGENTS.md"),
                search_pattern: None,
                unfiltered_no_matches: false,
            },
            ReviewReceipt {
                id: "read-arch".into(),
                tool: ReviewTool::Read,
                path: docs.join("ARCHITECTURE.md"),
                search_pattern: None,
                unfiltered_no_matches: false,
            },
            ReviewReceipt {
                id: "read-outside".into(),
                tool: ReviewTool::Read,
                path: outside.join("AGENTS.md"),
                search_pattern: None,
                unfiltered_no_matches: false,
            },
        ];
        let reports = [
            ("read-agents", checks[0]),
            ("read-arch", checks[1]),
            ("read-outside", checks[2]),
        ]
        .map(|(receipt_id, text)| ReviewResult {
            check: rumi_core::protocol::AcceptanceResult {
                text: text.into(),
                result: "pass".into(),
                evidence: "独立核对".into(),
                step: 0,
            },
            receipt_id: receipt_id.into(),
        });
        let results = review_results(&record, &reports, &receipts, Some(&report), None);
        assert_eq!(results[0].result, "pass", "{:?}", results[0]);
        assert_eq!(results[1].result, "pass", "{:?}", results[1]);
        assert_eq!(results[2].result, "unverified");
        assert!(results[2].evidence.contains("指定交付物"));
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn parse_receipt_review_results_accepts_plain_json_array() {
        let text = r#"[{"text":"a","result":"pass","evidence":"/tmp/a"}]"#;
        let parsed = parse_receipt_review_results(text).expect("plain json should parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].check.text, "a");
        assert_eq!(parsed[0].check.result, "pass");
    }

    #[test]
    fn parse_receipt_review_results_accepts_fenced_json_array() {
        let text = "说明\n```json\n[{\"text\":\"a\",\"result\":\"fail\",\"evidence\":\"/tmp/a\"}]\n```\n结束";
        let parsed = parse_receipt_review_results(text).expect("fenced json should parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].check.result, "fail");
    }

    #[test]
    fn parse_receipt_review_results_accepts_json_with_prefix_and_suffix() {
        let text =
            "先说明：以下是复核结果\n[{\"text\":\"a\",\"result\":\"unverified\",\"evidence\":\"未回读\"}]\n以上。";
        let parsed = parse_receipt_review_results(text).expect("prefixed json should parse");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].check.result, "unverified");
    }

    #[test]
    fn parse_receipt_review_results_error_includes_output_excerpt() {
        let text = "不是 JSON";
        let err = parse_receipt_review_results(text).expect_err("invalid text should fail");
        assert!(err.contains("复核未返回有效的逐项 JSON 结论"));
        assert!(err.contains("复核输出前300字符：不是 JSON"));
    }
}

/// 转交给下一棒的完整 prompt：交接说明 + 来源引用 + 原任务全文。不截断。
fn gateway_diag_archive_detail(result: &str, diag: &rumi_core::protocol::GatewayDiag) -> String {
    let status = diag
        .status
        .map(|code| code.to_string())
        .unwrap_or_else(|| "未知".into());
    let device = if diag.device.trim().is_empty() {
        "未知设备"
    } else {
        diag.device.trim()
    };
    let role = if diag.role.trim().is_empty() {
        "unknown"
    } else {
        diag.role.trim()
    };
    let reason = if diag.reason.trim().is_empty() {
        "未知"
    } else {
        diag.reason.trim()
    };
    let public_ip = if diag.public_ip.trim().is_empty() {
        "未知"
    } else {
        diag.public_ip.trim()
    };
    let request_id = if diag.request_id.trim().is_empty() {
        "无"
    } else {
        diag.request_id.trim()
    };
    format!(
        "{result}\n\n--- gateway_diag\n设备: {device}\n角色: {role}\n状态码: {status}\n原因摘要: {reason}\n公网出口: {public_ip}\n请求编号: {request_id}"
    )
}
