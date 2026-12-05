//! Hub jobs responsibility.
//! Continue 仅更新任务状态并续派，不向房间发布终态正文或续跑提示。
//! 边界：这里只负责 hub 侧实时派发/调度；派发留档、查询与任务模型在
//! `src/dispatch_log/mod.rs`。
//! 职责分段：排队/抢占、runner 生命周期、任务发布投影。

#[cfg(test)]
#[path = "jobs_control_tests.rs"]
mod control_tests;

const DISCONNECTED: &str = "断线取消";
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
    NotMerged,
    Merged,
    /// 原卡已达 1 次合并上限：新建卡，正文标注不并入原卡。
    Split(String),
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
    jobs: HashMap<String, TaskJobView>,
    active: HashMap<String, String>,
    pool: rumi_core::protocol::TaskPool,
}

impl TaskPublication {
    fn message(&self) -> ServerMsg {
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut tasks = crate::dispatch_log::task::view(&self.data, &rows, &self.person);
        for task in &mut tasks {
            if let Some(id) = self.active.get(&task.id) {
                task.job_id = id.clone();
                task.runner = self.jobs[id].runner.clone();
                task.status = "inflight".into();
            }
            if let Some(job) = self.jobs.get(&task.job_id) {
                if job
                    .waiting
                    .as_ref()
                    .is_some_and(|reason| reason.starts_with("排队：等待 AIDE 会话"))
                {
                    task.status = "waiting".into();
                }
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
            task.todos = crate::dispatch_log::load_plan(&self.data, &task.job_id);
            crate::dispatch_log::task::pause_orphan(task, self.jobs.contains_key(&task.job_id));
            apply_missing_assignee(&self.data, task);
        }
        ServerMsg::Tasks {
            tasks,
            pool: Some(self.pool.clone()),
        }
    }
}

type PendingPublication = Arc<StdMutex<Option<TaskPublication>>>;

fn queued_waiting_from_status(status: &str) -> Option<String> {
    let marker = "（排队中：";
    let (_, rest) = status.split_once(marker)?;
    Some(rest.trim_end_matches('）').to_string())
}

fn apply_missing_assignee(data: &std::path::Path, task: &mut rumi_core::protocol::Task) {
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return;
    }
    if !crate::agent::tools::bot::is_archived_name(data, &task.runner) {
        return;
    }
    let marker = crate::dispatch_log::task::MISSING_ASSIGNEE;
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
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            let snapshot = slot.lock().unwrap().take().unwrap();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                let message = snapshot.message();
                deliver(&snapshot.out, &message);
            })
            .await
            {
                crate::log_err_here(&format!("任务列表发布失败：{error}"));
            }
            let mut entries = pending.lock().unwrap();
            if slot.lock().unwrap().is_none() {
                entries.remove(&key);
                break;
            }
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
        crate::dispatch_log::task::DISCONNECT_NOTE,
        device,
        ts
    )
}

/// 执行失败的可见原因：用错误首行，别退回笼统措辞。
fn failure_reason(full: &str, fallback: &str) -> String {
    let line = full
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        fallback.to_string()
    } else {
        crate::clip_head(line, 200)
    }
}

fn task_owner(data: &Path, job: &Job) -> Option<String> {
    card_owner(data, job)
}

/// 会话 lane 终态尾部那一行：`⏱ 33s · 1 calls`，调用数超线再接「超线」。
/// 只标注，不打断这一轮。
/// 在历史里找到同 id 的发言，标成 `assign` 并写上卡号；返回重投需要的字段。
fn retag_in<'a, I>(
    items: I,
    id: &str,
    card_id: &str,
) -> Option<(String, String, Option<String>, u64)>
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
                if *tag == rumi_core::protocol::TAG_ASSIGN && *task_id == card_id {
                    return None;
                }
                *tag = rumi_core::protocol::TAG_ASSIGN.to_string();
                *task_id = card_id.to_string();
                return Some((text.clone(), from.clone(), to.clone(), *ts));
            }
        }
    }
    None
}

fn with_turn_stats(turn: Option<rumi_core::protocol::TurnStats>, text: &str) -> String {
    match turn {
        Some(stats) if !text.trim().is_empty() => format!("{text}\n{}", stats.suffix()),
        _ => text.to_string(),
    }
}

/// 统计只落在交互 lane（会话与前台对话）的记录上；后台 lane 归任务卡管。
fn interactive_turn(job: &Job) -> Option<rumi_core::protocol::TurnStats> {
    if job.background() {
        return None;
    }
    job.turn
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
        crate::agent::llm::Ev::PromotePlan(update) => {
            Some(LocalJobEvent::Client(ClientMsg::PromoteTask {
                job_id: job_id.into(),
                items: update.items,
                meta: update.meta,
            }))
        }
        crate::agent::llm::Ev::Plan(update) => Some(LocalJobEvent::Client(ClientMsg::Plan {
            job_id: job_id.into(),
            items: update.items,
            meta: update.meta,
            meta_only: update.meta_only,
        })),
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
        _ => None,
    }
}

impl Inner {
    fn task_inflight_alive(&self, task_id: &str, device: Option<&str>) -> bool {
        self.jobs.values().any(|job| {
            if !matches!(job.life, Life::Inflight | Life::Queued) || interactive(&self.data, job) {
                return false;
            }
            if task_owner(&self.data, job).as_deref() != Some(task_id) {
                return false;
            }
            let Some(want_device) = device else {
                return true;
            };
            let actual = if job.execution_device.trim().is_empty() {
                self.seats
                    .get(&job.host)
                    .map(|seat| seat.device.as_str())
                    .unwrap_or_default()
            } else {
                job.execution_device.as_str()
            };
            actual == want_device
        })
    }

    fn hold_task_queue(&mut self, task_id: &str) -> bool {
        let mut changed = false;
        for job in self.jobs.values_mut() {
            if job.life != Life::Queued
                || interactive(&self.data, job)
                || job.held
                || task_owner(&self.data, job).as_deref() != Some(task_id)
            {
                continue;
            }
            job.held = true;
            changed = true;
        }
        changed
    }

    fn latest_row_ts(&self, job_id: &str) -> Option<u64> {
        crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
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
                if let Some(want) = device {
                    let actual = if job.execution_device.trim().is_empty() {
                        self.seats
                            .get(&job.host)
                            .map(|seat| seat.device.as_str())
                            .unwrap_or_default()
                    } else {
                        job.execution_device.as_str()
                    };
                    if actual != want {
                        return false;
                    }
                }
                let last = self.latest_liveness_ts(job);
                now.saturating_sub(last) > RUNNER_HEARTBEAT_LEASE_MS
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
            let note = match task_owner(&self.data, &job) {
                // 卡片去向由 settle 决定；archive 只写 job 行，免得归档说明盖掉卡片上的去向。
                Some(task_id) => {
                    queue_changed |= self.hold_task_queue(&task_id);
                    let (queued, note) = self.settle_lost_task(&task_id, &mut requeued_tasks);
                    queue_changed |= queued;
                    self.archive_card(&job, "paused", &note, false);
                    changed = true;
                    continue;
                }
                None => crate::dispatch_log::task::EXECUTION_LOST_NOTE,
            };
            self.archive(&job, "paused", note);
            changed = true;
        }

        let records = crate::dispatch_log::task::matching(&self.data, |record| {
            !record.deleted && record.status == crate::dispatch_log::task::TaskStatus::Running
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
            if crate::dispatch_log::task::mark_paused_with_reason(
                &self.data,
                &record.id,
                crate::dispatch_log::task::EXECUTION_LOST_NOTE,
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
        use crate::dispatch_log::task::{self, TaskStatus, EXECUTION_LOST_NOTE};
        use crate::dispatch_log::task_fold;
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
            rec.empty_continue_streak = 0;
            rec.technical_continue_streak = 0;
            rec.technical_continue_error.clear();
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
                flags.edit =
                    rumi_core::protocol::is_rumi(&runner) && self.editors.contains(who.as_str());
                let scope = if rec.scope == "dm" {
                    Scope::Dm
                } else {
                    Scope::Room
                };
                let peer = (scope == Scope::Dm).then(|| runner.clone());
                let text = crate::dispatch_log::control::resume_prompt(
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
fn card_concluded(rec: &crate::dispatch_log::task::TaskRecord) -> bool {
    use crate::dispatch_log::task::{
        StepStatus, DISCONNECT_NOTE, EXECUTION_LOST_NOTE, ORPHAN_NOTE,
    };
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
    let rows = crate::dispatch_log::query(
        data,
        &crate::dispatch_log::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    if rows.is_empty() {
        return;
    }
    let records = crate::dispatch_log::task::matching(data, |record| {
        !record.deleted && record.status == crate::dispatch_log::task::TaskStatus::Paused
    });
    if records.is_empty() {
        return;
    }
    let mut views: HashMap<String, Vec<rumi_core::protocol::Task>> = HashMap::new();
    for record in records {
        if record.status != crate::dispatch_log::task::TaskStatus::Paused {
            continue;
        }
        let person = record.source.from.trim();
        if person.is_empty() {
            continue;
        }
        let tasks = views
            .entry(person.to_string())
            .or_insert_with(|| crate::dispatch_log::task::view(data, &rows, person));
        let Some(task) = tasks.iter().find(|task| task.id == record.id) else {
            continue;
        };
        let Some(row) = rows.iter().find(|row| row.id == task.job_id) else {
            continue;
        };
        if !matches!(
            row.phase.as_str(),
            "queued" | "inflight" | "running" | "continue" | "handoff"
        ) {
            continue;
        }
        let result = if record.result.trim().is_empty() {
            crate::dispatch_log::task::ORPHAN_NOTE.to_string()
        } else {
            record.result.clone()
        };
        crate::dispatch_log::persist_meta(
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
    fn is_progress_job(&self, job: &Job) -> bool {
        job.review_of.is_empty()
            && job.images.is_empty()
            && (self.is_progress_query(&job.asker, job.scope, &job.text)
                || self.is_progress_query(&job.asker, job.scope, &job.goal))
    }

    fn is_progress_query(&self, asker: &str, scope: Scope, text: &str) -> bool {
        let Some(reference) = crate::agent::job_loop::progress_query_reference(text) else {
            return false;
        };
        self.jobs.values().any(|job| {
            (job.task || job.managed)
                && job.scope == scope
                && (scope == Scope::Room || job.asker == asker)
                && [job.id.as_str(), job.goal.as_str()].contains(&reference)
        }) || crate::dispatch_log::task::list(&self.data)
            .iter()
            .any(|record| {
                record.scope == if scope == Scope::Room { "room" } else { "dm" }
                    && (scope == Scope::Room || record.source.from == asker)
                    && [
                        record.id.as_str(),
                        record.title.as_str(),
                        record.goal.as_str(),
                    ]
                    .contains(&reference)
            })
    }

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
        }
    }

    pub(super) fn update_status(&mut self, id: &str, text: String) {
        let Some(job) = self.jobs.get_mut(id) else {
            return;
        };
        job.status = text;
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

    fn launch_local_chat(
        &mut self,
        job_id: &str,
        text: String,
        mcp_config: Option<String>,
        images: Vec<Image>,
    ) {
        let Some(job) = self.jobs.get(job_id) else {
            return;
        };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.local_job_cancels.insert(job.id.clone(), cancel_tx);
        let asker = job.asker.clone();
        let runner = job.runner.clone();
        let scope = job.scope;
        let to = job.to.clone();
        let id = job.id.clone();
        let local_device = job.execution_device.clone();
        let event_tx = self.local_job_tx.clone();
        let session_key =
            crate::agent::rig_memory::history_key(scope, &asker, to.as_deref(), &runner);
        let data = self.data.clone();
        tokio::spawn(async move {
            let (ev_tx, mut ev_rx) = mpsc::channel(32);
            let rec = crate::agent::archive::open_turn(&data, &id, &asker, &text);
            let source_device = local_device;
            let gateway_diag = std::sync::Arc::new(std::sync::Mutex::new(None));
            let opts = crate::agent::llm::Opts {
                bin: crate::agent::llm::which_bin(),
                cwd: crate::agent::llm::cwd(),
                prompt: text,
                images,
                prompt_log: None,
                kind: "chat",
                allow_tools: true,
                mcp_config,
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
            };
            let forward = async {
                while let Some(ev) = ev_rx.recv().await {
                    let event = local_chat_event(&id, ev);
                    if let Some(event) = event {
                        let _ = event_tx.send(event);
                    }
                }
            };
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
            LocalJobEvent::Client(msg) => {
                self.on_client(HUB_CHAT_HOST, msg);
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
        if let Some(reason) = crate::agent::job_loop::guard_reason(&text) {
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
                let text = crate::agent::job_loop::progress_text(&text);
                if phase == Phase::Note {
                    crate::dispatch_log::task::on_progress(&self.data, &job_id, &text);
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
    ) -> bool {
        const RECENT_MS: u64 = 60_000;
        let duplicate = self.jobs.values().any(|job| {
            job.life == Life::Inflight
                && shown_runner(job) == runner
                && job.scope == scope
                && (scope == Scope::Room || (job.asker == asker && job.to.as_deref() == to))
                && job.text == text
                && job.images == images
                && job.accepted_ms != 0
                && now_ms().saturating_sub(job.accepted_ms) < RECENT_MS
        });
        if duplicate {
            // A rejected submission is not an alias or continuation of the existing job.
            self.publish(
                &ServerMsg::Prog {
                    job_id: submission_id.into(),
                    scope,
                    asker: asker.into(),
                    runner: runner.into(),
                    to: to.map(str::to_string),
                    phase: Phase::Done,
                    text: format!("{runner} 已有相同任务在处理（本句未派发）"),
                    ts: now_ms(),
                    gateway_diag: None,
                },
                None,
                None,
                None,
            );
        }
        duplicate
    }

    pub(super) fn relay_prog(&mut self, msg: &ServerMsg, watch: Option<&str>) {
        if matches!(msg, ServerMsg::Prog { job_id, .. }
            if self.jobs.get(job_id).is_some_and(|job| !job.review_of.is_empty()))
        {
            return;
        }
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
        crate::dispatch_log::task::on_progress(&self.data, job_id, reason);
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

    pub(super) fn replay_line(&mut self, name: &str, id: &str) -> bool {
        if let Some(job) = self.jobs.values().find(|job| job.submission_id == id) {
            let fallback = ServerMsg::Msg {
                id: id.into(),
                scope: job.scope,
                from: job.asker.clone(),
                to: job.to.clone(),
                text: image_caption(&job.text, &job.images),
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            };
            let msg = self
                .find_line(id)
                .as_ref()
                .and_then(stored_msg)
                .unwrap_or(fallback);
            let status = (!job.status.is_empty() && job.review_of.is_empty())
                .then(|| Self::status_event(job));
            self.send_to(name, &msg);
            if let Some(status) = status {
                self.send_to(name, &status);
            }
            return true;
        }
        let Some(item) = self.find_line(id) else {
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
        if self.is_progress_job(job) {
            return;
        }
        let kind = job_kind(job);
        let scope = if job.scope == Scope::Room {
            "room"
        } else {
            "dm"
        };
        crate::dispatch_log::persist_meta(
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
        self.archive_card(job, phase, result, true);
    }

    /// `project_card=false`：只落 job 行与元数据，不动任务卡（卡片去向已由调用方写好）。
    fn archive_card(&self, job: &Job, phase: &str, result: &str, project_card: bool) {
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
            && crate::dispatch_log::task::owner(&self.data, &job.id).is_some_and(|owner| {
                self.jobs.values().any(|other| {
                    other.id != job.id
                        && crate::dispatch_log::task::owner(&self.data, &other.id).as_ref()
                            == Some(&owner)
                })
            });
        let record = (project_card && !self.is_progress_job(job) && !isolated_stop)
            .then(|| {
                crate::dispatch_log::task::on_job(
                    &self.data,
                    &crate::dispatch_log::task::JobEvent {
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
                        review: !job.review_of.is_empty(),
                        ts,
                    },
                )
            })
            .flatten();
        if let Some(mut record) = record {
            if phase == "queued"
                && self.jobs.values().any(|other| {
                    other.id != job.id
                        && other.life == Life::Inflight
                        && !other.foreground
                        && crate::dispatch_log::task::owner(&self.data, &other.id).as_deref()
                            == Some(&record.id)
                })
            {
                record.status = crate::dispatch_log::task::TaskStatus::Running;
            }
            record.priority = job.priority;
            record.resources = job.resources.clone();
            record.depends_on = job.depends_on.clone();
            record.queue_seq = job.seq;
            if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                crate::log_err(&self.data, &format!("任务调度信息保存失败：{error}"));
            }
        }
        crate::dispatch_log::persist_meta(
            &self.data,
            &job.id,
            &job.asker,
            &runner,
            phase,
            &job.text,
            result,
            ts,
            &job.parent,
            kind,
            scope,
            &job.submission_id,
        );
        // 普通对话进行中也列在 tasks 里，结束时要撤下，所以每次都推。
        self.publish_tasks();
    }

    /// 最近删除只回给点开这一档的客户端：软删卡上百条，进常规快照会把推送撑大一个量级。
    pub(super) fn send_deleted_tasks(&mut self, name: &str) {
        let person = self.person_of(name);
        let tasks =
            crate::dispatch_log::task::view_deleted(&self.data, &person, DELETED_TASKS_LIMIT);
        self.send_to(name, &ServerMsg::DeletedTasks { tasks });
    }

    pub(super) fn send_tasks(&self, name: &str) {
        if let Some(snapshot) = self.task_publication(name) {
            if tokio::runtime::Handle::try_current().is_ok() {
                queue_task_publication(snapshot);
            } else {
                deliver(&snapshot.out, &snapshot.message());
            }
        }
    }

    fn task_publication(&self, name: &str) -> Option<TaskPublication> {
        let out = self.clients.get(name)?.clone();
        let person = self.person_of(name);
        let mut active = HashMap::new();
        let jobs = self
            .jobs
            .iter()
            .map(|(id, job)| {
                if job.life == Life::Inflight && !job.foreground && !job.chat {
                    if let Some(owner) = crate::dispatch_log::task::owner(&self.data, id) {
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
                        waiting: (job.life == Life::Queued).then(
                            || match queued_waiting_from_status(&job.status) {
                                Some(reason) => format!("排队：{reason}"),
                                None => self
                                    .waiting_reason(job)
                                    .map(|reason| format!("排队：{reason}"))
                                    .unwrap_or_else(|| "等待调度派发".into()),
                            },
                        ),
                        queue_order: self.queue_order(id),
                    },
                )
            })
            .collect();
        Some(TaskPublication {
            data: self.data.clone(),
            pool: self.task_pool(&person),
            person,
            out,
            jobs,
            active,
        })
    }

    pub(super) fn publish_tasks(&self) {
        for name in &self.task_subscribers {
            if let Some(snapshot) = self.task_publication(name) {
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
            crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
                == Some(task.id.as_str())
        }) {
            return pinned_runner(job);
        }
        pinned_runner_parts(
            &task.runner,
            &task.execution_device,
            rumi_core::protocol::is_rumi(&task.runner),
        )
    }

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
    ) -> Result<Option<(String, String)>, String> {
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
        } else if runner.contains('/')
            && self.runner_host(runner).is_none()
            && self.resolve_runner(Some(runner)).is_err()
        {
            self.assignee_rejection(runner)
                .or_else(|| Some("执行者不在线".to_string()))
        } else if !runner.contains('/') && !rumi_core::protocol::valid_runner(runner) {
            Some("执行者名称不合法".to_string())
        } else {
            self.assignee_rejection(runner)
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
        flags.edit = rumi_core::protocol::is_rumi(runner) && self.editors.contains(who) && !chat;
        let scope = if to.is_some() { Scope::Dm } else { Scope::Room };
        let tag = self.source_tag(who).to_string();
        let line = ServerMsg::Msg {
            id: nid(),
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
            flags.submission_id = id.clone();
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
        if self.duplicate_submission(
            runner,
            scope,
            who,
            to.as_deref(),
            &text,
            &[],
            &flags.submission_id,
        ) {
            return Ok(None);
        }
        if chat {
            // 正文点名了一张正在跑的卡：直接插进那一轮，不另起轮次。
            if let Some(job_id) = self.inflight_card_in(&text) {
                self.attach_chat_followup(&job_id, who, &text);
                return Ok(Some((job_id.clone(), job_id)));
            }
            // 同一 session 已有一轮对话在跑：不再让新消息排队等它，先把那一轮快照成
            // 任务卡让位，新消息立刻另起一轮。让位不成立时才回到「插进那一轮」。
            if let Some(job_id) = self.running_chat_job(runner, scope, who, to.as_deref()) {
                if self.yield_chat_lane(&job_id, who, &text).is_none() {
                    self.attach_chat_followup(&job_id, who, &text);
                    return Ok(Some((job_id.clone(), job_id)));
                }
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
            ) {
                MergeOutcome::Merged => return Ok(None),
                // 合并上限：原卡已经并过一次，这次另建卡并在正文里写明不并入谁。
                MergeOutcome::Split(original) => {
                    text = format!("{text}\n\n不并入 {original}（原卡已有 1 次合并）");
                }
                MergeOutcome::NotMerged => {}
            }
        }
        if let Some(job_id) = self.assign(runner, scope, who, to, text, flags) {
            if let Some(reason) = fallback_reason.as_deref() {
                self.note_fallback_reason(&job_id, reason);
            }
            let task_id =
                crate::dispatch_log::task::owner(&self.data, &job_id).unwrap_or(job_id.clone());
            if self.silent.contains(name) {
                let mut payload = serde_json::json!({
                    "task_id": task_id,
                    "job_id": job_id,
                    "phase": "created",
                    "status": "queued",
                    "note": "已创建后台任务并开始排队/执行，尚未完成"
                });
                if let Some(warning) =
                    crate::dispatch_log::task::create_split_warning(&self.data, &task_id)
                {
                    payload["split_warning"] = serde_json::json!(warning);
                }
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
            return Ok(Some((task_id, job_id)));
        }
        Err("任务未入队".into())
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
    ) -> MergeOutcome {
        use crate::dispatch_log::task::{self, RequirementUpdate, TaskStatus};

        let scope_name = if scope == Scope::Room { "room" } else { "dm" };
        let mut candidates: Vec<_> = task::list(&self.data)
            .into_iter()
            .filter(|record| {
                !record.deleted
                    && record.source.from == asker
                    && record.scope == scope_name
                    && record.runner == runner
                    && matches!(
                        record.status,
                        TaskStatus::Queued | TaskStatus::Running | TaskStatus::Paused
                    )
                    && (task::similar_request(&record.original_request, text)
                        || record
                            .requirement_updates
                            .iter()
                            .any(|update| task::similar_request(&update.text, text)))
            })
            .collect();
        if candidates.len() != 1 {
            return MergeOutcome::NotMerged;
        }

        let record = candidates.pop().unwrap();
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
                self.send_to(session, &ServerMsg::Err { message });
                return MergeOutcome::Merged;
            }
        };

        let mut related: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                !job.foreground
                    && !job.chat
                    && job.review_of.is_empty()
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
                self.send_to(session, &ServerMsg::Err { message });
                return MergeOutcome::Merged;
            }
            self.remember_job(&id, "queued", "");
        } else {
            let mut flags = AskFlags::task(None);
            if let Some(job) = related.iter().rev().find(|job| job.life == Life::Inflight) {
                flags.parent = job.id.clone();
                flags.watch = job.watch.clone();
                flags.relay_path = job.relay_path.clone();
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
            let followup = format!(
                "同一任务新增要求：\n{text}\n\n完整任务目标：\n{}",
                merged.goal
            );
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
                return MergeOutcome::Merged;
            }
        }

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
        MergeOutcome::Merged
    }

    pub(super) fn answer_task(
        &mut self,
        who: &str,
        answer: &rumi_core::protocol::TaskAnswer,
    ) -> Result<(), rumi_core::protocol::TaskAnswerError> {
        use crate::dispatch_log::{control, task};
        let mut record = task::load(&self.data, &answer.task_id).ok_or("任务不存在")?;
        if record
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.question.title == "离线排队超时")
            && answer.choice.as_deref() == Some("cancel")
        {
            let parent = record.confirmation.as_ref().unwrap().question.id.clone();
            self.cancel_job(who, &parent)
                .map_err(rumi_core::protocol::TaskAnswerError::from)?;
            record = task::load(&self.data, &record.id).ok_or("任务不存在")?;
            record.confirmation.as_mut().unwrap().answer = Some(answer.clone());
            task::archive_confirmation(&mut record);
            task::save(&self.data, &record)
                .map_err(|error| rumi_core::protocol::TaskAnswerError::from(error.to_string()))?;
            self.publish_tasks();
            return Ok(());
        }
        self.retire_pending_reviews();
        let confirmation = record.confirmation.as_ref().unwrap();
        if self.jobs.values().any(|job| {
            !job.foreground
                && !job.chat
                && job.review_of.is_empty()
                && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
        }) {
            return Err("原任务仍在执行或排队，不能回答".into());
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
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
        text.push_str(&format!(
            "\n\n原任务确认回答（task_id={}，question_id={}，version={}，submission_id={}）：\n问题：{}\n",
            record.id, answer.question_id, answer.version, answer.submission_id, confirmation.question.prompt,
        ));
        if let Some(option) = option {
            text.push_str(&format!("选择：{} — {}\n", option.id, option.label));
            if !option.cost.is_empty() {
                text.push_str(&format!("已确认代价：{}\n", option.cost));
            }
        }
        if !answer.text.trim().is_empty() {
            text.push_str(&format!("输入：{}\n", answer.text));
        }
        text.push_str(&format!(
            "原验收标准不变：{}\n仅按本次明确回答的范围续接；回答已接收不代表任务完成。",
            record.acceptance.join("；"),
        ));
        let reroute = confirmation.question.title != "离线排队超时"
            && rows
                .iter()
                .find(|row| row.id == record.id)
                .is_some_and(|root| source.from != root.from);
        let runner = if reroute {
            text.push_str(
                "\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；不要从头重跑。",
            );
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
                edit: rumi_core::protocol::is_rumi(&runner) && self.editors.contains(who),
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

    fn fulfill_confirmation_from_result(&mut self, job: &Job, full: &str) -> Result<bool, String> {
        use crate::dispatch_log::control::SYSTEM_FULFILL_PREFIX;
        let Some(link) = crate::agent::job_loop::answers_confirmation(full)? else {
            return Ok(false);
        };
        // 兑现方自身须先过验收：标记里的 acceptance_result 套到兑现任务记录上校验并落盘。
        let results = crate::agent::job_loop::acceptance_results(full)?;
        if let Some(mut completed) = self.task_record_for_gate(job) {
            if let Some(results) = &results {
                completed.acceptance_result = results.clone();
            }
            if let Some(error) = crate::dispatch_log::task::completion_error(&completed) {
                return Err(format!("兑现任务未通过验收，不能兑现原确认：{error}"));
            }
        }
        if let Some(results) = results {
            let task_id = crate::dispatch_log::task::owner(&self.data, &job.id)
                .unwrap_or_else(|| job.id.clone());
            crate::dispatch_log::task::apply_acceptance_results(&self.data, &task_id, results)
                .map_err(|error| format!("兑现任务的验收回报保存失败：{error}"))?;
        }
        let answer = rumi_core::protocol::TaskAnswer {
            task_id: link.task_id,
            question_id: link.question_id,
            version: link.version,
            submission_id: format!("{SYSTEM_FULFILL_PREFIX}{}", job.id),
            choice: link.choice,
            text: link.text,
        };
        crate::dispatch_log::control::fulfill_confirmation(
            &self.data,
            &answer,
            &job.id,
            &link.evidence,
        )
        .map_err(|error| error.message)
    }

    pub(super) fn withdraw_task_answer(
        &mut self,
        who: &str,
        answer: &rumi_core::protocol::TaskAnswer,
    ) -> Result<(), String> {
        use crate::dispatch_log::task;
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
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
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
        let row = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: Some(id.into()),
                limit: 1,
            },
        )
        .into_iter()
        .next()
        .ok_or("job 不存在；请指定完整 job id")?;
        if !crate::dispatch_log::control::same_requester_identity(&row.from, who) {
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
        let owner = crate::dispatch_log::task::owner(&self.data, id);
        let only_job = owner.as_ref().is_some_and(|owner| {
            !self.jobs.values().any(|job| {
                job.id != id
                    && crate::dispatch_log::task::owner(&self.data, &job.id).as_ref() == Some(owner)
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
            if let Err(error) = crate::dispatch_log::control::record(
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
            crate::dispatch_log::persist_meta(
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
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        // 带软删卡：删过的卡也要能 stop/pause 收口，不能只报「任务不存在或不可见」。
        let tasks = crate::dispatch_log::task::view_with_deleted(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| {
                task.id == id || task.job_id == id || task.jobs.iter().any(|job| job == id)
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
        crate::dispatch_log::task::pause_orphan(&mut shown, alive);
        let status = if action == TaskAction::Delete {
            &shown.status
        } else {
            &task.status
        };
        crate::dispatch_log::control::check(action, status, alive)?;
        let rec = crate::dispatch_log::task::load(&self.data, &task.id);
        match action {
            TaskAction::Delete => {
                // 链上记 cleared（task_list / view / pending_tasks 都认），记录标 deleted；落盘后重启也不回来。
                let ts = now_ms();
                let mut ids = vec![task.job_id.clone()];
                if task.id != task.job_id {
                    ids.push(task.id.clone());
                }
                for job_id in &ids {
                    crate::dispatch_log::persist_meta(
                        &self.data, job_id, "", "", "cleared", "", "", ts, "", "", "", "",
                    );
                }
                if rec.is_none() {
                    crate::dispatch_log::task::save(
                        &self.data,
                        &crate::dispatch_log::task::TaskRecord {
                            id: task.id.clone(),
                            title: task.title.clone(),
                            runner: task.runner.clone(),
                            created_ms: ts,
                            ..Default::default()
                        },
                    )
                    .map_err(|error| format!("删除记录保存失败：{error}"))?;
                }
                crate::dispatch_log::control::record(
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
                                || crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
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
                    crate::dispatch_log::control::record(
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
                                && crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
                                    == Some(&task.id)
                        })
                        .map(|job| job.id.clone())
                        .collect();
                    for id in &ids {
                        self.jobs.get_mut(id).unwrap().held = false;
                    }
                    let persist = self.save_queue().and_then(|()| {
                        crate::dispatch_log::control::record(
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
                    return Ok(crate::dispatch_log::task::load(&self.data, &task.id)
                        .map(|record| record.status.as_str().to_string())
                        .unwrap_or_default());
                }
                let origin =
                    crate::dispatch_log::root(&rows, &task.job_id).ok_or("任务链不完整")?;
                let reroute = rows
                    .iter()
                    .find(|row| row.id == task.job_id)
                    .is_some_and(|row| !row.from.is_empty() && row.from != origin.from);
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                flags.parent = task.job_id.clone();
                let goal = rec
                    .as_ref()
                    .map_or(origin.task.as_str(), |record| record.goal.as_str());
                flags.goal = Some(goal.to_string());
                if let Some(record) = &rec {
                    flags.priority = record.priority;
                    flags.resources = record.resources.clone();
                    flags.depends_on = record.depends_on.clone();
                }
                // 代主人续跑：以原提出人的身份入队，不改掉任务的提出人。
                let asker =
                    if !crate::dispatch_log::control::same_requester_identity(&origin.from, who)
                        && self.acts_for_owner(who, &origin.from)
                    {
                        origin.from.clone()
                    } else {
                        who.to_string()
                    };
                let who = asker.as_str();
                flags.edit =
                    rumi_core::protocol::is_rumi(&task.runner) && self.editors.contains(who);
                let text = crate::dispatch_log::control::resume_prompt(
                    &task.id,
                    goal,
                    &task.result,
                    rec.as_ref(),
                );
                let mut text = text;
                let runner = if reroute {
                    text.push_str(
                        "\n\n这条任务来自交接链。先重做一次意图识别，再交给最合适的执行者；按上面的续跑信息接着做，不要从头重跑。",
                    );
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
                crate::dispatch_log::control::record(&self.data, &id, action, who, &job_id, None)?;
            }
        }
        Ok(crate::dispatch_log::task::load(&self.data, &task.id)
            .map(|record| record.status.as_str().to_string())
            .unwrap_or_default())
    }

    pub(super) fn reassign_task(
        &mut self,
        who: &str,
        id: &str,
        runner: &str,
    ) -> Result<(), String> {
        let runner = runner.trim();
        if runner.is_empty() {
            return Err("请指定要改派的执行者".into());
        }
        if let Some(why) = self.assignee_rejection(runner) {
            return Err(why);
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let tasks = crate::dispatch_log::task::view(&self.data, &rows, who);
        let mut task = tasks
            .iter()
            .find(|task| {
                task.id == id || task.job_id == id || task.jobs.iter().any(|job| job == id)
            })
            .cloned()
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
            return Err("已完成的任务不能改派".into());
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
        let rec = crate::dispatch_log::task::load(&self.data, &task.id);
        let current = rec
            .as_ref()
            .map(|record| record.runner.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(task.runner.as_str());
        if current == runner && !self.assignee_missing(current) {
            return Err("已经是这个执行者".into());
        }
        if !self.is_workspace_owner(who)
            && !crate::dispatch_log::control::same_requester_identity(&task.from, who)
            && !rumi_core::protocol::is_rumi(who)
        {
            return Err("只有工作区主人、任务发起人或 rumi 可以改派".into());
        }

        let queued: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && (job.id == task.job_id
                        || crate::dispatch_log::task::owner(&self.data, &job.id).as_deref()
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
            record.pause_req = false;
            record.empty_continue_streak = 0;
            record.technical_continue_streak = 0;
            record.technical_continue_error.clear();
            if record.status != crate::dispatch_log::task::TaskStatus::Running {
                record.status = crate::dispatch_log::task::TaskStatus::Queued;
            }
            // 卡面只有一句结论的，改派后接手方看不到前因：挂当前会话链接并补一句提示，
            // 不搬对话原文。判定与写入都在 dispatch_log::task，这里只负责触发与留档。
            let session = crate::dispatch_log::task::attach_session_origin(record);
            record.updated_ms = now_ms();
            if let Err(error) = crate::dispatch_log::task::save(&self.data, record) {
                for job in queued {
                    self.jobs.insert(job.id.clone(), job);
                }
                let _ = self.save_queue();
                return Err(format!("任务记录保存失败：{error}"));
            }
            if let Some(session) = session {
                crate::dispatch_log::task::append_log(
                    &self.data,
                    &task.id,
                    "session_context",
                    None,
                    &task.job_id,
                    &format!("改派前按卡上会话 {session} 补上下文：前因在会话里，只挂链接不搬正文"),
                );
            }
            crate::dispatch_log::task::append_log(
                &self.data,
                &task.id,
                "control:reassign",
                (record.cursor > 0).then_some(record.cursor),
                &task.job_id,
                &format!("{who} 将执行者从 {previous} 改为 {runner}"),
            );
        }

        let origin = crate::dispatch_log::root(&rows, &task.job_id);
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
        flags.edit = rumi_core::protocol::is_rumi(runner) && self.editors.contains(who);
        let last = if task
            .result
            .contains(crate::dispatch_log::task::MISSING_ASSIGNEE)
            || task.result.contains("执行者不在")
            || task.result.contains("等待执行者")
            || task.result.starts_with("排队：")
        {
            ""
        } else {
            task.result.as_str()
        };
        let text = crate::dispatch_log::control::resume_prompt(&task.id, goal, last, rec.as_ref());
        let (scope, peer) = (task.scope, task.peer.clone());
        if self.assign(runner, scope, who, peer, text, flags).is_none() {
            self.publish_tasks();
            return Err("任务已改派，但新执行者尚未入队".into());
        }
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn resume_context(
        &self,
        asker: &str,
        runner: &str,
        text: String,
        flags: &mut AskFlags,
    ) -> String {
        if flags.images.is_empty() && self.is_progress_query(asker, Scope::Room, &text) {
            return text;
        }
        let pending: Vec<_> = crate::dispatch_log::pending_tasks(&self.data, Some(asker))
            .into_iter()
            .filter(|row| {
                row.runner == runner
                    && text
                        .split(|c: char| {
                            !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.')
                        })
                        .any(|word| word == row.id)
            })
            .collect();
        let [pending] = pending.as_slice() else {
            return text;
        };
        if self
            .jobs
            .values()
            .any(|job| job.id == pending.id || job.parent == pending.id)
        {
            return text;
        }
        flags.parent = pending.id.clone();
        flags.task = true;
        flags.managed = pending.kind == "managed_task";
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if let Some(origin) = crate::dispatch_log::root(&rows, &pending.id) {
            flags.goal = Some(format!(
                "{}\n\n来自 {asker} 的条件更新（不替代原验收标准）：\n{text}",
                origin.task,
            ));
        }
        crate::agent::job_loop::resume_task(&pending, &text)
    }
    pub(super) fn link_task(&self, job: &mut Job, id: &str) -> Result<(), String> {
        if job.scope != Scope::Room {
            return Err("私信不能关联房间任务".into());
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let owner = crate::dispatch_log::root(&rows, &job.id).ok_or("当前任务链无法读取")?;
        let target = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or("关联任务不存在")?;
        let origin = crate::dispatch_log::root(&rows, id).ok_or("关联任务链无效")?;
        if !job.foreground
            && owner.id != origin.id
            && matches!(owner.kind.as_str(), "task" | "managed_task" | "review")
        {
            return Err("续派 task_id 不属于当前任务链".into());
        }
        if target.scope != "room"
            || origin.from != owner.from
            || !matches!(target.kind.as_str(), "task" | "review" | "managed_task")
            || matches!(target.phase.as_str(), "cleared")
            || matches!(target.result.as_str(), STOPPED | "断线取消")
        {
            return Err("不能关联其他提出人、私信或已清空/停止的任务".into());
        }
        let mut cursor = target;
        loop {
            if cursor.phase == "cleared" {
                return Err("不能关联已清空的任务链".into());
            }
            if cursor.id == job.id {
                return Err("任务关联不能形成环".into());
            }
            if cursor.parent.is_empty() {
                break;
            }
            cursor = rows
                .iter()
                .find(|row| row.id == cursor.parent)
                .ok_or("关联任务链无效")?;
        }
        job.parent = id.to_string();
        job.task = true;
        job.managed |= origin.kind == "managed_task" || target.kind == "managed_task";
        if owner.id != origin.id {
            job.goal = format!(
                "{}\n\n本次请求（不替代原验收标准）：\n{}",
                origin.task, job.goal,
            );
        }
        Ok(())
    }

    pub(super) fn queue_review(&mut self, job: &Job, phase: Phase, result: &str) {
        if self.review_has_pending_gate(&job.id) {
            self.retire_pending_reviews();
            return;
        }
        if let Some(reason) = crate::agent::job_loop::guard_reason(result) {
            self.record_guard(job, &reason);
            return;
        }
        if job.scope != Scope::Room || job.rumi || !job.task || self.reviews.contains_key(&job.id) {
            return;
        }
        let review_id = self
            .jobs
            .values()
            .find(|review| review.review_of == job.id)
            .map(|review| review.id.clone())
            .unwrap_or_default();
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let Some(origin) = crate::dispatch_log::root(&rows, &job.id) else {
            self.review_error(&job.asker, "找不到原任务，结果未自动回传");
            return;
        };
        let asker = origin.from.clone();
        self.reviews.insert(
            job.id.clone(),
            ReviewEvent {
                asker: asker.clone(),
                runner: shown_runner(job),
                goal: job.goal.clone(),
                result: result.to_string(),
                phase: crate::dispatch_log::phase_name(phase).into(),
                review_id,
            },
        );
        if let Err(error) = self.try_save() {
            self.review_error(&asker, &format!("回传事件保存失败：{error}"));
            return;
        }
        self.deliver_reviews();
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

    pub(super) fn ack_review(&mut self, job: &Job) {
        if !self
            .reviews
            .get(&job.review_of)
            .is_some_and(|event| event.review_id == job.id)
        {
            return;
        }
        let event = self.reviews.remove(&job.review_of).unwrap();
        if let Err(error) = self.try_save() {
            let asker = event.asker.clone();
            self.reviews.insert(job.review_of.clone(), event);
            self.review_error(&asker, &format!("回传确认保存失败：{error}"));
        }
    }

    fn review_has_pending_gate(&self, source: &str) -> bool {
        crate::dispatch_log::task::owner(&self.data, source)
            .is_some_and(|id| self.task_has_pending_gate(&id))
    }

    pub(super) fn retire_pending_reviews(&mut self) -> bool {
        let queued: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && !job.review_of.is_empty()
                    && self.review_has_pending_gate(&job.review_of)
            })
            .map(|job| job.id.clone())
            .collect();
        let removed: Vec<_> = queued
            .into_iter()
            .filter_map(|id| self.jobs.remove(&id))
            .collect();
        if !removed.is_empty() {
            if let Err(message) = self.save_queue() {
                let asker = removed[0].asker.clone();
                for job in removed {
                    self.jobs.insert(job.id.clone(), job);
                }
                self.review_error(&asker, &message);
                return false;
            }
        }
        let mut changed = !removed.is_empty();
        for job in removed {
            self.archive(&job, "blocked", "原任务待决问题未回答，自动收回评审");
        }
        let sources: Vec<_> = self
            .reviews
            .keys()
            .filter(|source| self.review_has_pending_gate(source))
            .cloned()
            .collect();
        for source in sources {
            let event = self.reviews.remove(&source).unwrap();
            if let Err(error) = self.try_save() {
                self.reviews.insert(source, event.clone());
                self.review_error(&event.asker, &format!("待决评审清理失败：{error}"));
            } else {
                changed = true;
            }
        }
        changed
    }

    pub(super) fn deliver_reviews(&mut self) {
        self.retire_pending_reviews();
        if self.reviews.is_empty() || self.runner_host(RUMI).is_none() {
            return;
        }
        let rows = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for (source, event) in self.reviews.clone() {
            if let Some(reason) = crate::agent::job_loop::guard_reason(&event.result) {
                self.record_guard_notice(&source, &event.runner, &reason);
                self.reviews.remove(&source);
                if let Err(error) = self.try_save() {
                    let asker = event.asker.clone();
                    self.reviews.insert(source, event);
                    self.review_error(&asker, &format!("守卫回传事件清理失败：{error}"));
                }
                continue;
            }
            if self.review_has_pending_gate(&source) {
                continue;
            }
            if let Some(review_id) = self
                .jobs
                .values()
                .find(|job| job.review_of == source)
                .map(|job| job.id.clone())
            {
                if event.review_id != review_id {
                    self.reviews.get_mut(&source).unwrap().review_id = review_id;
                    if let Err(error) = self.try_save() {
                        self.reviews.get_mut(&source).unwrap().review_id = event.review_id.clone();
                        self.review_error(&event.asker, &format!("回传关联保存失败：{error}"));
                    }
                }
                continue;
            }
            if self.jobs.contains_key(&event.review_id) {
                continue;
            }
            if rows.iter().any(|row| {
                row.id == event.review_id
                    && (matches!(row.phase.as_str(), "accepted" | "blocked" | "cleared")
                        || (row.phase == "handoff"
                            && rows.iter().any(|child| child.parent == row.id))
                        || row.result == STOPPED)
            }) {
                self.reviews.remove(&source);
                self.save();
                continue;
            }
            if !event.review_id.is_empty() {
                crate::dispatch_log::persist_meta(
                    &self.data,
                    &event.review_id,
                    "",
                    "",
                    "error",
                    "",
                    "断线取消",
                    now_ms(),
                    "",
                    "",
                    "",
                    "",
                );
            }
            let text = serde_json::json!({
                "event": "task_result", "source_id": source, "from": event.runner,
                "asker": event.asker,
                "runner": event.runner, "goal": event.goal, "status": event.phase,
                "result": event.result,
            })
            .to_string();
            let mut flags = AskFlags::task(None);
            flags.parent = source.clone();
            flags.task = true;
            flags.managed = crate::dispatch_log::query(
                &self.data,
                &crate::dispatch_log::JobQuery {
                    id: Some(source.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.edit = self.editors.contains(&event.asker);
            flags.review_of = source;
            flags.goal = Some(event.goal);
            self.assign(RUMI, Scope::Room, &event.asker, None, text, flags);
        }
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
    ///
    /// job 可能已经收口（本地对话拉不起来、任务跑完、卡是收口后才建的），
    /// 这时按派发记录取原发言——标记是持久事实，不该因为内存里没了那行 job 就丢。
    pub(super) fn tag_assign_for_job(&mut self, job_id: &str) {
        let Some(card_id) = crate::dispatch_log::task::owner(&self.data, job_id) else {
            return;
        };
        let (scope, id, from, peer) = match self.jobs.get(job_id) {
            Some(job) => (
                job.scope,
                job.submission_id.clone(),
                job.asker.clone(),
                job.to.clone(),
            ),
            None => match self.dispatched_line(job_id) {
                Some((scope, id, from)) => (scope, id, from, None),
                None => return,
            },
        };
        if id.is_empty() {
            return;
        }
        self.retag_msg(scope, &id, &from, peer.as_deref(), &card_id);
    }

    /// 派发记录里这条 job 的发言：作用域、原发言 id、发起人。job 已收口时唯一的事实来源。
    fn dispatched_line(&self, job_id: &str) -> Option<(Scope, String, String)> {
        let row = crate::dispatch_log::query(
            &self.data,
            &crate::dispatch_log::JobQuery {
                id: Some(job_id.to_string()),
                limit: 0,
            },
        )
        .into_iter()
        .next()?;
        let scope = if row.scope == "room" {
            Scope::Room
        } else {
            Scope::Dm
        };
        Some((scope, row.submission_id, row.from))
    }

    /// 客户端按 id 命中已有的那颗气泡，只换标记，正文与他人可见性不动。
    pub(super) fn retag_msg(
        &mut self,
        scope: Scope,
        id: &str,
        from: &str,
        peer: Option<&str>,
        card_id: &str,
    ) {
        let touched = match scope {
            Scope::Room => retag_in(self.room.iter_mut(), id, card_id),
            Scope::Dm => match peer {
                Some(peer) => match self.dms.get_mut(&super::util::pair(from, peer)) {
                    Some(log) => retag_in(log.iter_mut(), id, card_id),
                    None => None,
                },
                // 对端未知（job 已收口）：按原发言 id 在两个方向的私信里找。
                None => self
                    .dms
                    .values_mut()
                    .find_map(|log| retag_in(log.iter_mut(), id, card_id)),
            },
        };
        let Some((text, from, to, ts)) = touched else {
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
            tag: rumi_core::protocol::TAG_ASSIGN.into(),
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
        let ts = now_ms();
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

    pub(super) fn record_guard(&mut self, job: &Job, reason: &str) {
        self.record_guard_notice(&job.id, &shown_runner(job), reason);
    }

    fn record_guard_notice(&mut self, source: &str, runner: &str, reason: &str) {
        let id = crate::dispatch_log::task::owner(&self.data, source)
            .unwrap_or_else(|| source.to_string());
        if crate::dispatch_log::task::read_log(&self.data, &id)
            .iter()
            .any(|line| {
                line["event"] == "guard" && line["job_id"] == source && line["note"] == reason
            })
        {
            return;
        }
        crate::dispatch_log::task::append_log(&self.data, &id, "guard", None, source, reason);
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

    /// 同一 session（房间或同一条私信）里占着对话 lane 的 job。
    ///
    /// 对话线与交互线互斥（scheduler 的 `等待对话任务`），两条都算「占着 lane」，
    /// 所以让位要认出 chat 与 foreground 两种。
    fn running_chat_job(
        &self,
        runner: &str,
        scope: Scope,
        who: &str,
        to: Option<&str>,
    ) -> Option<String> {
        let peer = to.unwrap_or_default();
        self.jobs
            .values()
            .filter(|job| {
                (job.chat || job.foreground)
                    && job.scope == scope
                    && job.life == Life::Inflight
                    && job.runner == runner
                    && match scope {
                        Scope::Room => job.to.is_none(),
                        Scope::Dm => {
                            job.to.as_deref() == to && (job.asker == who || job.asker == peer)
                        }
                    }
            })
            .min_by_key(|job| job.seq)
            .map(|job| job.id.clone())
    }

    /// 对话 lane 让位：把在跑的那一轮快照成任务卡，写入权转给它，老 job 在工具边界收口。
    ///
    /// 返回接管写入权的任务卡号；`None` 表示这次不让位（调用方照旧把新消息插进那一轮）。
    pub(super) fn yield_chat_lane(
        &mut self,
        job_id: &str,
        who: &str,
        new_text: &str,
    ) -> Option<String> {
        // 同一轮只让位一次：第二次新消息照常插追问，不重复建卡。
        if let Some(card_id) = self.yield_cards.get(job_id) {
            return Some(card_id.clone());
        }
        let old = self.jobs.get(job_id)?.clone();
        if old.life != Life::Inflight {
            return None;
        }
        let lines = crate::dispatch_log::task::tool_event_lines(&self.data, job_id);
        let facts = super::lane_yield::landed_facts(&lines);
        let body = super::lane_yield::card_body(&super::lane_yield::LaneSnapshot {
            goal: &old.text,
            facts: &facts,
            new_message: new_text,
        });
        let runner = if old.rumi || rumi_core::protocol::is_rumi(&old.runner) {
            old.runner.clone()
        } else {
            RUMI.to_string()
        };
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.chat = false;
        flags.submission_id = format!("lane-yield:{job_id}");
        let card_id = self.assign(&runner, old.scope, who, None, body, flags)?;
        // 交接卡直接开跑（status=queued 即调度）：被让位的那一轮已经在跑，不该再等确认。
        if let Some(mut record) = crate::dispatch_log::task::load(&self.data, &card_id) {
            record.title = super::lane_yield::card_title(&old.text);
            record.status = crate::dispatch_log::task::TaskStatus::Queued;
            record.acceptance =
                vec!["按交接正文里的落点核对现状，接着做完未完成部分，给出可核对结论".to_string()];
            if record.steps.is_empty() {
                record.steps = vec![rumi_core::protocol::TaskStep {
                    n: 1,
                    title: "接续被让位的那一轮：先核对事实落点，再继续未完成的部分".into(),
                    status: rumi_core::protocol::StepStatus::Pending,
                    ..Default::default()
                }];
            }
            if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                crate::log_err(
                    &self.data,
                    &format!("让位交接卡写入失败 {card_id}: {error}"),
                );
            }
        }
        self.yield_cards.insert(job_id.to_string(), card_id.clone());
        let receipt = format!("上一件事已转任务 {card_id}，结论会回到这里");
        let yield_id = format!("{}{card_id}", super::lane_yield::YIELD_ID_PREFIX);
        if old.host == HUB_CHAT_HOST {
            crate::agent::followup::push(job_id, &yield_id, &receipt);
        } else {
            self.send_to(
                &old.host,
                &ServerMsg::Followup {
                    job_id: job_id.to_string(),
                    id: yield_id,
                    text: receipt.clone(),
                },
            );
        }
        if old.scope == Scope::Room {
            self.note_tagged(&receipt, rumi_core::protocol::TAG_DISPATCH, &card_id);
        } else {
            self.send_person(
                who,
                &ServerMsg::Sys {
                    text: receipt,
                    ts: now_ms(),
                    tag: rumi_core::protocol::TAG_DISPATCH.into(),
                    task_id: card_id.clone(),
                },
            );
        }
        self.publish_tasks();
        Some(card_id)
    }

    pub(super) fn assign(
        &mut self,
        runner: &str,
        scope: Scope,
        asker: &str,
        to: Option<String>,
        text: String,
        mut flags: AskFlags,
    ) -> Option<String> {
        // 短回复先看有没有待答记录：命中就按记录解释指代，转成零上下文任务卡。
        // 不命中（含 hey 类寒暄）照旧走普通对话，不建卡。
        if flags.chat && flags.review_of.is_empty() && flags.images.is_empty() {
            if let Some(card_id) =
                self.answer_pending_question(runner, scope, asker, to.as_deref(), &text)
            {
                return Some(card_id);
            }
        }
        if flags.review_of.is_empty()
            && flags.images.is_empty()
            && self.is_progress_query(asker, scope, &text)
        {
            flags.task = false;
            flags.managed = false;
            flags.edit = false;
            flags.foreground = true;
            flags.parent.clear();
            flags.goal = None;
        }
        let runner = if runner.contains('/') {
            flags.rumi = self.qualified_rumi(runner) || rumi_core::protocol::is_rumi(runner);
            runner.trim()
        } else if flags.rumi || rumi_core::protocol::is_rumi(runner) {
            flags.rumi = true;
            RUMI
        } else {
            runner.trim()
        };
        let host = match self.runner_host(runner) {
            Some(host) => host,
            None if rumi_core::protocol::device_agent_parts(runner)
                .is_some_and(|(owner, _, _)| owner == "*")
                && self.resolve_runner(Some(runner)).is_ok() =>
            {
                String::new()
            }
            None if !runner.contains('/') && self.assignee_rejection(runner).is_none() => {
                String::new()
            }
            None => {
                let why = self
                    .assignee_rejection(runner)
                    .unwrap_or_else(|| format!("无法解析执行 agent 或机器：{runner}"));
                self.review_error(asker, &format!("{why}；任务未入队"));
                return None;
            }
        };
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let job_id = nid();
        let review_of = flags.review_of.clone();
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
                sent_text: String::new(),
                images: flags.images,
                answer: String::new(),
                status: String::new(),
                execution: rumi_core::protocol::ExecutionState::Running,
                life: Life::Queued,
                seq,
                edit: flags.edit,
                rumi: flags.rumi,
                watch: flags.watch,
                relay_path: flags.relay_path,
                parent: flags.parent,
                task: flags.task,
                review_of: flags.review_of,
                chat: flags.chat,
                isolated_stop: false,
                managed: flags.managed,
                cron: flags.cron,
                submission_id: flags.submission_id,
                accepted_ms: now_ms(),
                offline_since_ms: None,
                heartbeat_ms: 0,
                foreground: flags.foreground,
                priority: flags.priority,
                resources: flags.resources,
                depends_on: flags.depends_on,
                held: false,
                turn: None,
            },
        );
        if let Err(message) = self.save_queue() {
            self.jobs.remove(&job_id);
            self.send_person(asker, &ServerMsg::Err { message });
            return None;
        }
        if let Some(event) = self.reviews.get_mut(&review_of) {
            let previous = event.review_id.clone();
            event.review_id = job_id.clone();
            if let Err(error) = self.try_save() {
                self.jobs.remove(&job_id);
                if let Err(message) = self.save_queue() {
                    self.review_error(asker, &message);
                }
                self.reviews.get_mut(&review_of).unwrap().review_id = previous;
                self.review_error(asker, &format!("回传投递保存失败：{error}"));
                return None;
            }
        }
        self.remember_job(&job_id, "queued", "");
        let runner = shown_runner(self.jobs.get(&job_id).unwrap());
        self.update_status(&job_id, format!("{runner} 正在处理（排队中）"));
        self.schedule();
        Some(job_id)
    }

    pub(super) fn launch(&mut self, id: &str) {
        let Some(job) = self.jobs.get(id) else {
            return;
        };
        let queued = job.life == Life::Queued;
        if queued && !self.eligible(job) {
            return;
        }
        let asker = job.asker.clone();
        let (host, request) = match self.job_request(id) {
            Ok(Some(request)) => request,
            Ok(None) => return,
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
                return;
            }
        };
        let job = self.jobs.get_mut(id).unwrap();
        job.life = Life::Inflight;
        job.host = host.clone();
        job.execution_device = if host == HUB_CHAT_HOST {
            self.local_device
                .as_ref()
                .map(|(device, _)| device.clone())
                .or_else(|| self.machine.first().cloned())
                .unwrap_or_default()
        } else {
            self.seats
                .get(&host)
                .map(|seat| seat.device.clone())
                .unwrap_or_default()
        };
        if queued {
            if let Err(message) = self.save_queue() {
                let job = self.jobs.get_mut(id).unwrap();
                job.life = Life::Queued;
                job.execution_device.clear();
                self.send_person(&asker, &ServerMsg::Err { message });
                return;
            }
            self.remember_job(id, "inflight", "");
        }
        if let ServerMsg::Job { text, .. } = &request {
            self.update_status(
                id,
                format!(
                    "{} 正在处理（准备处理 {}；等待接通）",
                    shown_runner(self.jobs.get(id).unwrap()),
                    crate::agent::llm::one_line(text),
                ),
            );
        }
        if self.jobs.get(id).is_some_and(|job| job.chat) {
            let ServerMsg::Job {
                text,
                mcp_config,
                images,
                ..
            } = request
            else {
                return;
            };
            self.launch_local_chat(id, text, mcp_config, images);
            return;
        }
        if host == HUB_CHAT_HOST {
            self.launch_local_job(id, request);
            return;
        }
        self.send_to(&host, &request);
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

    fn job_request(&self, id: &str) -> Result<Option<(String, ServerMsg)>, String> {
        let Some(job) = self.jobs.get(id) else {
            return Ok(None);
        };
        let Some(host) = self.runner_host_for_job(job) else {
            return Ok(None);
        };
        let runner = job.runner.clone();
        let voice = if let Some(voice) = self.qualified_voice(&runner) {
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
        let mcp_config = self.mcp_configs.get(&asker).cloned();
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
        let images = job.images.clone();
        let edit = job.edit;
        let rumi = job.rumi;
        let review = !job.review_of.is_empty();
        let chat = job.chat;
        let task = job.managed || job.submission_id.starts_with("manual-continue:");
        let foreground = job.foreground;
        let progress_query = self.is_progress_job(job);
        // 任务（含追问续跑）只读自己的任务线，不带房间最近聊天。后台 lane 的 job
        // （定时、任务执行、agent 派发）一律不带：它的上下文由派发文本自带。
        let background = !chat && !foreground;
        let task_owned =
            background && (task || crate::dispatch_log::task::owner(&self.data, id).is_some());
        let mut transcript = if background || task_owned {
            Vec::new()
        } else {
            self.transcript(scope, &asker, &runner)
        };
        if scope == Scope::Room && !chat {
            let rows = crate::dispatch_log::query(
                &self.data,
                &crate::dispatch_log::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let owner = crate::dispatch_log::root(&rows, id)
                .map(|row| row.from.as_str())
                .unwrap_or(&asker);
            let agents: Vec<_> = self
                .backend_rows()
                .into_iter()
                .map(|backend| {
                    let duty = if backend.name == RUMI {
                        None
                    } else {
                        crate::agent::backends::duty(&self.data, &backend.name)
                            .map(|body| crate::clip_head(&body, 600))
                    };
                    serde_json::json!({"name": backend.name, "state": backend.state, "duty": duty})
                })
                .collect();
            // 只交代本任务自己，不附带同一个人的其他任务，避免执行时串到别的任务。
            transcript.push(Line {
                from: crate::hub::TASK_FROM.into(),
                text: serde_json::json!({
                    "request_id": id, "from": owner,
                    "related_task": job.parent, "goal": job.goal,
                    "agents": agents,
                })
                .to_string(),
            });
        }
        if !chat && !foreground {
            let state = crate::dispatch_log::task::owner(&self.data, id)
                .and_then(|task_id| crate::dispatch_log::task::load(&self.data, &task_id))
                .or_else(|| crate::dispatch_log::task::load(&self.data, id))
                .map(|rec| crate::dispatch_log::context::task_state(&rec));
            if let Some(state) = state {
                transcript.push(Line {
                    from: crate::dispatch_log::context::STATE_FROM.into(),
                    text: state,
                });
            }
        }
        let prior = if rumi && !review && !task && !chat && !progress_query {
            self.peer_progress(id, &runner)
        } else {
            String::new()
        };
        let duty = if rumi {
            crate::agent::backends::duty(&self.data, RUMI).unwrap_or_default()
        } else if voice.is_empty() {
            String::new()
        } else {
            crate::agent::backends::duty(&self.data, &voice).unwrap_or_default()
        };
        Ok(Some((
            host,
            ServerMsg::Job {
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
                review,
                voice,
                prior,
                duty,
                chat,
                task,
                foreground,
                cron: job.cron,
            },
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
    ) {
        self.archive(
            job,
            crate::dispatch_log::phase_name(phase),
            archive_detail.unwrap_or(&text),
        );
        if !job.review_of.is_empty() && text.is_empty() {
            return;
        }
        let watch = job.watch.clone();
        let lane = Some(hidden_report(job));
        let report = self.terminal_report(job, phase, &text);
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase,
                text: report,
                ts: now_ms(),
                gateway_diag,
            },
            watch.as_deref(),
            lane,
            interactive_turn(job),
        );
    }

    /// 客户端/执行者断线。任务类 job 落成 paused（可续跑，不记 error）；
    /// 普通派发仍记「断线取消」，由客户端重连后重发，避免出现第二条链。
    /// 线上仍推 Error「断线取消」给在线客户端，旧客户端据此停止跟踪。
    pub(super) fn end_disconnected(&mut self, job: &Job) {
        if !(job.task || job.managed || !job.review_of.is_empty()) {
            self.emit_terminal(job, Phase::Error, DISCONNECTED.into());
            return;
        }
        // Prog 也会进 hist；ts 取在落盘之前，合并时同 id 以更晚/同时的 log/jobs 为准。
        let ts = now_ms();
        self.archive(job, "paused", &disconnect_pause_note(job, ts));
        let report = DISCONNECTED.to_string();
        self.publish(
            &ServerMsg::Prog {
                job_id: job.id.clone(),
                scope: job.scope,
                asker: job.asker.clone(),
                runner: shown_runner(job),
                to: job.to.clone(),
                phase: Phase::Error,
                text: report,
                ts,
                gateway_diag: None,
            },
            job.watch.as_deref(),
            Some(hidden_report(job)),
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
        // cron 卡在客户端本地队列等太久被跳过：落 paused，不记 error——定时任务下一轮
        // 自己会再来，计一次失败只会污染台账。文本前缀由客户端专属发送，模型不会产出。
        if phase == Phase::Error && text.starts_with(rumi_core::protocol::QUEUE_SKIPPED) {
            let Some(job) = self.jobs.remove(job_id) else {
                return;
            };
            let runner = job.runner.clone();
            self.archive(&job, "paused", &text);
            self.ack_review(&job);
            let ts = now_ms();
            self.publish(
                &ServerMsg::Prog {
                    job_id: job.id.clone(),
                    scope: job.scope,
                    asker: job.asker.clone(),
                    runner: shown_runner(&job),
                    to: job.to.clone(),
                    phase,
                    text,
                    ts,
                    gateway_diag,
                },
                job.watch.as_deref(),
                Some(hidden_report(&job)),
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
            if let Some(reason) = crate::agent::job_loop::guard_reason(&text) {
                let job = job.clone();
                self.record_guard(&job, &reason);
                return;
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
            self.ack_review(&job);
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
        // 这一轮已经收口，让位记录不再需要：交接卡自己会活下去。
        self.yield_cards.remove(&job.id);
        let gateway_archive_detail = gateway_diag
            .as_ref()
            .filter(|_| phase == Phase::Error)
            .map(|diag| gateway_diag_archive_detail(&full, diag));
        if job.submission_id.starts_with("manual-continue:") {
            let request = crate::task_ops::ContinueRequest::decode(&job.text);
            match request {
                Ok(Some(request)) => {
                    let conclusion = crate::agent::job_loop::public_text(&full);
                    self.emit_terminal_with_archive_detail(
                        &job,
                        phase,
                        conclusion.clone(),
                        gateway_archive_detail.as_deref(),
                        gateway_diag.clone(),
                    );
                    if let Some(mut record) =
                        crate::dispatch_log::task::load(&self.data, &request.task_id)
                    {
                        let note = format!(
                            "你说了什么：\n{}\n→ 得到什么结论：\n{conclusion}",
                            request.text
                        );
                        crate::dispatch_log::task::append_log(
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
                        record.events.push(crate::dispatch_log::task::TaskStep {
                            n,
                            title: "手动继续：输入 → 结论".into(),
                            summary: note,
                            job_id: job.id.clone(),
                            agent: job.runner.clone(),
                            status: if phase == Phase::Done {
                                crate::dispatch_log::task::StepStatus::Done
                            } else {
                                crate::dispatch_log::task::StepStatus::Failed
                            },
                            started_ms: job.accepted_ms,
                            ended_ms: now_ms(),
                            ..Default::default()
                        });
                        if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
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
        if !job.review_of.is_empty() && self.review_has_pending_gate(&job.review_of) {
            self.archive(&job, "blocked", "原任务待决问题未回答，忽略迟到评审");
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        if let Some(reason) = crate::agent::job_loop::guard_reason(&full) {
            self.record_guard(&job, &reason);
            return;
        }
        if self.is_progress_job(&job) {
            job.task = false;
            job.managed = false;
            job.parent.clear();
            self.emit_terminal_with_archive_detail(
                &job,
                phase,
                crate::agent::job_loop::public_text(&full),
                gateway_archive_detail.as_deref(),
                gateway_diag.clone(),
            );
            self.promote(&job.runner);
            return;
        }
        if job.chat {
            let conclusion = crate::agent::job_loop::public_text(&full);
            self.emit_terminal_with_archive_detail(
                &job,
                phase,
                with_turn_stats(job.turn, &conclusion),
                // 归档留净文本：统计那一行只给会话看得见，不进 chat 日志。
                Some(
                    gateway_archive_detail
                        .as_deref()
                        .unwrap_or(conclusion.as_str()),
                ),
                gateway_diag.clone(),
            );
            if phase == Phase::Done {
                // 这轮以选项式提问收尾就落一条待答记录：下一句短回复才有指代可查。
                self.remember_pending_question(&job, &conclusion);
                self.retire_superseded_queued_jobs(&job);
            }
            self.promote(&job.runner);
            return;
        }
        if phase == Phase::Error && full.starts_with(crate::agent::llm::STARTUP_FAILED) {
            self.emit_terminal_with_archive_detail(
                &job,
                phase,
                full.clone(),
                gateway_archive_detail.as_deref(),
                gateway_diag.clone(),
            );
            self.queue_review(&job, phase, &full);
            self.ack_review(&job);
            self.promote(&job.runner);
            return;
        }
        // A conversation answer must not become a terminal update of a live task.
        if !job.foreground {
            if let Ok(id) = crate::agent::job_loop::task_id(&full) {
                if !id.is_empty() && id != job.id && id != job.parent {
                    let rows = crate::dispatch_log::query(
                        &self.data,
                        &crate::dispatch_log::JobQuery {
                            id: None,
                            limit: usize::MAX,
                        },
                    );
                    if !crate::dispatch_log::root(&rows, &job.id).is_some_and(|root| root.id == id)
                    {
                        if let Err(error) = self.link_task(&mut job, &id) {
                            let message =
                                format!("{} 已忽略任务关联 {id}：{error}", shown_runner(&job));
                            if job.scope == Scope::Room {
                                self.note(&message);
                            } else {
                                self.send_person(&job.asker, &ServerMsg::Err { message });
                            }
                        }
                    }
                }
            }
        }
        let source_status = if job.review_of.is_empty() {
            None
        } else {
            crate::agent::job_loop::task_result_status(&job.text)
        };
        let verdict = crate::agent::job_loop::review(&crate::agent::job_loop::Input {
            failed: phase == Phase::Error,
            text: &full,
            review: !job.review_of.is_empty(),
            source_status: source_status.as_deref(),
        });
        let runner = job.runner.clone();
        job.task |= crate::agent::job_loop::is_task(&full)
            || matches!(verdict, crate::agent::job_loop::Verdict::Blocked { .. });
        if job.foreground && crate::agent::job_loop::task_id(&full).is_ok_and(|id| !id.is_empty()) {
            job.task = false;
        }
        let verdict = self.enforce_completion_gate(&job, phase, &full, verdict);
        // 执行出错时把真实错误写进原因，别让任务卡停在一句笼统的「执行任务失败」上。
        let verdict = match verdict {
            crate::agent::job_loop::Verdict::Blocked { reason } if phase == Phase::Error => {
                crate::agent::job_loop::Verdict::Blocked {
                    reason: failure_reason(&full, &reason),
                }
            }
            other => other,
        };
        // 取不到待决问题时保留原原因：blocked 不等于「在等你拍板」。
        let (verdict, question) =
            if matches!(verdict, crate::agent::job_loop::Verdict::Blocked { .. })
                && job.review_of.is_empty()
            {
                match crate::agent::job_loop::question(&full) {
                    Ok(Some(question)) => (verdict, Some(question)),
                    Ok(None) => (verdict, None),
                    Err(error) => match verdict {
                        crate::agent::job_loop::Verdict::Blocked { reason } => (
                            crate::agent::job_loop::Verdict::Blocked {
                                reason: format!("{reason}（待决问题格式无效：{error}）"),
                            },
                            None,
                        ),
                        other => (other, None),
                    },
                }
            } else {
                (verdict, None)
            };
        if phase == Phase::Done
            && matches!(
                verdict,
                crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
            )
            && job.review_of.is_empty()
        {
            match self.fulfill_confirmation_from_result(&job, &full) {
                Ok(true) => self.publish_tasks(),
                Ok(false) => {}
                Err(message) => {
                    crate::log_err(
                        &self.data,
                        &format!("任务 {} 系统兑现 confirmation 失败：{message}", job.id),
                    );
                    self.send_person(&job.asker, &ServerMsg::Err { message });
                }
            }
        }
        match verdict {
            crate::agent::job_loop::Verdict::Pass => {
                let shown = terminal_line(&job, &full, "已完成");
                self.emit_terminal_with_archive_detail(
                    &job,
                    phase,
                    shown,
                    gateway_archive_detail.as_deref(),
                    gateway_diag.clone(),
                );
                let relayed = phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
                if phase == Phase::Done {
                    self.retire_superseded_queued_jobs(&job);
                }
            }
            crate::agent::job_loop::Verdict::Accept => {
                let shown = terminal_line(&job, &full, "已验收");
                self.emit_terminal_with_archive_detail(
                    &job,
                    phase,
                    shown.clone(),
                    gateway_archive_detail.as_deref(),
                    gateway_diag.clone(),
                );
                if job.task {
                    self.archive(&job, "accepted", "");
                    self.tell(&job, Phase::Accepted, &shown);
                }
                let relayed = phase == Phase::Done
                    && job.scope == Scope::Room
                    && self.relay_answer(&job, &full);
                if !relayed {
                    self.queue_review(&job, phase, &full);
                }
                self.ack_review(&job);
                if phase == Phase::Done {
                    self.retire_superseded_queued_jobs(&job);
                }
            }
            crate::agent::job_loop::Verdict::Blocked { reason } => {
                let duplicate = !job.review_of.is_empty()
                    && crate::dispatch_log::query(
                        &self.data,
                        &crate::dispatch_log::JobQuery {
                            id: Some(job.review_of.clone()),
                            limit: 1,
                        },
                    )
                    .iter()
                    .any(|row| row.phase == "blocked");
                if duplicate {
                    self.archive(&job, "blocked", &reason);
                    self.ack_review(&job);
                    self.promote(&runner);
                    return;
                }
                let linked = match self.followup_source(&job, &full) {
                    Ok(linked) => linked,
                    Err(message) => {
                        self.review_error(&job.asker, &message);
                        self.ack_review(&job);
                        self.promote(&runner);
                        return;
                    }
                };
                let job = &linked;
                let shown = room_line(
                    &full,
                    question
                        .as_ref()
                        .map_or(reason.as_str(), |q| q.prompt.as_str()),
                );
                self.emit_terminal(job, phase, shown);
                if let Some(mut question) = question {
                    let saved = (|| -> Result<(), String> {
                        let task_id = crate::dispatch_log::task::owner(&self.data, &job.id)
                            .ok_or("待决问题找不到原任务")?;
                        let mut record = crate::dispatch_log::task::load(&self.data, &task_id)
                            .ok_or("待决问题的原任务无法读取")?;
                        question.id = job.id.clone();
                        question.version = job.id.clone();
                        crate::dispatch_log::task::archive_confirmation(&mut record);
                        record.confirmation = Some(rumi_core::protocol::TaskConfirmation {
                            question,
                            answer: None,
                            step: 0,
                            withdrawn: false,
                        });
                        record.status = crate::dispatch_log::task::TaskStatus::Blocked;
                        crate::dispatch_log::task::bind_confirmation(&mut record);
                        crate::dispatch_log::task::save(&self.data, &record)
                            .map_err(|error| format!("待决问题保存失败：{error}"))
                    })();
                    if let Err(message) = saved {
                        self.review_error(&job.asker, &message);

                        self.promote(&runner);
                        return;
                    }
                }
                self.mark_blocked(job, &reason);
                if let Some(task_id) = crate::dispatch_log::task::owner(&self.data, &job.id) {
                    self.stop_chain_on_pending_gate(&task_id, &job.id);
                }
                // 评审自身卡住不再二次 queue_review，避免 review→blocked→review 闭环。
                if job.review_of.is_empty() {
                    self.queue_review(&job, Phase::Blocked, &full);
                }
                self.ack_review(&job);
            }
        }
        self.promote(&runner);
    }

    /// 同任务已有更新的执行项完成时，清理更早入队且仍在排队的旧 job，避免之后被再次拉起造成双答。
    fn retire_superseded_queued_jobs(&mut self, completed: &Job) {
        let owner = crate::dispatch_log::task::owner(&self.data, &completed.id);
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
                                || crate::dispatch_log::task::owner(&self.data, &other.id)
                                    .as_deref()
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

    fn enforce_completion_gate(
        &self,
        job: &Job,
        phase: Phase,
        full: &str,
        verdict: crate::agent::job_loop::Verdict,
    ) -> crate::agent::job_loop::Verdict {
        if phase != Phase::Done
            || !matches!(
                verdict,
                crate::agent::job_loop::Verdict::Pass | crate::agent::job_loop::Verdict::Accept
            )
            || !(job.task
                || job.managed
                || !job.parent.is_empty()
                || crate::agent::job_loop::is_task(full))
        {
            return verdict;
        }
        // 只信显式的 TaskKind::Planned：正文里出现路径或「改动」字样不算编码任务。
        // 文本猜测曾把只读核查卡按实施类打回（1a2357397bd-161、1a2355a9f6a-13）。
        let record = self.task_record_for_gate(job);
        let implementation = record
            .as_ref()
            .is_some_and(|rec| rec.kind == crate::dispatch_log::task::TaskKind::Planned);
        if implementation {
            // 折写过的卡把做完的步骤移进了 result，此时 steps 为空不等于没计划。
            let planned = record.as_ref().is_some_and(|rec| {
                !rec.steps.is_empty()
                    || crate::dispatch_log::task_fold::has_done_section(&rec.result)
            });
            if !planned {
                return crate::agent::job_loop::Verdict::Blocked {
                    reason: "代码实施类任务缺少 rumi_plan 步骤".into(),
                };
            }
            return verdict;
        }
        if crate::agent::job_loop::has_explicit_conclusion(full) {
            verdict
        } else {
            crate::agent::job_loop::Verdict::Blocked {
                reason: "分析类任务缺少明确结论".into(),
            }
        }
    }

    fn task_record_for_gate(&self, job: &Job) -> Option<crate::dispatch_log::task::TaskRecord> {
        for owner in [job.id.as_str(), job.parent.as_str()]
            .into_iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| crate::dispatch_log::task::owner(&self.data, id))
        {
            if let Some(record) = crate::dispatch_log::task::load(&self.data, &owner) {
                return Some(record);
            }
        }
        crate::dispatch_log::task::load(&self.data, &job.id)
    }

    fn followup_source(&self, job: &Job, full: &str) -> Result<Job, String> {
        let mut linked = job.clone();
        if job.foreground {
            let id = crate::agent::job_loop::task_id(full)?;
            if !id.is_empty() {
                if id == job.id {
                    linked.task = true;
                } else {
                    self.link_task(&mut linked, &id)?;
                }
                if let Some(owner) = crate::dispatch_log::task::owner(&self.data, &id) {
                    if let Some(record) = crate::dispatch_log::task::load(&self.data, &owner) {
                        linked.priority = record.priority;
                        linked.resources = record.resources;
                    }
                }
            }
        }
        Ok(linked)
    }

    pub(super) fn spawn_continue(
        &mut self,
        job: &Job,
        task: &str,
        full: &str,
        checkpoint: &crate::agent::job_loop::Checkpoint,
    ) {
        if self.is_progress_job(job) {
            return;
        }
        let source = job;
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        let job = &linked;
        let runner = pinned_runner(job);
        if self.runner_host(&runner).is_none()
            && !(rumi_core::protocol::is_device_agent_target(&runner)
                && self.resolve_runner(Some(&runner)).is_ok())
        {
            let reason = if self.assignee_missing(&runner) {
                crate::dispatch_log::task::MISSING_ASSIGNEE
            } else {
                "执行者不在，没法继续"
            };
            self.mark_blocked(job, reason);
            self.queue_review(job, Phase::Blocked, reason);
            self.ack_review(job);
            return;
        }
        let parent = if job.foreground && !job.parent.is_empty() {
            job.parent.clone()
        } else {
            job.id.clone()
        };
        // 同一源任务已有未完成续派时不再叠加（防双 continue），不挡兄弟链/评审真续派。
        if self.jobs.values().any(|active| {
            active.parent == source.id && matches!(active.life, Life::Queued | Life::Inflight)
        }) {
            self.mark_blocked(source, "同链已有未完成续派，不再叠加");
            self.ack_review(source);
            return;
        }
        let owner = crate::dispatch_log::task::owner(&self.data, &parent);
        let mut owner_record = owner
            .as_ref()
            .and_then(|id| crate::dispatch_log::task::load(&self.data, id));
        let technical_reason: Option<String> = None;
        if let (Some(id), Some(record)) = (owner.as_ref(), owner_record.as_ref()) {
            if record.deleted
                || record.status == crate::dispatch_log::task::TaskStatus::Cancelled
                || record.pause_req
            {
                let reason = if record.deleted {
                    "任务已删除，忽略自动续跑"
                } else if record.status == crate::dispatch_log::task::TaskStatus::Cancelled {
                    "任务已停止，忽略自动续跑"
                } else {
                    "任务已暂停，忽略自动续跑"
                };
                crate::dispatch_log::task::append_log(
                    &self.data,
                    id,
                    "continue_ignored",
                    None,
                    &source.id,
                    reason,
                );
                self.ack_review(source);
                return;
            }
        }
        // A pending decision is not an execution attempt; preserve it before counting retries.
        if let Some(id) = &owner {
            if let Some(question) = self.pending_task_question(id) {
                self.pending_gate_notice(source, id, &question);
                self.ack_review(source);
                return;
            }
        }
        if let (Some(id), Some(mut record), Some(reason)) = (
            owner.as_ref(),
            owner_record.clone(),
            technical_reason.clone(),
        ) {
            let reason = reason.trim().to_string();
            let repeated = record.technical_continue_error == reason;
            record.technical_continue_streak = if repeated {
                record.technical_continue_streak.saturating_add(1)
            } else {
                1
            };
            record.technical_continue_error = reason.clone();
            let streak = record.technical_continue_streak;
            record.updated_ms = now_ms();
            if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                self.review_error(&source.asker, &format!("技术错误计数保存失败：{error}"));
                self.ack_review(source);
                return;
            }
            crate::dispatch_log::task::append_log(
                &self.data,
                id,
                "continue_technical",
                None,
                &source.id,
                &format!("检测到第 {streak} 次技术错误：{reason}"),
            );
            if streak >= 2 {
                let blocked_reason = format!(
                    "停止自动续跑：{reason}；目标执行者 {runner} 需在原设备上执行（离线则等待，不改派）",
                    runner = shown_runner(source)
                );
                record.status = crate::dispatch_log::task::TaskStatus::Blocked;
                record.result = blocked_reason.clone();
                record.pending.clear();
                record.updated_ms = now_ms();
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("技术错误阻断保存失败：{error}"));
                    self.ack_review(source);
                    return;
                }
                self.mark_blocked(source, &blocked_reason);
                self.queue_review(source, Phase::Blocked, &blocked_reason);
                self.ack_review(source);
                return;
            }
            owner_record = Some(record);
        } else if let Some(mut record) = owner_record.take() {
            if record.technical_continue_streak != 0 || !record.technical_continue_error.is_empty()
            {
                record.technical_continue_streak = 0;
                record.technical_continue_error.clear();
                record.updated_ms = now_ms();
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("技术错误计数重置失败：{error}"));
                    self.ack_review(source);
                    return;
                }
            }
            owner_record = Some(record);
        }
        let empty_public = crate::agent::job_loop::public_text(full).trim().is_empty();
        let had_tool_event = owner_record
            .as_ref()
            .is_some_and(|record| record.events.iter().any(|step| step.job_id == source.id));
        if empty_public && !had_tool_event {
            if let (Some(id), Some(mut record)) = (owner.as_ref(), owner_record.take()) {
                record.empty_continue_streak = record.empty_continue_streak.saturating_add(1);
                let streak = record.empty_continue_streak;
                record.updated_ms = now_ms();
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("空返回计数保存失败：{error}"));
                    self.ack_review(source);
                    return;
                }
                crate::dispatch_log::task::append_log(
                    &self.data,
                    id,
                    "continue_empty",
                    None,
                    &source.id,
                    &format!("检测到第 {streak} 次空返回（无正文且无工具事件）"),
                );
                if streak >= 2 {
                    let reason = format!(
                        "执行端连续 {streak} 次空返回（无正文且无工具事件），已转 blocked，停止自动续跑"
                    );
                    record.status = crate::dispatch_log::task::TaskStatus::Blocked;
                    record.result = reason.clone();
                    record.updated_ms = now_ms();
                    if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                        self.review_error(&source.asker, &format!("空返回阻断保存失败：{error}"));
                        self.ack_review(source);
                        return;
                    }
                    self.mark_blocked(source, &reason);
                    if let Some(mut blocked) = crate::dispatch_log::task::load(&self.data, id) {
                        blocked.status = crate::dispatch_log::task::TaskStatus::Blocked;
                        blocked.result = reason.clone();
                        blocked.updated_ms = now_ms();
                        if let Err(error) = crate::dispatch_log::task::save(&self.data, &blocked) {
                            self.review_error(
                                &source.asker,
                                &format!("空返回阻断回写失败：{error}"),
                            );
                            self.ack_review(source);
                            return;
                        }
                    }
                    self.queue_review(source, Phase::Blocked, &reason);
                    self.ack_review(source);
                    return;
                }
                owner_record = Some(record);
            }
        } else if let Some(mut record) = owner_record.take() {
            if record.empty_continue_streak != 0 {
                record.empty_continue_streak = 0;
                record.updated_ms = now_ms();
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("空返回计数重置失败：{error}"));
                    self.ack_review(source);
                    return;
                }
            }
            owner_record = Some(record);
        }
        let mut goal = job.goal.clone();
        if let Some(id) = &owner {
            let record = owner_record
                .clone()
                .or_else(|| crate::dispatch_log::task::load(&self.data, id));
            // Only user context updates change requirements; execution steps stay in the prompt.
            if source.foreground
                || record
                    .as_ref()
                    .is_some_and(|record| source.goal != record.goal)
            {
                match crate::dispatch_log::task::merge_requirement(
                    &self.data,
                    id,
                    crate::dispatch_log::task::RequirementUpdate {
                        source: source.id.clone(),
                        text: source.goal.clone(),
                        acceptance: if source.foreground {
                            checkpoint.acceptance.clone()
                        } else {
                            String::new()
                        },
                    },
                ) {
                    Ok(record) => goal = record.goal,
                    Err(message) => {
                        self.send_person(&source.asker, &ServerMsg::Err { message });
                        return;
                    }
                }
            } else if let Some(record) = record {
                goal = record.goal;
            }
        }
        self.archive(
            source,
            if job.foreground && !job.parent.is_empty() {
                "accepted"
            } else {
                "continue"
            },
            "",
        );
        let mut flags = AskFlags::task(job.watch.clone());
        flags.edit = job.edit;
        flags.rumi = job.rumi;
        flags.relay_path = job.relay_path.clone();
        flags.parent = parent.clone();
        flags.submission_id = job.submission_id.clone();
        flags.task = job.task;
        flags.managed = job.managed;
        flags.review_of = job.review_of.clone();
        flags.goal = Some(goal);
        flags.priority = job.priority;
        flags.resources = job.resources.clone();
        flags.depends_on = job.depends_on.clone();
        let technical_backoff = technical_reason.is_some();
        if let Some(id) = owner {
            let has_active_chain = self.jobs.values().any(|active| {
                !active.foreground
                    && !active.chat
                    && crate::dispatch_log::task::owner(&self.data, &active.id).as_deref()
                        == Some(&id)
            });
            if has_active_chain {
                if source.foreground {
                    let cancelled = self.cancel_task_chain_for_followup(&id, &source.id);
                    crate::dispatch_log::task::append_log(
                        &self.data,
                        &id,
                        "followup_restart",
                        None,
                        &source.id,
                        &format!("追问触发 cancel+重发，已取消 {} 条在途任务", cancelled),
                    );
                } else {
                    let Some(mut record) = crate::dispatch_log::task::load(&self.data, &id) else {
                        self.review_error(&source.asker, "续派任务记录无法读取");
                        return;
                    };
                    record
                        .pending
                        .push(crate::dispatch_log::task::PendingContinuation {
                            parent: parent.clone(),
                            runner: runner.clone(),
                            text: String::new(),
                            ready_at_ms: 0,
                            watch: flags.watch,
                            relay_path: flags.relay_path,
                            edit: flags.edit,
                            rumi: flags.rumi,
                            review_of: flags.review_of,
                            submission_id: flags.submission_id,
                            to: job.to.clone(),
                        });
                    record.status = crate::dispatch_log::task::TaskStatus::Running;
                    if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                        self.review_error(&source.asker, &format!("续派待办保存失败：{error}"));
                    }
                    self.publish_tasks();
                    return;
                }
            }
            if technical_backoff {
                let Some(mut record) = crate::dispatch_log::task::load(&self.data, &id) else {
                    self.review_error(&source.asker, "续派任务记录无法读取");
                    return;
                };
                record
                    .pending
                    .push(crate::dispatch_log::task::PendingContinuation {
                        parent: parent.clone(),
                        runner: runner.clone(),
                        text: String::new(),
                        ready_at_ms: 0,
                        watch: flags.watch,
                        relay_path: flags.relay_path,
                        edit: flags.edit,
                        rumi: flags.rumi,
                        review_of: flags.review_of,
                        submission_id: flags.submission_id,
                        to: job.to.clone(),
                    });
                record.status = crate::dispatch_log::task::TaskStatus::Running;
                if let Err(error) = crate::dispatch_log::task::save(&self.data, &record) {
                    self.review_error(&source.asker, &format!("续派待办保存失败：{error}"));
                    return;
                }
                self.publish_tasks();
                return;
            }
        }
        self.assign(
            &runner,
            job.scope,
            &job.asker,
            job.to.clone(),
            task.to_string(),
            flags,
        );
    }

    /// 门禁打回只在卡上真有待确认问题时才停同链：没有待决只是这一条卡住，不该连坐。
    /// 早先是无条件取消，一次误判就把同链在途任务一起停掉了。
    fn stop_chain_on_pending_gate(&mut self, task_id: &str, requester_job: &str) {
        let confirmed = crate::dispatch_log::task::load(&self.data, task_id)
            .is_some_and(|record| record.confirmation.is_some());
        if !confirmed {
            return;
        }
        let cancelled = self.cancel_task_chain_for_followup(task_id, requester_job);
        if cancelled > 0 {
            crate::dispatch_log::task::append_log(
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
                || crate::dispatch_log::task::owner(&self.data, id).as_deref() != Some(task_id)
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
        let record = crate::dispatch_log::task::load(&self.data, task_id)?;
        crate::dispatch_log::control::pending_confirmation(&record).map(|c| c.question.clone())
    }

    fn pending_gate_notice(
        &mut self,
        job: &Job,
        task_id: &str,
        question: &rumi_core::protocol::TaskQuestion,
    ) {
        let reason = format!("{} 待确认", question.prompt);
        let key = format!("{}：{reason}", question.version);
        let seen = crate::dispatch_log::task::read_log(&self.data, task_id)
            .iter()
            .any(|line| {
                line["event"] == "confirmation_notice"
                    && line["job_id"] == question.id
                    && line["note"] == key
            });
        if !seen {
            crate::dispatch_log::task::append_log(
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

    pub(super) fn handoff(&mut self, job: &Job, to: &str, task: &str, full: &str) {
        let Some(target) = canon_agent(to) else {
            self.mark_blocked(job, "交接目标无效");
            self.queue_review(job, Phase::Blocked, "交接目标无效");
            return;
        };
        let sender = shown_runner(job);
        if target == RUMI && !job.rumi && job.scope == Scope::Room {
            self.archive(job, "handoff", task);
            self.queue_review(job, Phase::Handoff, full);
            return;
        }
        if target == sender || job.relay_path.iter().any(|name| name == &target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return;
        }
        if self.runner_host(&target).is_none() {
            let why = crate::agent::backends::offline_reason(&target);
            self.mark_blocked(job, &why);
            self.queue_review(job, Phase::Blocked, &why);
            return;
        }
        let linked = match self.followup_source(job, full) {
            Ok(linked) => linked,
            Err(message) => {
                self.send_person(&job.asker, &ServerMsg::Err { message });
                return;
            }
        };
        self.archive(job, "handoff", &format!("{target} {task}"));
        self.tell(job, Phase::Handoff, &format!("交给 {target}"));
        let mut path = job.relay_path.clone();
        path.push(sender.clone());
        self.note_tagged(
            &dispatch_notice(&sender, &format!("[{}] {task}", job.id)),
            rumi_core::protocol::TAG_DISPATCH,
            &job.id,
        );
        let mut flags = AskFlags::task(None);
        flags.relay_path = path;
        flags.parent = if job.foreground && !linked.parent.is_empty() {
            linked.parent.clone()
        } else {
            job.id.clone()
        };
        flags.task = linked.task;
        flags.managed = linked.managed;
        flags.goal = Some(linked.goal.clone());
        flags.priority = linked.priority;
        flags.resources = linked.resources.clone();
        let prompt = handoff_prompt(&job.id, &sender, &job.text, task);
        self.assign(&target, Scope::Room, &sender, None, prompt, flags);
    }

    pub(super) fn mark_blocked(&mut self, job: &Job, reason: &str) {
        let pending = crate::dispatch_log::task::owner(&self.data, &job.id).and_then(|id| {
            self.pending_task_question(&id)
                .map(|question| (id, question))
        });
        // 卡上已经折写过「已做」段时不吞掉交付摘要：原因前置，原摘要原样留在后面。
        let summary = crate::dispatch_log::task::owner(&self.data, &job.id)
            .and_then(|id| crate::dispatch_log::task::load(&self.data, &id))
            .map(|record| record.result)
            .filter(|result| crate::dispatch_log::task_fold::has_done_section(result));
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
            },
        );
    }

    pub(super) fn relay_answer(&mut self, job: &Job, text: &str) -> bool {
        let Some(address) = text.trim_start().strip_prefix('@') else {
            return false;
        };
        let mut names = self.agents();
        names.extend(["rumi".to_string(), "llm".to_string()]);
        names.sort_by_key(|name| std::cmp::Reverse(name.len()));
        names.dedup();
        let separator = |c: char| c.is_whitespace() || "，。！？、,.!?:：;；".contains(c);
        let Some((target, body)) = names.iter().find_map(|name| {
            let rest = address.strip_prefix(name.as_str())?;
            if !rest.is_empty() && !rest.starts_with(separator) {
                return None;
            }
            let target = if rumi_core::protocol::is_rumi(name) {
                RUMI
            } else {
                name
            };
            Some((target.to_string(), rest.trim_start_matches(separator)))
        }) else {
            return false;
        };
        let sender = shown_runner(job);
        if body.is_empty() {
            return false;
        }
        if target == sender {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if target == RUMI && !job.rumi && job.task {
            self.queue_review(job, Phase::Done, text);
            return true;
        }
        if job.relay_path.contains(&target) {
            self.record_guard(job, "同一链路不重复调用 agent");
            return true;
        }
        if self.runner_host(&target).is_none() {
            self.note(&format!(
                "{sender} → {target} 未派发：{}",
                crate::agent::backends::offline_reason(&target)
            ));
            return false;
        }
        let mut relay_path = job.relay_path.clone();
        relay_path.push(sender.clone());
        let mut flags = AskFlags::task(None);
        flags.relay_path = relay_path;
        flags.parent = job.id.clone();
        flags.task = job.task;
        flags.managed = job.managed;
        self.note_tagged(
            &dispatch_notice(&sender, body),
            rumi_core::protocol::TAG_DISPATCH,
            &job.id,
        );
        self.assign(&target, Scope::Room, &sender, None, body.to_string(), flags)
            .is_some()
    }

    /// `lane`：终态的调用方带上 job 离开 jobs 表之前的 lane 判定，别指望这里再查一次表。
    /// `turn`：本轮统计，只在交互 lane 带上，落进 hist.json 供 scripts/session-stats.py 统计。
    pub(super) fn publish(
        &mut self,
        msg: &ServerMsg,
        watch: Option<&str>,
        lane: Option<bool>,
        turn: Option<rumi_core::protocol::TurnStats>,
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
        } = msg
        else {
            return;
        };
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
        };
        // 后台 lane 的输不写聊天历史（hist.json 零新增）：定时、任务执行、agent 派发
        // 各自走任务线/日志，只在任务页与关注该 job 的会话里展示。
        let hidden = self.report_hidden(job_id, lane);
        if !hidden {
            if *scope == Scope::Room {
                self.push_room(hist);
            } else if let Some(other) = to.as_deref().or(Some(asker.as_str())) {
                self.push_dm(asker, other, hist);
            }
        }
        self.relay_prog(msg, watch);
    }

    /// 这条回报要不要挡在聊天历史之外。job 还在表里就按来源判；已经落幕的 job 由调用方
    /// 带上离开表前的判定（`lane`，见 `hidden_report`）；两者都缺席时按 `dispatch_log`
    /// 归属兜底——卡上那几类一律算后台，免得「已停止」这类回报漏进房间。
    fn report_hidden(&self, job_id: &str, lane: Option<bool>) -> bool {
        if let Some(hidden) = lane {
            return hidden;
        }
        if let Some(job) = self.jobs.get(job_id) {
            return hidden_report(job);
        }
        matches!(
            crate::dispatch_log::find(&self.data, job_id),
            crate::dispatch_log::Found::One(row)
                if row.kind == "review"
                    || (row.kind == "managed_task"
                        && row
                            .submission_id
                            .starts_with(crate::dispatch_log::task::CRON_SUBMISSION))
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
            crate::dispatch_log::task::owner(&self.data, &job.id).unwrap_or_else(|| job.id.clone());
        let reason = crate::agent::llm::one_line(job.status.trim());
        let reason = if reason.is_empty() {
            "执行者没给失败原因".to_string()
        } else {
            crate::hub::util::clip_chars(&reason, REPORT_REASON_CHARS)
        };
        format!("{head}：{card}｜{reason}")
    }
}

/// 转交给下一棒的完整 prompt：交接说明 + 来源引用 + 原任务全文。不截断。
pub(super) fn handoff_prompt(
    source_id: &str,
    sender: &str,
    source_text: &str,
    task: &str,
) -> String {
    let _ = (source_id, sender, source_text);
    task.trim().to_string()
}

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

#[cfg(test)]
mod progress_query_tests {
    use super::*;

    #[test]
    fn task_pool_publication_recovers_after_runtime_shutdown() {
        let data = crate::test_util::scratch();
        let out = Outbox::new();
        let snapshot = |queued| TaskPublication {
            data: data.clone(),
            person: "fiction-observer".into(),
            out: out.clone(),
            jobs: HashMap::new(),
            active: HashMap::new(),
            pool: rumi_core::protocol::TaskPool {
                slots: vec![None; 3],
                devices: Vec::new(),
                queued,
                turns: Vec::new(),
            },
        };
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        runtime().block_on(async {
            queue_task_publication(snapshot(1));
        });
        runtime().block_on(async {
            queue_task_publication(snapshot(2));
            let frame = tokio::time::timeout(std::time::Duration::from_secs(1), out.next_frame())
                .await
                .expect("cancelled publisher left the task pool waiting forever")
                .unwrap();
            assert!(matches!(
                serde_json::from_slice::<ServerMsg>(&frame[4..]).unwrap(),
                ServerMsg::Tasks { pool: Some(pool), .. } if pool.queued == 2
            ));
        });
        std::fs::remove_dir_all(data).unwrap();
    }

    async fn hub() -> Hub {
        start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap()
    }

    fn task(inner: &mut Inner) -> String {
        inner
            .clients
            .insert("fiction-executor".into(), Outbox::new());
        inner
            .clients
            .insert("fiction-dialogue".into(), Outbox::new());
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        let id = inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "整理星砂档案".into(),
                flags,
            )
            .unwrap();
        let mut record = crate::dispatch_log::task::load(&inner.data, &id).unwrap();
        record.title = "merge-fiction-1".into();
        crate::dispatch_log::task::save(&inner.data, &record).unwrap();
        id
    }

    #[tokio::test]
    async fn owner_identity_accepts_local_login_user_alias() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.editor = Some("fiction-owner".into());
            assert!(inner.is_workspace_owner_identity_with("fiction-login", "fiction-login"));
            assert!(inner.is_workspace_owner_identity_with("Fiction-Login", " fiction-login "));
            assert!(!inner.is_workspace_owner_identity_with("fiction-stranger", "fiction-login"));
            assert!(!inner.is_workspace_owner_identity_with("fiction-login", ""));
            // 真实环境里本机登录用户就是工作区主人本人，rumi 因此可代主人操作。
            let user = crate::hub::scheduler::local_os_user();
            if !user.is_empty() {
                assert!(inner.is_workspace_owner_identity(&user));
                assert!(inner.acts_for_owner("rumi", &user));
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 房间来新消息时不再插进在跑的那一轮：那一轮被快照成卡让位，新消息自己起一轮。
    #[tokio::test]
    async fn chat_message_yields_the_running_turn_instead_of_queueing_behind_it() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mut flags = AskFlags::task(None);
            flags.task = false;
            flags.managed = false;
            flags.chat = true;
            let running = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "先看甲类".into(),
                    flags,
                )
                .unwrap();
            inner.jobs.get_mut(&running).unwrap().life = Life::Inflight;
            {
                let job = inner.jobs.get(&running).unwrap();
                assert!(job.chat, "chat flag");
                assert_eq!(job.runner, RUMI);
                assert_eq!(job.scope, Scope::Room);
                assert!(job.to.is_none());
            }
            let assigned = inner
                .start_independent(
                    "fiction-owner",
                    "fiction-owner",
                    "改成只看乙类".into(),
                    RUMI.into(),
                    None,
                    true,
                    0,
                    Vec::new(),
                    Vec::new(),
                    None,
                )
                .unwrap();
            let (task_id, job_id) = assigned.expect("新消息要自己起一轮");
            assert_ne!(job_id, running, "新消息不再排在那条老 job 后面");
            assert!(
                !inner.followups.contains_key(&running),
                "让位之后不弹回「插进那一轮」的旧路径"
            );
            let card = inner
                .yield_cards
                .get(&running)
                .cloned()
                .expect("让位要留一张交接卡");
            assert_eq!(task_id, job_id, "新起的一轮不该并进别人的卡");
            let record = crate::dispatch_log::task::load(&data, &card).unwrap();
            assert_eq!(
                record.status,
                crate::dispatch_log::task::TaskStatus::Queued,
                "交接卡直接开跑"
            );
            assert!(record.goal.contains("先看甲类"), "{}", record.goal);
            assert!(record.goal.contains("改成只看乙类"), "{}", record.goal);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn cancel_job_signals_local_runner_cancel_channel() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = task(&mut inner);
            let (cancel_tx, cancel_rx) = watch::channel(false);
            inner.local_job_cancels.insert(id.clone(), cancel_tx);
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.life = Life::Inflight;
                job.host = HUB_CHAT_HOST.into();
            }
            inner.cancel_job("fiction-owner", &id).unwrap();
            assert!(*cancel_rx.borrow());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn gateway_diag_is_written_to_hub_job_log() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = task(&mut inner);
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.life = Life::Inflight;
                job.host = "fiction-executor".into();
                job.chat = true;
                job.task = false;
                job.managed = false;
            }
            inner.finish_inflight(
                "fiction-executor",
                &id,
                Phase::Error,
                "LLM 网关返回 HTTP 403（设备 fictional-studio）：Your IP address is not allowed"
                    .into(),
                Some(rumi_core::protocol::GatewayDiag {
                    device: "fictional-studio".into(),
                    role: "runner".into(),
                    status: Some(403),
                    reason: "Your IP address is not allowed".into(),
                    public_ip: "203.0.113.10".into(),
                    request_id: "fictional-req-403".into(),
                }),
            );
        }
        hub.shutdown().await;
        let jobs = std::fs::read_to_string(data.join("log/jobs")).unwrap();
        assert!(jobs.contains("设备: fictional-studio"), "{jobs}");
        assert!(jobs.contains("状态码: 403"), "{jobs}");
        assert!(jobs.contains("Your IP address is not allowed"), "{jobs}");
        assert!(jobs.contains("公网出口: 203.0.113.10"), "{jobs}");
        assert!(jobs.contains("请求编号: fictional-req-403"), "{jobs}");
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn progress_query_resolves_existing_references_without_resuming_blocked_tasks() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = task(&mut inner);
            let job = inner.jobs.remove(&root).unwrap();
            inner.archive(&job, "blocked", "等待星砂材料");
            for text in [
                format!("{root} 怎么样了"),
                "merge-fiction-1 怎么样了".into(),
                "「整理星砂档案」的进度？".into(),
            ] {
                assert!(inner.is_progress_query("fiction-owner", Scope::Room, &text));
                let mut flags = AskFlags::task(None);
                assert_eq!(
                    inner.resume_context(
                        "fiction-owner",
                        "fiction-executor",
                        text.clone(),
                        &mut flags
                    ),
                    text
                );
                assert!(!flags.task && !flags.managed && flags.parent.is_empty());
            }
            for text in [
                "unknown-fiction-2 怎么样了",
                "merge-fiction-1 怎么样了，继续修复",
                "继续 merge-fiction-1",
                "修复：merge-fiction-1 怎么样了",
            ] {
                assert!(
                    !inner.is_progress_query("fiction-owner", Scope::Room, text),
                    "{text}"
                );
            }
            let mut flags = AskFlags::task(None);
            let update = format!("{root} 材料补齐，继续执行");
            let resumed =
                inner.resume_context("fiction-owner", "fiction-executor", update, &mut flags);
            assert!(flags.task && flags.managed);
            assert_eq!(flags.parent, root);
            assert!(resumed.contains("优先重评这项未完成任务"));
            let mut record = crate::dispatch_log::task::load(&data, &root).unwrap();
            record.scope = "dm".into();
            crate::dispatch_log::task::save(&data, &record).unwrap();
            assert!(inner.is_progress_query(
                "fiction-owner",
                Scope::Dm,
                "merge-fiction-1 怎么样了"
            ));
            assert!(!inner.is_progress_query(
                "fiction-stranger",
                Scope::Dm,
                "merge-fiction-1 怎么样了"
            ));
            assert!(!inner.is_progress_query(
                "fiction-owner",
                Scope::Room,
                "merge-fiction-1 怎么样了"
            ));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    fn chat_job(inner: &mut Inner) -> String {
        inner
            .clients
            .insert("fiction-executor".into(), Outbox::new());
        let mut flags = AskFlags::task(None);
        flags.chat = true;
        let id = inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "查一下星砂档案".into(),
                flags,
            )
            .unwrap();
        if let Some(job) = inner.jobs.get_mut(&id) {
            job.life = Life::Inflight;
            job.host = HUB_CHAT_HOST.into();
        }
        id
    }

    fn promote_items() -> Vec<rumi_core::protocol::Todo> {
        vec![rumi_core::protocol::Todo {
            id: "s1".into(),
            title: "读星砂档案".into(),
            status: rumi_core::protocol::TodoStatus::InProgress,
            ..Default::default()
        }]
    }

    #[tokio::test]
    async fn promote_task_turns_chat_into_persistent_task() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = chat_job(&mut inner);
            assert!(crate::dispatch_log::task::owner(&data, &id).is_none());
            inner.on_client(
                HUB_CHAT_HOST,
                ClientMsg::PromoteTask {
                    job_id: id.clone(),
                    items: promote_items(),
                    meta: None,
                },
            );
            let job = inner.jobs.get(&id).expect("job must survive promotion");
            assert!(!job.chat, "转换后不再按聊天计");
            assert!(job.task, "转换后按任务计");
            let rec = crate::dispatch_log::task::load(&data, &id).expect("task record");
            assert!(
                rec.steps
                    .iter()
                    .any(|step| step.title.contains("读星砂档案")),
                "计划步骤必须进入任务卡"
            );
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn repeated_promote_task_is_idempotent() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = chat_job(&mut inner);
            for _ in 0..2 {
                inner.on_client(
                    HUB_CHAT_HOST,
                    ClientMsg::PromoteTask {
                        job_id: id.clone(),
                        items: promote_items(),
                        meta: None,
                    },
                );
            }
            let job = inner.jobs.get(&id).expect("job must survive promotion");
            assert!(!job.chat && job.task);
            let steps = crate::dispatch_log::task::load(&data, &id)
                .expect("task record")
                .steps
                .len();
            assert_eq!(steps, 1, "重复转换不该重复建步骤");
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn promote_task_rejects_empty_plan() {
        let hub = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let id = chat_job(&mut inner);
            inner.on_client(
                HUB_CHAT_HOST,
                ClientMsg::PromoteTask {
                    job_id: id.clone(),
                    items: Vec::new(),
                    meta: None,
                },
            );
            let job = inner.jobs.get(&id).expect("job must survive rejection");
            assert!(job.chat && !job.task, "空计划不该被转换");
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn rejected_plan_leaves_record_on_task_log() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = task(&mut inner);
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.life = Life::Queued;
            }
            inner.on_client(
                "fiction-executor",
                ClientMsg::Plan {
                    job_id: id.clone(),
                    items: promote_items(),
                    meta: None,
                    meta_only: false,
                },
            );
            let lines = crate::dispatch_log::task::read_log(&data, &id);
            assert!(
                lines.iter().any(|line| line["event"] == "plan_rejected"
                    && line["note"]
                        .as_str()
                        .is_some_and(|note| note.contains("任务不在执行中"))),
                "rejected plan must leave a log line, got {lines:?}"
            );
        }
        hub.shutdown().await;
    }

    #[tokio::test]
    async fn local_chat_task_event_is_forwarded_to_task_timeline() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = task(&mut inner);
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.life = Life::Inflight;
                job.host = HUB_CHAT_HOST.into();
            }
            inner.on_local_job_event(LocalJobEvent::TaskEvent {
                job_id: id.clone(),
                action: "调用".into(),
                target: "fictional-tool".into(),
                result: "完成（12ms）".into(),
            });
            let rec = crate::dispatch_log::task::load(&data, &id).expect("task record must exist");
            assert!(
                rec.events
                    .iter()
                    .any(|step| step.title == "调用 fictional-tool"
                        && step.summary == "完成（12ms）"),
                "tool event not recorded into task timeline"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn assign_rejects_unknown_name() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mut flags = AskFlags::task(None);
            flags.chat = true;
            let id = inner.assign(
                "fiction-ghost",
                Scope::Room,
                "fiction-owner",
                None,
                "帮我整理".into(),
                flags,
            );
            assert!(id.is_none(), "unknown name must not enqueue");
            assert!(inner.jobs.values().all(|job| job.runner != "fiction-ghost"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn start_independent_rejects_unknown_name_with_reason() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner
                .clients
                .insert("fiction-dialogue".into(), Outbox::new());
            let created = inner.start_independent(
                "fiction-dialogue",
                "fiction-owner",
                "帮我整理".into(),
                "fiction-ghost".into(),
                None,
                false,
                0,
                Vec::new(),
                Vec::new(),
                None,
            );
            let error = created.expect_err("unknown name must be rejected");
            assert!(error.contains("fiction-ghost"), "{error}");
            assert!(error.contains("已配置的 bot"), "{error}");
            assert!(inner.jobs.values().all(|job| job.runner != "fiction-ghost"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn start_independent_allows_cross_device_create_while_local_background_job_inflight() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mac_host = "/mac/mac-studio/s1";
            let smc_host = "/smc/SMC20502/s1";
            inner.clients.insert(mac_host.into(), Outbox::new());
            inner.clients.insert(smc_host.into(), Outbox::new());
            inner.seats.insert(
                mac_host.into(),
                Seat {
                    person: "mac".into(),
                    device: "mac-studio".into(),
                    kind: ClientKind::Desktop,
                    sha: String::new(),
                    update_state: String::new(),
                    update_error: String::new(),
                    deployment: None,
                    agent: true,
                    editor: true,
                    gen: 1,
                    session: "s1".into(),
                },
            );
            inner.seats.insert(
                smc_host.into(),
                Seat {
                    person: "smc".into(),
                    device: "SMC20502".into(),
                    kind: ClientKind::Desktop,
                    sha: String::new(),
                    update_state: String::new(),
                    update_error: String::new(),
                    deployment: None,
                    agent: true,
                    editor: true,
                    gen: 1,
                    session: "s1".into(),
                },
            );
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            let bg_id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "brief",
                    None,
                    "后台维护任务".into(),
                    flags,
                )
                .expect("background job should enqueue");
            {
                let job = inner.jobs.get_mut(&bg_id).unwrap();
                job.life = Life::Inflight;
                job.host = mac_host.into();
            }

            let created = inner.start_independent(
                mac_host,
                "brief",
                "只读查询 Buffet 进展".into(),
                "smc/SMC20502/rumi".into(),
                None,
                false,
                0,
                Vec::new(),
                Vec::new(),
                None,
            );
            let (new_id, _submission_id) = created
                .expect("cross-device create must not be blocked by local inflight job")
                .expect("new task id should be returned");
            assert_eq!(inner.jobs[&new_id].runner, "smc/SMC20502/rumi");
            assert_ne!(new_id, bg_id);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn start_independent_allows_local_create_while_background_job_inflight() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mac_host = "/mac/mac-studio/s1";
            inner.clients.insert(mac_host.into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.managed = true;
            let bg_id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "brief",
                    None,
                    "后台维护任务".into(),
                    flags,
                )
                .expect("background job should enqueue");
            {
                let job = inner.jobs.get_mut(&bg_id).unwrap();
                job.life = Life::Inflight;
                job.host = mac_host.into();
            }

            let created = inner.start_independent(
                mac_host,
                "brief",
                "新建独立本地任务".into(),
                "rumi".into(),
                None,
                false,
                0,
                Vec::new(),
                Vec::new(),
                None,
            );
            let (new_id, _submission_id) = created
                .expect("local independent create must not be blocked by inflight background job")
                .expect("new task id should be returned");
            assert_eq!(inner.jobs[&new_id].runner, "rumi");
            assert_ne!(new_id, bg_id);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn configured_bot_waiting_reason_no_execution_definition_text() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let dir = data.join("log").join("bot");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("bots.json"), r#"[{"bot":"chef"}]"#).unwrap();
            let mut flags = AskFlags::task(None);
            flags.chat = true;
            let id = inner
                .assign(
                    "chef",
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "整理菜谱".into(),
                    flags,
                )
                .expect("configured bot should enqueue");
            let job = inner.jobs.get(&id).expect("queued job");
            if let Some(reason) = inner.waiting_reason(job) {
                assert!(reason.contains("bot 已可用"), "{reason}");
                assert!(!reason.contains("执行定义"), "{reason}");
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn start_rejects_queued_chat_job_instead_of_spawning_duplicate() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            // 要看的是「已排队的对话不能被 Start 复制一份」，对话槽位钉回 1 才有排队。
            std::fs::write(data.join(crate::limits::CONFIG_FILE), r#"{"session":1}"#).unwrap();
            let mut first_flags = AskFlags::task(None);
            first_flags.task = false;
            first_flags.managed = false;
            first_flags.chat = true;
            let first = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "先处理前序对话".into(),
                    first_flags,
                )
                .expect("first chat job should enqueue");
            inner.jobs.get_mut(&first).unwrap().life = Life::Inflight;

            let mut queued_flags = AskFlags::task(None);
            queued_flags.task = false;
            queued_flags.managed = false;
            queued_flags.chat = true;
            let queued = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "目前有哪些设备".into(),
                    queued_flags,
                )
                .expect("second chat job should enqueue");
            assert!(inner.jobs[&queued].life == Life::Queued);
            assert_eq!(
                inner.task_job(&queued).unwrap().as_deref(),
                Some(queued.as_str())
            );

            let err = inner
                .control_task(
                    "fiction-owner",
                    &queued,
                    rumi_core::protocol::TaskAction::Start,
                    None,
                )
                .expect_err("queued chat job must not spawn a duplicate job on Start");
            assert!(err.contains("已经在执行或排队"), "{err}");
            assert_eq!(
                inner.jobs.len(),
                2,
                "must not spawn a second job for the same task"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 软删卡也要能收口：stop 找得到、置终态并回终态，不再报「任务不存在或不可见」。
    #[tokio::test]
    async fn stop_reaches_soft_deleted_card_and_returns_terminal_status() {
        use crate::dispatch_log::task::{self, TaskRecord, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let mut rec = TaskRecord {
                id: "fiction-deleted-card".into(),
                title: "软删卡收口".into(),
                deleted: true,
                ..Default::default()
            };
            rec.status = TaskStatus::Paused;
            task::save(&data, &rec).unwrap();
            let status = inner
                .control_task(
                    "fiction-owner",
                    "fiction-deleted-card",
                    rumi_core::protocol::TaskAction::Stop,
                    None,
                )
                .expect("软删卡该能 stop，不再报不可见");
            assert_eq!(status, "cancelled", "stop 要回终态");
            let stopped = task::load(&data, "fiction-deleted-card").unwrap();
            assert_eq!(stopped.status, TaskStatus::Cancelled, "落盘也是终态");
            assert!(stopped.deleted, "软删标记不因 stop 丢掉");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// stop 收结案文本：传了就落进 result，不传就保持原结果（11 张暂停卡收口靠这个）。
    #[tokio::test]
    async fn stop_writes_closing_note_only_when_given() {
        use crate::dispatch_log::task::{self, TaskRecord, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            // 没有 job 行的一批卡（软删/已归档）只靠记录投影才找得到，这里沿用这条路。
            for (id, result) in [
                ("fiction-stop-note", "旧结果"),
                ("fiction-stop-plain", "旧结果"),
            ] {
                let mut rec = TaskRecord {
                    id: id.into(),
                    title: id.into(),
                    deleted: true,
                    ..Default::default()
                };
                rec.status = TaskStatus::Paused;
                rec.result = result.into();
                task::save(&data, &rec).unwrap();
            }
            inner
                .control_task(
                    "fiction-owner",
                    "fiction-stop-note",
                    rumi_core::protocol::TaskAction::Stop,
                    Some("改由新卡承接，本卡收口"),
                )
                .expect("带结案理由的 stop 该成功");
            let noted = task::load(&data, "fiction-stop-note").unwrap();
            assert_eq!(noted.status, TaskStatus::Cancelled);
            assert_eq!(
                noted.result, "改由新卡承接，本卡收口",
                "结案理由要落进 result"
            );

            inner
                .control_task(
                    "fiction-owner",
                    "fiction-stop-plain",
                    rumi_core::protocol::TaskAction::Stop,
                    None,
                )
                .expect("不带理由的 stop 该照旧成功");
            let plain = task::load(&data, "fiction-stop-plain").unwrap();
            assert_eq!(plain.status, TaskStatus::Cancelled);
            assert_eq!(plain.result, "旧结果", "不传 text 不改原结果");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn settle_retires_superseded_queued_job_on_same_task() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            // 要靠排队才能看出「被新消息顶掉」，对话槽位钉回 1。
            std::fs::write(data.join(crate::limits::CONFIG_FILE), r#"{"session":1}"#).unwrap();
            let mut blocker_flags = AskFlags::task(None);
            blocker_flags.task = false;
            blocker_flags.managed = false;
            blocker_flags.chat = true;
            let blocker = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "前序对话仍在执行".into(),
                    blocker_flags,
                )
                .expect("blocker chat job should enqueue");
            inner.jobs.get_mut(&blocker).unwrap().life = Life::Inflight;

            let mut old_flags = AskFlags::task(None);
            old_flags.task = false;
            old_flags.managed = false;
            old_flags.chat = true;
            let old_id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "目前有哪些设备".into(),
                    old_flags,
                )
                .expect("old chat job should enqueue");
            assert!(inner.jobs[&old_id].life == Life::Queued);

            let mut new_flags = AskFlags::task(None);
            new_flags.task = true;
            new_flags.managed = true;
            new_flags.parent = old_id.clone();
            let new_id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "目前有哪些设备".into(),
                    new_flags,
                )
                .expect("newer job should enqueue");
            assert!(inner.jobs[&old_id].life == Life::Queued);
            {
                let job = inner.jobs.get_mut(&new_id).unwrap();
                job.life = Life::Inflight;
                job.host = "fiction-executor".into();
            }

            inner.finish_inflight(
                "fiction-executor",
                &new_id,
                Phase::Done,
                "结论：当前共 2 台设备，均在线。".into(),
                None,
            );

            assert!(
                !inner.jobs.contains_key(&old_id),
                "superseded queued job must be retired after newer job finishes"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn local_chat_event_maps_tool_event_to_task_event() {
        let mapped = local_chat_event(
            "fiction-job",
            crate::agent::llm::Ev::ToolEvent {
                action: "调用".into(),
                target: "fiction-target".into(),
                result: "完成（11ms）".into(),
            },
        );
        assert!(matches!(
            mapped,
            Some(LocalJobEvent::TaskEvent {
                job_id,
                action,
                target,
                result
            }) if job_id == "fiction-job"
                && action == "调用"
                && target == "fiction-target"
                && result == "完成（11ms）"
        ));
    }
}

#[cfg(test)]
mod failure_reason_tests {
    use super::*;

    #[test]
    fn failure_reason_keeps_the_concrete_error_line() {
        let reason = failure_reason("Rig loop 返回空回复\n多余细节", "执行任务失败");
        assert_eq!(reason, "Rig loop 返回空回复");
    }

    #[test]
    fn failure_reason_falls_back_when_text_is_blank() {
        assert_eq!(failure_reason("   \n\n", "执行任务失败"), "执行任务失败");
    }
}

#[cfg(test)]
mod lane_reclaim_tests {
    use super::*;

    async fn hub() -> Hub {
        start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap()
    }

    fn executor(inner: &mut Inner) {
        inner
            .clients
            .insert("fiction-executor".into(), Outbox::new());
    }

    fn chat_job(inner: &mut Inner) -> String {
        let mut flags = AskFlags::task(None);
        flags.chat = true;
        inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "查一下星砂档案".into(),
                flags,
            )
            .unwrap()
    }

    fn task_job(inner: &mut Inner) -> String {
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "整理星砂档案".into(),
                flags,
            )
            .unwrap()
    }

    /// 把 job 摆成「在跑且最后一次动静在 `ago_ms` 之前」。
    fn inflight_since(inner: &mut Inner, job_id: &str, ago_ms: u64) {
        let now = now_ms();
        let job = inner.jobs.get_mut(job_id).unwrap();
        job.life = Life::Inflight;
        job.accepted_ms = now.saturating_sub(ago_ms);
        job.heartbeat_ms = 0;
    }

    /// 租约过期的时间点。进度行按真实时钟写入，所以只能把 `now` 往前推，
    /// 不能靠改 job 字段伪造——判死看的是「最后一次动静」与 `now` 的差。
    fn past_lease() -> u64 {
        now_ms() + RUNNER_HEARTBEAT_LEASE_MS * 3
    }

    fn chat_message(inner: &mut Inner, text: &str) -> String {
        let mut flags = AskFlags::task(None);
        flags.task = false;
        flags.managed = false;
        flags.chat = true;
        inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                text.into(),
                flags,
            )
            .unwrap()
    }

    /// 让位卡自带的目标、落点、下一步与「不要重跑」都要能被任务线单独读懂。
    #[tokio::test]
    async fn new_message_snapshots_the_running_turn_into_a_queued_card() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let chat = chat_message(&mut inner, "把 lane 让位做完");
            inflight_since(&mut inner, &chat, 1_000);
            task::record_tool_event(
                &data,
                &chat,
                "edit",
                "src/hub/jobs.rs",
                "完成",
                "fiction-executor",
            )
            .unwrap();
            task::record_tool_event(&data, &chat, "push", "35b0d56", "完成", "fiction-executor")
                .unwrap();
            let before = task::list(&data).len();
            let card = inner
                .yield_chat_lane(&chat, "fiction-owner", "先换个话题")
                .expect("有在跑的对话就该让位");
            let record = task::load(&data, &card).unwrap();
            assert_eq!(
                task::list(&data).len(),
                before + 1,
                "一次让位只建一张卡：{}",
                record.title
            );
            assert_eq!(record.status, TaskStatus::Queued);
            assert!(!record.steps.is_empty(), "交接卡要有步骤");
            assert!(!record.acceptance.is_empty(), "交接卡要有验收");
            assert!(record.goal.contains("src/hub/jobs.rs"), "{}", record.goal);
            assert!(record.goal.contains("35b0d56"), "{}", record.goal);
            assert!(
                record.goal.contains("不要重跑已完成部分"),
                "{}",
                record.goal
            );
            assert!(record.goal.contains("先换个话题"), "{}", record.goal);
            assert_eq!(
                crate::agent::followup::write_lock(&chat).as_deref(),
                Some(card.as_str()),
                "写入权要转给交接卡，两个 job 不能改同一个 checkout"
            );
            crate::agent::followup::clear(&chat);
            assert!(
                inner
                    .room
                    .iter()
                    .any(|line| matches!(line, Hist::Sys { text, .. } if text.contains(&card))),
                "房间要立刻回一行「上一件事已转任务 X」"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 让位后老 job 收口，新消息不该再被「等待对话任务」挡住。
    #[tokio::test]
    async fn new_message_is_scheduled_once_the_old_turn_yields() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let chat = chat_message(&mut inner, "把 lane 让位做完");
            inflight_since(&mut inner, &chat, 1_000);
            let card = inner
                .yield_chat_lane(&chat, "fiction-owner", "先换个话题")
                .expect("有在跑的对话就该让位");
            crate::agent::followup::clear(&chat);
            // 工具边界到了，老 job 收口退出。
            inner.jobs.remove(&chat);
            let next = chat_message(&mut inner, "先换个话题");
            let reason = inner
                .jobs
                .get(&next)
                .and_then(|job| inner.waiting_reason(job))
                .unwrap_or_default();
            assert!(
                !reason.contains("等待对话任务"),
                "新消息还排在那张让位卡后面：{reason}"
            );
            assert!(card.starts_with(|ch: char| ch.is_ascii_hexdigit()));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    const PENDING_QUESTION: &str =
        "两个做法，你选哪个？\nA. 现在就把待答记录做成落盘文件\nB. 先只做解析，落盘以后再补";

    /// 一轮对话以选项式提问收尾：落一条待答记录（走真实解析，不手搓记录）。
    fn ask_with_options(inner: &mut Inner) -> String {
        let asked = chat_message(inner, "要不要做待答记录");
        let job = inner.jobs.get(&asked).unwrap().clone();
        inner.remember_pending_question(&job, PENDING_QUESTION);
        asked
    }

    /// 用户下一条消息（对话线）。
    fn say(inner: &mut Inner, text: &str) -> Option<String> {
        let mut flags = AskFlags::task(None);
        flags.chat = true;
        inner.assign(
            "fiction-executor",
            Scope::Room,
            "fiction-owner",
            None,
            text.into(),
            flags,
        )
    }

    /// 有命中待答记录：单字回复建 1 张停在 planned 的卡，不占对话 lane。
    #[tokio::test]
    async fn short_reply_to_a_pending_question_becomes_a_planned_card() {
        use crate::dispatch_log::task::{self, TaskStatus};
        use crate::hub::pending_question::{self, PendingStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            ask_with_options(&mut inner);
            let pending = pending_question::load(&data);
            assert_eq!(pending.len(), 1, "提问时就该落一条待答记录");
            assert_eq!(pending[0].status, PendingStatus::Pending);
            assert_eq!(pending[0].prompt, "两个做法，你选哪个？");
            assert_eq!(pending[0].options.len(), 2);
            assert!(!pending[0].version.is_empty(), "记录要有版本");
            let before = task::list(&data).len();
            let jobs_before = inner.jobs.len();
            let card = say(&mut inner, "B").expect("命中待答记录就该建卡");
            let record = task::load(&data, &card).expect("卡要落盘");
            assert_eq!(task::list(&data).len(), before + 1, "只该建 1 张卡");
            assert_eq!(record.status, TaskStatus::Planned, "停在待开始，不排队");
            assert_eq!(inner.jobs.len(), jobs_before, "短回复不占对话 lane");
            assert!(record.goal.contains("你选哪个"), "{}", record.goal);
            assert!(
                record.goal.contains("A. 现在就把待答记录做成落盘文件"),
                "{}",
                record.goal
            );
            assert!(
                record
                    .goal
                    .contains("被选答案：B（先只做解析，落盘以后再补）"),
                "{}",
                record.goal
            );
            assert!(!record.steps.is_empty(), "卡要有步骤");
            assert!(!record.acceptance.is_empty(), "卡要有验收");
            assert!(
                inner.room.iter().any(|line| matches!(
                    line,
                    Hist::Sys { text, .. } if text.contains("已建卡") && text.contains(&card)
                )),
                "房间要回一行「已建卡 X，结论在卡里」"
            );
            assert_eq!(
                pending_question::load(&data)[0].status,
                PendingStatus::Answered,
                "答过的记录要标记掉"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 卡先停一步：建出来不排期，等人扫一眼再放行（放行后才有 job 挂上去）。
    #[tokio::test]
    async fn pending_card_stays_planned_until_someone_starts_it() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            ask_with_options(&mut inner);
            let card = say(&mut inner, "A").expect("第一次命中");
            let attached = |inner: &Inner, data: &std::path::Path| {
                inner
                    .jobs
                    .values()
                    .any(|job| task::owner(data, &job.id).as_deref() == Some(card.as_str()))
            };
            assert!(!attached(&inner, &data), "建卡时不该顺手排期：先停在待开始");
            assert_eq!(
                task::load(&data, &card).unwrap().status,
                TaskStatus::Planned
            );
            inner
                .control_task(
                    "fiction-owner",
                    &card,
                    rumi_core::protocol::TaskAction::Start,
                    None,
                )
                .expect("人扫一眼后能放行");
            assert!(attached(&inner, &data), "放行后该有一条 job 挂在卡上");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 没有待答记录：问候和单字都不建卡。
    #[tokio::test]
    async fn messages_without_a_pending_question_build_no_card() {
        use crate::dispatch_log::task;
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let before = task::list(&data).len();
            let job = say(&mut inner, "hey").expect("普通对话照旧派发");
            assert!(inner.jobs.contains_key(&job), "该是一轮普通对话");
            say(&mut inner, "A");
            assert_eq!(task::list(&data).len(), before, "没有待答记录就 0 张卡");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 有记录但回复是寒暄或跑题：不建卡，记录还留着等真回复。
    #[tokio::test]
    async fn greeting_does_not_consume_a_pending_question() {
        use crate::dispatch_log::task;
        use crate::hub::pending_question::{self, PendingStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            ask_with_options(&mut inner);
            let before = task::list(&data).len();
            say(&mut inner, "hey");
            say(&mut inner, "你说是不是");
            assert_eq!(task::list(&data).len(), before, "寒暄不该建卡");
            assert_eq!(
                pending_question::load(&data)[0].status,
                PendingStatus::Pending,
                "记录还等着真回复"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 同一条待答记录只解释一次：第二次回复不再建卡。
    #[tokio::test]
    async fn the_same_pending_question_never_builds_a_second_card() {
        use crate::dispatch_log::task;
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            ask_with_options(&mut inner);
            let before = task::list(&data).len();
            say(&mut inner, "A").expect("第一次命中");
            let count = task::list(&data).len();
            assert_eq!(count, before + 1);
            say(&mut inner, "A");
            assert_eq!(task::list(&data).len(), count, "第二次不该再建卡");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 对话 lane 空着时不产生多余卡。
    #[tokio::test]
    async fn idle_lane_produces_no_card() {
        use crate::dispatch_log::task;
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let chat = chat_message(&mut inner, "随口问一句");
            // 不在跑（排队中）：没有可让位的一轮。
            inner.jobs.get_mut(&chat).unwrap().life = Life::Queued;
            let before = task::list(&data).len();
            assert!(
                inner
                    .yield_chat_lane(&chat, "fiction-owner", "hey")
                    .is_none(),
                "没有在跑的一轮就没有可让位的东西"
            );
            assert_eq!(task::list(&data).len(), before, "不该产生多余卡");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 同一轮只让一次：后面几条新消息不再重复建卡。
    #[tokio::test]
    async fn repeated_messages_do_not_duplicate_the_handoff_card() {
        use crate::dispatch_log::task;
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let chat = chat_message(&mut inner, "把 lane 让位做完");
            inflight_since(&mut inner, &chat, 1_000);
            let first = inner
                .yield_chat_lane(&chat, "fiction-owner", "第一条")
                .expect("第一次让位");
            let count = task::list(&data).len();
            let second = inner
                .yield_chat_lane(&chat, "fiction-owner", "第二条")
                .expect("已经让过位，仍指向同一张卡");
            assert_eq!(first, second);
            assert_eq!(task::list(&data).len(), count, "同一轮不该再建第二张卡");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn stale_chat_job_is_reclaimed_so_the_lane_frees() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = chat_job(&mut inner);
            inflight_since(&mut inner, &id, 1_000);
            assert!(inner.reconcile_running_task_liveness(None, past_lease()));
            assert!(
                inner.jobs.is_empty(),
                "交互线 job 不判死就会永久占住唯一的对话 lane"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn fresh_chat_job_survives_the_lease() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = chat_job(&mut inner);
            inflight_since(&mut inner, &id, 1_000);
            assert!(!inner.reconcile_running_task_liveness(None, now_ms()));
            assert!(inner.jobs.contains_key(&id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn lost_task_without_conclusion_requeues_itself() {
        use crate::dispatch_log::task::{self, StepStatus, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.steps = vec![rumi_core::protocol::TaskStep {
                n: 1,
                title: "读档案".into(),
                status: StepStatus::Running,
                ..Default::default()
            }];
            rec.result = crate::dispatch_log::task::EXECUTION_LOST_NOTE.into();
            task::save(&data, &rec).unwrap();
            inflight_since(&mut inner, &id, 1_000);
            assert!(inner.reconcile_running_task_liveness(None, past_lease()));
            let rec = task::load(&data, &id).unwrap();
            assert!(
                matches!(rec.status, TaskStatus::Queued | TaskStatus::Running),
                "没结论的卡要回排队接着走，实际 {:?}",
                rec.status
            );
            assert_eq!(rec.result, REQUEUE_LOST_NOTE);
            let requeued: Vec<_> = inner
                .jobs
                .values()
                .filter(|job| !job.held && job.task && job.id != id)
                .map(|job| job.id.clone())
                .collect();
            assert_eq!(requeued.len(), 1, "回排队要真的派一条新 job");
            assert!(
                task::read_log(&data, &id)
                    .iter()
                    .any(|line| line["event"] == "requeue_lost"),
                "自动回排队要留痕，才能数次数"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn concluded_card_pauses_with_next_step_instead_of_rerunning() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.result = "执行记录：改动已推 main".into();
            task::save(&data, &rec).unwrap();
            inflight_since(&mut inner, &id, 1_000);
            inner.reconcile_running_task_liveness(None, past_lease());
            let rec = task::load(&data, &id).unwrap();
            assert_eq!(rec.status, TaskStatus::Paused, "有结论的卡不自动重跑");
            assert_eq!(rec.result, CONCLUDED_LOST_NOTE);
            assert!(
                inner.jobs.values().all(|job| job.id == id || job.held),
                "有结论的卡不再派新 job"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn manually_paused_task_never_requeues_itself() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.pause_req = true;
            rec.status = TaskStatus::Paused;
            rec.result = "fiction-owner 手动暂停，可续跑".into();
            task::save(&data, &rec).unwrap();
            inflight_since(&mut inner, &id, 1_000);
            inner.reconcile_running_task_liveness(None, past_lease());
            let rec = task::load(&data, &id).unwrap();
            assert_eq!(rec.status, TaskStatus::Paused);
            assert_eq!(rec.result, "fiction-owner 手动暂停，可续跑");
            assert!(inner.jobs.is_empty(), "手动暂停的卡不许自己跑起来");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn repeated_lost_stops_requeueing_after_the_cap() {
        use crate::dispatch_log::task::{self, StepStatus, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.steps = vec![rumi_core::protocol::TaskStep {
                n: 1,
                title: "读档案".into(),
                status: StepStatus::Running,
                ..Default::default()
            }];
            task::save(&data, &rec).unwrap();
            for _ in 0..EXECUTION_LOST_REQUEUE_MAX {
                task::append_log(&data, &id, "requeue_lost", None, "", REQUEUE_LOST_NOTE);
            }
            inflight_since(&mut inner, &id, 1_000);
            inner.reconcile_running_task_liveness(None, past_lease());
            let rec = task::load(&data, &id).unwrap();
            assert_eq!(rec.status, TaskStatus::Paused);
            assert_eq!(
                rec.result, LOST_STAYED_NOTE,
                "反复失联要停在暂停，不能无限烧"
            );
            assert!(inner.jobs.is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn planned_card_queues_itself() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.status = TaskStatus::Planned;
            rec.result = "已停止，等待再跑".into();
            task::save(&data, &rec).unwrap();
            // 模拟卡停在待开始、没有活的执行线。
            inner.jobs.clear();
            inner.queue_planned_tasks();
            let rec = task::load(&data, &id).unwrap();
            assert_ne!(rec.status, TaskStatus::Planned, "待开始卡片要自己进排队");
            assert_eq!(
                inner.jobs.values().filter(|job| job.parent == id).count(),
                1,
                "待开始卡片要真的派一条新 job"
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn manually_paused_planned_card_stays_planned() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.status = TaskStatus::Planned;
            rec.pause_req = true;
            task::save(&data, &rec).unwrap();
            inner.jobs.clear();
            inner.queue_planned_tasks();
            let rec = task::load(&data, &id).unwrap();
            assert_eq!(
                rec.status,
                TaskStatus::Planned,
                "手动暂停的卡不许自己跑起来"
            );
            assert!(inner.jobs.is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn planned_card_with_live_job_does_not_double_queue() {
        use crate::dispatch_log::task::{self, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            executor(&mut inner);
            let id = task_job(&mut inner);
            let mut rec = task::load(&data, &id).unwrap();
            rec.status = TaskStatus::Planned;
            task::save(&data, &rec).unwrap();
            let before = inner.jobs.len();
            inner.queue_planned_tasks();
            assert_eq!(inner.jobs.len(), before, "已有活 job 的卡不重复开线");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[cfg(test)]
mod card_size_gate_tests {
    use super::*;

    async fn hub() -> Hub {
        start_hub("127.0.0.1", 0, String::new(), crate::test_util::scratch())
            .await
            .unwrap()
    }

    fn create(inner: &mut Inner, text: String) -> (String, String) {
        inner
            .start_independent(
                HUB_CHAT_HOST,
                "fiction-owner",
                text,
                RUMI.into(),
                None,
                false,
                0,
                Vec::new(),
                Vec::new(),
                None,
            )
            .unwrap()
            .expect("要新建一张卡")
    }

    /// 建卡回执带一行尺寸提醒：超 2000 字、验收 0 项都点名，卡照建。
    #[tokio::test]
    async fn create_receipt_warns_when_the_card_is_oversized() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let out = inner
                .task_tool_local(crate::agent::tools::task::TaskToolRequest::Create {
                    // 2500 字目标：正好对齐卡面口径「目标 >2000 字」。
                    text: format!("整理星砂档案{}", "补".repeat(2494)),
                    runner: RUMI.into(),
                    to: None,
                    priority: 0,
                    resources: Vec::new(),
                    depends_on: Vec::new(),
                    from: String::new(),
                    acceptance: Vec::new(),
                })
                .unwrap();
            let warning = out["split_warning"].as_str().unwrap_or_default();
            assert!(warning.starts_with("建议拆："), "{warning}");
            assert!(warning.contains("目标 2500 字"), "{warning}");
            assert!(warning.contains("验收 0 项，请补门禁"), "{warning}");
            // 只警告不拒绝：卡还在。
            let id = out["task_id"].as_str().unwrap().to_string();
            assert!(crate::dispatch_log::task::load(&data, &id).is_some());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    /// 同主题合并上限：原卡并过一次，再来同主题另建卡并标注，原卡一字不动。
    #[tokio::test]
    async fn merge_stops_after_one_requirement_per_card() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let (original, _) = create(&mut inner, "整理星砂档案并补目录".into());
            crate::dispatch_log::task::merge_requirement(
                &data,
                &original,
                crate::dispatch_log::task::RequirementUpdate {
                    source: "fiction-plan-1".into(),
                    text: "顺手清掉告警".into(),
                    acceptance: String::new(),
                },
            )
            .unwrap();
            let before = crate::dispatch_log::task::load(&data, &original).unwrap();
            assert_eq!(before.requirement_updates.len(), 1);

            let (second, _) = create(&mut inner, "整理星砂档案，补齐目录".into());
            assert_ne!(second, original, "并过 1 次的卡不再接同主题要求");
            let after = crate::dispatch_log::task::load(&data, &original).unwrap();
            assert_eq!(after.requirement_updates.len(), 1, "原卡不再并");
            assert_eq!(after.goal, before.goal, "原卡目标不动");
            let fresh = crate::dispatch_log::task::load(&data, &second).unwrap();
            assert!(
                fresh.goal.contains(&format!("不并入 {original}")),
                "新卡要标注不并入谁：{}",
                fresh.goal
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[cfg(test)]
mod turn_stats_tests {
    use super::with_turn_stats;
    use rumi_core::protocol::TurnStats;

    fn stats(tool_calls: u32, elapsed_ms: u64) -> Option<TurnStats> {
        Some(TurnStats {
            tool_calls,
            elapsed_ms,
        })
    }

    #[test]
    fn terminal_gets_one_line_under_the_answer() {
        assert_eq!(
            with_turn_stats(stats(1, 33_000), "答完了。"),
            "答完了。\n⏱ 33s · 1 calls"
        );
    }

    #[test]
    fn over_line_marks_but_keeps_the_whole_answer() {
        let text = with_turn_stats(stats(12, 236_000), "查了十几次。");
        assert!(text.starts_with("查了十几次。\n"), "{text}");
        assert!(text.ends_with("⏱ 236s · 12 calls · 超线"), "{text}");
    }

    #[test]
    fn missing_stats_or_empty_answer_leaves_text_untouched() {
        assert_eq!(with_turn_stats(None, "原文"), "原文");
        assert_eq!(with_turn_stats(stats(5, 1_000), "  "), "  ");
    }
}
