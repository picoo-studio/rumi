//! One conversation lane and non-preemptive background lanes per execution node.
//! 对话 lane 与任务 lane 同容量（默认都取 BACKGROUND_SLOTS），不再固定一条。
//! 上限的解析在 crate::limits：`{data}/execution-nodes.json` 的 default / nodes / session。
//! 缺文件才回落 BACKGROUND_SLOTS；配错（0 或非法）就报错不派发。

use super::*;

pub(super) fn normalize_resources(resources: Vec<String>) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for key in resources {
        let key = key.trim();
        if key.is_empty() || key.chars().any(char::is_control) {
            return Err("资源标识不能为空或包含控制字符".into());
        }
        keys.push(key.to_string());
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

type DependencyStatus = Option<(crate::ledger::task::TaskStatus, bool)>;

/// 依赖里第一个还该等的：存在、未删、未 Done。原文不变，防把真正的前置工序放过。
fn blocking_dependency(data: &Path, depends_on: &[String]) -> Option<String> {
    crate::ledger::task::dependency_wait(data, depends_on).map(|wait| wait.reason())
}

#[derive(Default)]
struct DependencyStatuses(HashMap<String, DependencyStatus>);

impl DependencyStatuses {
    fn get(&mut self, data: &Path, id: &str) -> DependencyStatus {
        if let Some(&status) = self.0.get(id) {
            return status;
        }
        let status = crate::ledger::task::dependency_status(data, id);
        self.0.insert(id.to_owned(), status);
        status
    }

    /// Missing or deleted dependencies don't block dispatch, but the card records why.
    fn stale(&mut self, data: &Path, depends_on: &[String]) -> Vec<(String, &'static str)> {
        depends_on
            .iter()
            .filter_map(|id| match self.get(data, id) {
                None => Some((id.clone(), "记录缺失")),
                Some((_, true)) => Some((id.clone(), "已删除")),
                _ => None,
            })
            .collect()
    }

    fn wait(
        &mut self,
        data: &Path,
        depends_on: &[String],
    ) -> Option<crate::ledger::task::DependencyWait> {
        crate::ledger::task::dependency_wait_with(depends_on, |id| self.get(data, id))
    }
}

/// 未交付的计划/排队卡可直接更新验收项；已暂停的卡保留原来的补写入口。
fn apply_acceptance_update(
    record: &mut crate::ledger::task::TaskRecord,
    acceptance: Vec<String>,
) -> Result<bool, String> {
    use crate::ledger::task::TaskStatus;
    match record.status {
        TaskStatus::Paused => {}
        TaskStatus::Planned | TaskStatus::Queued if record.deleted => {
            return Err("任务已删除，不能改验收项".into());
        }
        TaskStatus::Planned | TaskStatus::Queued if record.has_current_delivery() => {
            return Err("任务已有本轮交付；请先暂停再补写验收项".into());
        }
        TaskStatus::Planned | TaskStatus::Queued => {}
        TaskStatus::Running => return Err("任务正在执行，不能改验收项；请先暂停".into()),
        status => return Err(format!("当前状态为 {}，不能改验收项", status.as_str())),
    }
    let mut items: Vec<String> = Vec::new();
    for item in acceptance {
        let item = item.trim();
        if item.is_empty() {
            return Err("验收项不能为空串".into());
        }
        if item.chars().any(char::is_control) {
            return Err(format!("验收项不能包含控制字符：{item}"));
        }
        if items.iter().any(|existing| existing == item) {
            return Err(format!("验收项重复：{item}"));
        }
        items.push(item.to_string());
    }
    if items.is_empty() {
        return Err("验收项不能为空".into());
    }
    let limit = crate::ledger::task::CARD_ACCEPTANCE_MAX;
    if items.len() > limit {
        return Err(format!(
            "验收项 {} 条超过上限 {limit} 条；请合并后再补写",
            items.len()
        ));
    }
    crate::ledger::task::validate_observable_checks(&items)?;
    record.acceptance = items;
    let stale = !record.acceptance_result.is_empty();
    if stale {
        record.acceptance_stale = true;
    }
    Ok(stale)
}

/// 只改依赖时，已派发的 job 不会再读它，但工具执行中的 job 仍保持原门禁。
fn blocks_task_update(resources: bool, depends_on: bool, life: Life, tool_wait: bool) -> bool {
    if resources {
        return life == Life::Inflight;
    }
    depends_on && life == Life::Inflight && tool_wait
}

pub(super) fn load_queue(data: &Path) -> std::io::Result<HashMap<String, Job>> {
    use crate::ledger::task::{self, TaskStatus};

    #[derive(Deserialize)]
    struct SavedJob {
        #[serde(flatten)]
        job: Job,
        #[serde(default)]
        review_of: String,
    }

    let path = data.join("log/queue.json");
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let jobs: Vec<SavedJob> = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    let saved_count = jobs.len();
    let mut queue = HashMap::new();
    let mut ids = HashSet::new();
    let mut retired = Vec::new();
    for SavedJob { job, review_of } in jobs {
        if job.life != Life::Queued || interactive(data, &job) || !ids.insert(job.id.clone()) {
            return Err(std::io::Error::other("待处理队列快照无效"));
        }
        if !review_of.is_empty() {
            retired.push((job, review_of));
            continue;
        }
        let cron = task::cron_of(&job.submission_id)
            .and_then(|id| crate::integrations::cron::load(&data.join("log"), id));
        if cron.as_ref().is_some_and(|def| def.retired()) {
            crate::log_err(
                data,
                &format!("跳过已下线的 self_heal 定时执行：{}", job.id),
            );
            continue;
        }
        if job.cron_only() {
            let has_run = cron.is_some_and(|def| {
                def.runs.iter().any(|run| {
                    run.job_id == job.id
                        && run.status == crate::integrations::cron::RunStatus::Started
                })
            });
            if !has_run {
                crate::log_err(data, &format!("跳过没有运行记录的定时执行：{}", job.id));
                continue;
            }
        }
        let owner = task::owner(data, &job.id);
        let record = task::load(data, owner.as_deref().unwrap_or(&job.id));
        let parent_card = owner
            .is_none()
            .then(|| task::owner(data, &job.parent).and_then(|id| task::load(data, &id)))
            .flatten();
        let card = record.as_ref().or(parent_card.as_ref());
        if !job.dispatch_id.is_empty() {
            let Some(card) = card.filter(|card| card.dispatch_id == job.dispatch_id) else {
                crate::log_err(data, &format!("跳过未持久化或已失效的派单批次：{}", job.id));
                continue;
            };
            // A stale queue can still name the current batch after its receipt was saved.
            if card.deleted
                || !card.archived.is_empty()
                || card.status == TaskStatus::Cancelled
                || (card.status.is_execution_terminal() && card.jobs.last() == Some(&job.id))
                || (card.has_current_delivery() && card.delivery_job == job.id)
            {
                crate::log_err(data, &format!("跳过任务卡已收口的排队记录：{}", job.id));
                continue;
            }
        }
        if let Some(card) = card.filter(|card| card.has_retired_adapter()) {
            if !card.deleted
                && !card.has_current_delivery()
                && matches!(card.status, TaskStatus::Queued | TaskStatus::Running)
            {
                let mut paused = card.clone();
                paused.status = TaskStatus::Paused;
                if !paused.result.is_empty() {
                    paused.result.push_str("\n\n");
                }
                paused.result.push_str(task::RETIRED_ADAPTER);
                paused.updated_ms = now_ms();
                task::save(data, &paused)?;
            }
            crate::log_err(data, &format!("{}：{}", job.id, task::RETIRED_ADAPTER));
            continue;
        }
        if record.is_some_and(|card| task::answer_withdrawn(&card, &job.submission_id)) {
            continue;
        }
        queue.insert(job.id.clone(), job);
    }
    for (job, source) in retired {
        let reason = "旧自动复审已退役；原执行回执保留，未验收的卡可显式补验";
        if let Some(id) = task::owner(data, &job.id).or_else(|| task::owner(data, &source)) {
            if let Some(mut record) = task::load(data, &id) {
                if record.jobs.last() == Some(&job.id)
                    && matches!(record.status, TaskStatus::Queued | TaskStatus::Running)
                    && !queue
                        .values()
                        .any(|queued| task::owner(data, &queued.id).as_ref() == Some(&id))
                {
                    record.status = TaskStatus::Paused;
                    record.updated_ms = now_ms();
                    task::save(data, &record)?;
                }
            }
        }
        crate::ledger::persist_meta(
            data,
            &job.id,
            &job.asker,
            &job.runner,
            "paused",
            &job.text,
            reason,
            now_ms(),
            &job.parent,
            "review",
            if job.scope == Scope::Room {
                "room"
            } else {
                "dm"
            },
            &job.submission_id,
        );
    }
    if queue.len() != saved_count {
        write_queue(data, queue.values().collect())?;
    }
    Ok(queue)
}

fn write_queue(data: &Path, mut jobs: Vec<&Job>) -> std::io::Result<()> {
    jobs.sort_by_key(|job| job.seq);
    let dir = data.join("log");
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(&jobs).map_err(std::io::Error::other)?;
    let tmp = dir.join("queue.json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, dir.join("queue.json"))
}

pub(super) fn legacy_queue_confirmation(
    confirmation: &rumi_core::protocol::TaskConfirmation,
) -> bool {
    let question = &confirmation.question;
    question.title == "离线排队超时"
        && !question.allow_input
        && question
            .options
            .iter()
            .map(|option| option.id.as_str())
            .eq(["continue_wait", "cancel"])
}

pub(super) fn retire_offline_confirmations(
    data: &Path,
    queue: &HashMap<String, Job>,
) -> std::io::Result<()> {
    use crate::ledger::{control, task};
    use task::TaskStatus;

    for mut record in task::matching(data, |record| {
        !record.deleted
            && record.archived.is_empty()
            && record.status == TaskStatus::Blocked
            && control::pending_confirmation(record).is_some_and(legacy_queue_confirmation)
    }) {
        let job_id = &record.confirmation.as_ref().unwrap().question.id;
        let queued = queue
            .get(job_id)
            .is_some_and(|job| card_owner(data, job).as_deref() == Some(&record.id) && !job.held);
        if !queued
            && queue
                .values()
                .any(|job| card_owner(data, job).as_deref() == Some(&record.id))
        {
            crate::log_err(data, &format!("旧排队确认与现存队列不一致：{}", record.id));
            continue;
        }
        let (status, reason) = if queued {
            (TaskStatus::Queued, "原作业仍在队列中，将自动派发")
        } else {
            // The archive row lacks flags from the original durable job. Don't reconstruct it.
            (TaskStatus::Paused, "原排队记录缺失，需检查后重新派发")
        };
        let summary = record.result.split_once("\n\n").map(|(_, summary)| summary);
        record.result =
            summary.map_or_else(|| reason.into(), |summary| format!("{reason}\n\n{summary}"));
        record.status = status;
        record.confirmation = None;
        record.updated_ms = now_ms();
        task::save(data, &record)?;
    }
    Ok(())
}

/// 两条交互任务是否抢同一条 lane：只有宿主解析得出且相同才算抢。
///
/// 宿主管不出来的一律不挡路——那是正在收尾或要判死的席位，拿它挡人只会白等。
fn shares_lane(this_host: &Option<String>, other_host: &Option<String>) -> bool {
    other_host.is_some() && other_host == this_host
}

impl Inner {
    pub(super) fn execution_node(&self, host: &str) -> String {
        self.seats
            .get(host)
            .map(|seat| rumi_core::protocol::device_agent_target(&seat.person, &seat.device, ""))
            // Legacy sockets have no device identity and share the legacy pool.
            .unwrap_or_default()
    }

    pub(super) fn node_background_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && self.execution_node(&job.host) == node
            })
            .count()
            + self.node_mull_count(&node)
    }

    /// 用户任务占的槽：后台且不是定时任务派发的卡。
    pub(super) fn node_task_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && !job.cron
                    && self.execution_node(&job.host) == node
            })
            .count()
            + self.node_mull_count(&node)
    }

    fn node_mull_count(&self, node: &str) -> usize {
        if self.execution_node(HUB_CHAT_HOST) == node {
            self.mulling.len()
        } else {
            0
        }
    }

    /// 定时任务占的专用槽。
    pub(super) fn node_cron_count(&self, host: &str) -> usize {
        let node = self.execution_node(host);
        self.jobs
            .values()
            .filter(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && job.cron
                    && self.execution_node(&job.host) == node
            })
            .count()
    }

    pub(super) fn node_cron_limit(&self, _host: &str) -> Result<usize, String> {
        Ok(crate::limits::NodeLimits::load(&self.data)?.cron())
    }

    /// 本机执行位的生效值：本机节点名 > default > 常量；配错就报错，调用方不派发。
    pub(super) fn node_background_limit(&self, host: &str) -> Result<usize, String> {
        crate::limits::background_limit(&self.data, &self.execution_node(host))
    }

    /// 对话 lane 的生效容量：本机节点名 > default > 任务 lane 同容量。
    pub(super) fn node_session_limit(&self, host: &str) -> Result<usize, String> {
        crate::limits::session_limit(&self.data, &self.execution_node(host))
    }

    pub(super) fn validate_dependencies(
        &self,
        who: &str,
        id: &str,
        mut dependencies: Vec<String>,
    ) -> Result<Vec<String>, String> {
        if dependencies.is_empty() {
            return Ok(dependencies);
        }
        dependencies.sort();
        dependencies.dedup();
        let mut visited = HashSet::new();
        let mut active = HashSet::new();
        let mut needs_board = false;
        let mut cycle = false;
        let mut stack: Vec<_> = dependencies.iter().cloned().map(|id| (id, false)).collect();
        while let Some((dependency, exiting)) = stack.pop() {
            if exiting {
                active.remove(&dependency);
                visited.insert(dependency);
                continue;
            }
            if dependency == id || active.contains(&dependency) {
                cycle = true;
                continue;
            }
            if visited.contains(&dependency) {
                continue;
            }
            let record = crate::ledger::task::load_current(&self.data, &dependency)
                .filter(|record| !record.deleted && record.id == dependency)
                .ok_or("依赖任务不存在或不可见；请指定完整任务 id")?;
            needs_board |= record.dispatch_id.is_empty()
                || record.scope != "room"
                || record.source.from.is_empty()
                || record.goal.is_empty();
            active.insert(dependency.clone());
            stack.push((dependency, true));
            stack.extend(record.depends_on.into_iter().map(|id| (id, false)));
        }
        if !crate::ledger::task::dependencies_visible(&self.data, who, &visited, needs_board) {
            return Err("依赖任务不存在或不可见；请指定完整任务 id".into());
        }
        if cycle {
            return Err("任务依赖不能引用自身或形成循环".into());
        }
        Ok(dependencies)
    }

    fn activate_pending(&mut self) {
        let snapshots = crate::ledger::task::matching(&self.data, |record| {
            !record.deleted && !record.awaiting_receipt_review() && !record.pending.is_empty()
        });
        if snapshots.is_empty() {
            return;
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for snapshot in snapshots {
            let Some(mut record) = crate::ledger::task::load(&self.data, &snapshot.id) else {
                self.review_error(&snapshot.source.from, "续派任务记录无法读取");
                continue;
            };
            let before = record.pending.len();
            record
                .pending
                .retain(|pending| pending.review_of.is_empty());
            if record.pending.len() != before {
                if let Err(error) = crate::ledger::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("旧复审待办清理失败：{error}"));
                    continue;
                }
            }
            let Some(pending) = record.pending.first().cloned() else {
                continue;
            };
            if pending.ready_at_ms > 0 && now_ms() < pending.ready_at_ms {
                continue;
            }
            let already_archived = record
                .confirmation
                .as_ref()
                .and_then(|confirmation| confirmation.answer.as_ref())
                .is_some_and(|answer| answer.submission_id == pending.submission_id)
                && rows.iter().any(|row| {
                    row.submission_id == pending.submission_id
                        && row.parent == pending.parent
                        && row.runner == pending.runner
                        && row.task == pending.text
                });
            // A queued job may already be durable when consuming its task todo failed.
            let remove = if crate::ledger::task::answer_withdrawn(&record, &pending.submission_id) {
                Some((1, "撤回待办清理失败"))
            } else if already_archived {
                Some((1, "确认续派待办消费失败"))
            } else if record.deleted || record.status == crate::ledger::task::TaskStatus::Cancelled
            {
                Some((record.pending.len(), "清空续派待办失败"))
            } else if self.jobs.values().any(|job| {
                job.parent == pending.parent
                    && job.runner == pending.runner
                    && job.text == pending.text
            }) {
                Some((1, "续派待办确认失败"))
            } else {
                None
            };
            if let Some((count, message)) = remove {
                record.pending.drain(..count);
                if let Err(error) = crate::ledger::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("{message}：{error}"));
                }
                continue;
            }
            if matches!(
                record.status,
                crate::ledger::task::TaskStatus::Paused | crate::ledger::task::TaskStatus::Blocked
            ) || self.jobs.values().any(|job| {
                !interactive(&self.data, job)
                    && crate::ledger::task::owner(&self.data, &job.id).as_deref()
                        == Some(&record.id)
            }) {
                continue;
            }
            let waiting_again = record.confirmation.as_ref().is_some_and(|confirmation| {
                legacy_queue_confirmation(confirmation)
                    && confirmation.answer.as_ref().is_some_and(|answer| {
                        answer.submission_id == pending.submission_id
                            && answer.choice.as_deref() == Some("continue_wait")
                    })
            });
            let runner =
                pinned_runner_parts(&pending.runner, &record.execution_device, pending.rumi);
            if self.runner_host(&runner).is_none()
                && !waiting_again
                && !(rumi_core::protocol::is_device_agent_target(&runner)
                    && self.resolve_runner(Some(&runner)).is_ok())
            {
                continue;
            }
            let mut flags = AskFlags::task(pending.watch.clone());
            flags.parent = pending.parent.clone();
            flags.edit = pending.edit;
            flags.rumi = pending.rumi;
            flags.submission_id = pending.submission_id.clone();
            flags.goal = Some(record.goal.clone());
            flags.task = true;
            flags.managed = crate::ledger::query(
                &self.data,
                &crate::ledger::JobQuery {
                    id: Some(record.id.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            if self
                .assign(
                    &runner,
                    if record.scope == "room" {
                        Scope::Room
                    } else {
                        Scope::Dm
                    },
                    &record.source.from,
                    pending.to.clone(),
                    pending.text.clone(),
                    flags,
                )
                .is_some()
            {
                if let Some(mut current) = crate::ledger::task::load(&self.data, &record.id) {
                    if current.pending.first() == Some(&pending) {
                        current.pending.remove(0);
                    }
                    if let Err(error) = crate::ledger::task::save(&self.data, &current) {
                        self.review_error(
                            &record.source.from,
                            &format!("续派待办确认失败：{error}"),
                        );
                    }
                } else {
                    self.review_error(&record.source.from, "续派待办确认时任务记录无法读取");
                }
            }
        }
    }

    /// 待开始的卡自动进排队：口径是「所有待开始任务都可以进入排队」。
    ///
    /// 这里只负责把卡变成一条真实的 job。依赖未完成、待拍板问题、席位不足都由
    /// `waiting_reason` 在队列里拦，不在这里各自重写一遍，避免两处口径打架。
    pub(super) fn queue_planned_tasks(&mut self) {
        use crate::ledger::task::{self, TaskStatus};
        let planned = task::matching(&self.data, |record| {
            !record.deleted
                && record.status == TaskStatus::Planned
                && !record.pause_req
                && !record.has_retired_adapter()
        });
        if planned.is_empty() {
            return;
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for record in planned {
            let parent = record.jobs.last().cloned().unwrap_or_default();
            // 卡上已经有活的 job：走既有调度路径，别重复开线。
            if self.jobs.values().any(|job| {
                job.parent == parent
                    || crate::ledger::task::owner(&self.data, &job.id).as_deref()
                        == Some(record.id.as_str())
            }) {
                continue;
            }
            // 没有历史执行链：续跑无从下手，留给人显式启动。
            let Some(origin) = crate::ledger::root(&rows, &parent) else {
                continue;
            };
            let asker = if record.source.from.trim().is_empty() {
                origin.from.clone()
            } else {
                record.source.from.clone()
            };
            let runner = pinned_runner_parts(
                &record.runner,
                &record.execution_device,
                rumi_core::protocol::is_rumi(&record.runner),
            );
            if self.runner_host(&runner).is_none()
                && !(rumi_core::protocol::is_device_agent_target(&runner)
                    && self.resolve_runner(Some(&runner)).is_ok())
            {
                continue;
            }
            let (scope, peer) = match record.scope.as_str() {
                "dm" if origin.from == asker => (Scope::Dm, Some(origin.runner.clone())),
                "dm" => (Scope::Dm, Some(origin.from.clone())),
                _ => (Scope::Room, None),
            };
            let mut flags = AskFlags::task(None);
            flags.parent = parent;
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(record.goal.clone());
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.edit = self.edit_granted(&asker, &runner);
            let text = crate::ledger::control::resume_prompt(&record.id, &record.goal, "", None);
            if self
                .assign(&runner, scope, &asker, peer, text, flags)
                .is_none()
            {
                continue;
            }
            if let Some(mut current) = task::load(&self.data, &record.id) {
                if current.status == TaskStatus::Planned {
                    current.status = TaskStatus::Queued;
                    current.result = format!("自动排队：待开始卡片已进入执行队列（{runner}）");
                    current.updated_ms = rumi_core::protocol::now_ms();
                    if let Err(error) = task::save(&self.data, &current) {
                        self.review_error(&asker, &format!("待开始卡片入队状态保存失败：{error}"));
                    }
                }
            }
        }
    }

    pub(super) fn settle_answered_confirmations(&mut self) -> bool {
        use crate::ledger::{control, task};
        crate::ledger::enable_cache(&self.data);
        let mut records = task::matching(&self.data, |record| {
            !record.deleted
                && (matches!(
                    record.status,
                    task::TaskStatus::Blocked | task::TaskStatus::Planned
                ) || (record.status == task::TaskStatus::Queued && record.pending.is_empty()))
                && record
                    .confirmation
                    .as_ref()
                    .is_some_and(rumi_core::protocol::TaskConfirmation::has_active_answer)
        });
        records.retain(|record| {
            !self.jobs.values().any(|job| {
                !interactive(&self.data, job)
                    && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
            })
        });
        if records.is_empty() {
            return false;
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let mut changed = false;
        for mut record in records {
            // An answered queued snapshot without a job or todo lost its continuation.
            let orphaned = record.status == task::TaskStatus::Queued;
            if orphaned {
                record.status = task::TaskStatus::Blocked;
            }
            let result = control::settle_answered_confirmation(&mut record, &rows)
                .and_then(|_| task::save(&self.data, &record).map_err(|error| error.to_string()));
            if let Err(error) = result {
                self.review_error(
                    &record.source.from,
                    &format!("已答待决任务状态恢复失败：{error}"),
                );
                if orphaned {
                    record.status = task::TaskStatus::Paused;
                    record.result = format!("已答待决任务无法续跑：{error}");
                    record.updated_ms = now_ms();
                    match task::save(&self.data, &record) {
                        Ok(()) => changed = true,
                        Err(error) => self.review_error(
                            &record.source.from,
                            &format!("空壳排队状态修正失败：{error}"),
                        ),
                    }
                }
            } else {
                changed = true;
            }
        }
        changed
    }

    pub(super) fn save_queue(&self) -> Result<(), String> {
        let jobs = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !interactive(&self.data, job))
            .collect();
        write_queue(&self.data, jobs).map_err(|error| {
            let message = format!("待处理队列保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })
    }
}

fn sorted_queue<'a>(
    pending: impl IntoIterator<Item = (&'a str, i32, u64)>,
) -> Vec<(&'a str, i32, u64)> {
    let mut pending: Vec<_> = pending.into_iter().collect();
    pending.sort_unstable_by_key(|&(id, priority, seq)| (std::cmp::Reverse(priority), seq, id));
    pending
}

fn rank_queue<'a>(pending: impl IntoIterator<Item = (&'a str, i32, u64)>) -> HashMap<&'a str, u64> {
    sorted_queue(pending)
        .into_iter()
        .enumerate()
        .map(|(index, (id, _, _))| (id, index as u64 + 1))
        .collect()
}

impl Inner {
    pub(super) fn queue_positions(&self) -> HashMap<&str, u64> {
        let pending = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && !job.foreground
                    && !job.chat
                    && !job.held
                    && !job.cron_only()
                    && self.blocked_dependency(job).is_none()
            })
            .map(|job| (job.id.as_str(), job.priority, job.seq));
        rank_queue(pending)
    }

    pub(super) fn update_task(
        &mut self,
        who: &str,
        id: &str,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
        acceptance: Option<Vec<String>>,
    ) -> Result<(), String> {
        let schedule_updated = priority.is_some() || resources.is_some() || depends_on.is_some();
        if !schedule_updated && acceptance.is_none() {
            return Err("缺少优先级、资源、依赖或验收更新".into());
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let task = crate::ledger::task::view_with_deleted(&self.data, &rows, who)
            .into_iter()
            .find(|task| task.id == id || task.job_id == id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let mut record = crate::ledger::task::load(&self.data, &task.id).ok_or("任务记录不存在")?;
        // 软删卡与旧记录的 source.from 常为空串：不拦，否则这类卡永远改不动；
        // 有提出人的卡仍只允许本人改。
        if !record.source.from.trim().is_empty() && record.source.from != who {
            return Err("只能更新自己提出的任务".into());
        }
        let live = if schedule_updated {
            self.task_job(if self.jobs.contains_key(id) {
                id
            } else {
                &task.id
            })?
        } else {
            None
        };
        if acceptance.is_some()
            && self.jobs.values().any(|job| {
                job.life == Life::Inflight
                    && !interactive(&self.data, job)
                    && card_owner(&self.data, job).as_deref() == Some(&task.id)
            })
        {
            return Err("任务正在执行，不能改验收项；请先暂停".into());
        }
        let old_job = live.as_ref().and_then(|id| self.jobs.get(id)).cloned();
        if old_job.as_ref().is_some_and(|job| {
            blocks_task_update(
                resources.is_some(),
                depends_on.is_some(),
                job.life,
                matches!(
                    job.execution,
                    rumi_core::protocol::ExecutionState::ToolWait { .. }
                ),
            )
        }) {
            return Err("执行中的资源或依赖不能修改；请明确暂停该任务后再更新".into());
        }
        if let Some(priority) = priority {
            record.priority = priority;
        }
        if let Some(resources) = resources {
            record.resources = normalize_resources(resources)?;
        }
        if let Some(dependencies) = depends_on {
            record.depends_on = self.validate_dependencies(who, &task.id, dependencies)?;
        }
        let acceptance_stale = match acceptance {
            Some(acceptance) => Some(apply_acceptance_update(&mut record, acceptance)?),
            None => None,
        };
        let originals: Vec<_> = self
            .jobs
            .values()
            .filter(|_| schedule_updated)
            .filter(|job| {
                if id == task.id {
                    job.id == task.id
                        || crate::ledger::task::owner(&self.data, &job.id).as_deref()
                            == Some(&task.id)
                } else {
                    live.as_deref() == Some(&job.id)
                }
            })
            .cloned()
            .collect();
        for original in &originals {
            let job = self.jobs.get_mut(&original.id).unwrap();
            job.priority = record.priority;
            job.resources = record.resources.clone();
            job.depends_on = record.depends_on.clone();
        }
        if schedule_updated {
            if let Err(error) = self.save_queue() {
                for job in originals {
                    self.jobs.insert(job.id.clone(), job);
                }
                return Err(error);
            }
        }
        if let Err(error) = crate::ledger::task::save(&self.data, &record) {
            if schedule_updated {
                for job in originals {
                    self.jobs.insert(job.id.clone(), job);
                }
                self.save_queue()?;
            }
            return Err(format!("任务更新保存失败：{error}"));
        }
        let action = match acceptance_stale {
            Some(true) => "schedule:update+acceptance:stale",
            Some(false) => "schedule:update+acceptance",
            None => "schedule:update",
        };
        crate::ledger::task::append_log(&self.data, &task.id, action, None, &task.job_id, who);
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn verify_task(
        &mut self,
        who: &str,
        id: &str,
        results: Vec<rumi_core::protocol::AcceptanceResult>,
        receipt: Option<rumi_core::protocol::TaskReceiptRef>,
    ) -> Result<crate::ledger::task::TaskRecord, String> {
        let (record, released) = self.apply_task_verification(who, id, results, receipt)?;
        if released
            && self
                .jobs
                .values()
                .any(|job| job.life == Life::Queued && job.depends_on.contains(&record.id))
        {
            self.schedule();
        }
        self.publish_tasks();
        Ok(record)
    }

    pub(super) fn apply_task_verification(
        &self,
        who: &str,
        id: &str,
        results: Vec<rumi_core::protocol::AcceptanceResult>,
        receipt: Option<rumi_core::protocol::TaskReceiptRef>,
    ) -> Result<(crate::ledger::task::TaskRecord, bool), String> {
        use crate::ledger::task::TaskStatus;
        let record = crate::task_ops::resolve_task_id(&self.data, id)
            .and_then(|id| crate::ledger::task::load(&self.data, &id))
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        self.ensure_independent_verify_allowed(who, &record)?;
        let hub_rechecker = (self.is_workspace_owner(who)
            || self.acts_for_owner(who, &record.source.from))
        .then_some(who);
        let verified = crate::ledger::task::apply_verified_results(
            &self.data,
            &record.id,
            results,
            hub_rechecker,
            receipt.as_ref(),
        )?;
        let released = record.status != TaskStatus::Done && verified.status == TaskStatus::Done;
        Ok((verified, released))
    }

    pub(super) fn ensure_independent_verify_allowed(
        &self,
        who: &str,
        record: &crate::ledger::task::TaskRecord,
    ) -> Result<(), String> {
        if !self.may_write_acceptance(who, record) {
            return Err(
                "权限拒绝：无权写入本卡验收结论。重发 verify 无效；请由有权者写入。".into(),
            );
        }
        // 指定的独立复核方（本卡回执复核 job 的执行人/发起人）有权写验收；
        // 它由 queue_receipt_recheck 保证独立于原执行器，不受「须独立验收方」一条拦截。
        if self.is_designated_receipt_reviewer(who, record) {
            return Ok(());
        }
        if !record.dispatch_id.is_empty()
            && (self.is_task_assignee(who, &record.runner)
                || self
                    .local_turn_alias(&record.runner)
                    .is_some_and(|alias| self.is_task_assignee(who, &alias))
                || !(self.is_workspace_owner(who) || self.acts_for_owner(who, &record.source.from)))
        {
            return Err("当前派单须由独立验收方写入结论；执行者只提交回执和证据".into());
        }
        Ok(())
    }

    fn may_write_acceptance(&self, who: &str, record: &crate::ledger::task::TaskRecord) -> bool {
        let who = who.trim();
        if who.is_empty() {
            return false;
        }
        // 代主人执行的 rumi 与主人同等：任务由主人提出时允许写验收。
        self.is_workspace_owner(who)
            || self.is_task_assignee(who, &record.runner)
            || self.acts_for_owner(who, &record.source.from)
            || self.is_designated_receipt_reviewer(who, record)
    }

    /// 本卡是否有在途/排队的回执复核 job，且 `who` 是其执行人或发起人。
    /// 原执行器不算独立复核方，排除自验。
    fn is_designated_receipt_reviewer(
        &self,
        who: &str,
        record: &crate::ledger::task::TaskRecord,
    ) -> bool {
        if self.is_task_assignee(who, &record.runner) {
            return false;
        }
        self.jobs.values().any(|job| {
            job.receipt_review
                .as_ref()
                .is_some_and(|review| review.task_id == record.id)
                && (self.same_identity(&job.runner, who) || self.same_identity(&job.asker, who))
        })
    }

    /// 提出人人工确认结案（/close）：交付已收到即可收口，绕过逐项证据门禁。
    pub(super) fn close_task_by_owner(
        &mut self,
        who: &str,
        id: &str,
    ) -> Result<crate::ledger::task::TaskRecord, String> {
        let task_id = crate::task_ops::resolve_task_id(&self.data, id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let record = crate::ledger::task::load(&self.data, &task_id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        if !(self.is_workspace_owner(who)
            || self.acts_for_owner(who, &record.source.from)
            || crate::ledger::control::same_requester_identity(&record.source.from, who))
        {
            return Err("只有工作区主人或任务提出人可以确认结案".into());
        }
        let closed = crate::ledger::task::confirm_owner_closure(&self.data, &task_id, who)?;
        self.publish_tasks();
        Ok(closed)
    }

    /// 工作区主人的人名，或主人在线 seat 的设备名（同一人用设备名登录时的创建人），
    /// 或本机 OS 登录用户名（CLI、cron 与任务卡记的提出人往往是登录用户而不是人名）。
    pub(super) fn is_workspace_owner_identity(&self, name: &str) -> bool {
        self.is_workspace_owner_identity_with(name, &local_os_user())
    }

    pub(super) fn is_workspace_owner_identity_with(&self, name: &str, local_user: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        if self.is_workspace_owner(name) {
            return true;
        }
        let Some(owner) = self.editor.as_deref() else {
            return false;
        };
        let short = |device: &str| device.split('.').next().unwrap_or(device).to_string();
        let local_user = local_user.trim();
        if !local_user.is_empty() && name.eq_ignore_ascii_case(local_user) {
            return true;
        }
        self.seats.values().any(|seat| {
            seat.person == owner && short(&seat.device).eq_ignore_ascii_case(&short(name))
        })
    }

    /// 代主人操作：对象（任务/定时任务）由工作区主人提出，操作者是主人本人或代主人执行的 rumi。
    pub(super) fn acts_for_owner(&self, who: &str, requester: &str) -> bool {
        self.is_workspace_owner_identity(requester)
            && (self.is_workspace_owner_identity(who) || rumi_core::protocol::is_rumi(who))
    }

    pub(super) fn is_workspace_owner(&self, who: &str) -> bool {
        self.editor
            .as_deref()
            .is_some_and(|editor| self.same_identity(editor, who))
    }

    /// 会话 MCP 授权：工作空间主人（含设备坐席与本机登录别名），或 `/grant` 授权过的编辑者。
    /// 主人在重启后由最先连上的编辑者重新认领，会随重启漂移；编辑者集合持久在
    /// `editors.json`，不随重启变化。执行器动作与写权仍只认主人。
    pub(super) fn session_mcp_granted(&self, who: &str) -> bool {
        self.is_workspace_owner_identity(who) || self.editors.contains(who.trim())
    }

    pub(super) fn is_task_assignee(&self, who: &str, runner: &str) -> bool {
        let runner = runner.trim();
        !runner.is_empty() && self.same_identity(runner, who)
    }

    pub(super) fn same_identity(&self, expected: &str, actual: &str) -> bool {
        let expected = expected.trim();
        let actual = actual.trim();
        crate::ledger::control::same_requester_identity(expected, actual)
            || crate::ledger::control::same_requester_identity(
                &self.person_of(expected),
                &self.person_of(actual),
            )
    }

    pub(super) fn task_job(&self, id: &str) -> Result<Option<String>, String> {
        if self.jobs.contains_key(id) {
            return Ok(Some(id.into()));
        }
        let mut jobs = self.jobs.values().filter(|job| {
            job.id == id || crate::ledger::task::owner(&self.data, &job.id).as_deref() == Some(id)
        });
        let candidates: Vec<_> = jobs.by_ref().collect();
        let active: Vec<_> = candidates
            .iter()
            .filter(|job| job.life == Life::Inflight)
            .collect();
        if let [job] = active.as_slice() {
            return Ok(Some(job.id.clone()));
        }
        let first = candidates
            .iter()
            .min_by_key(|job| job.seq)
            .map(|job| job.id.clone());
        if candidates.iter().all(|job| job.held) {
            return Ok(first);
        }
        if candidates.len() > 1 {
            return Err("任务链有多个待执行项；请先明确具体任务，未改变任何状态".into());
        }
        Ok(first)
    }

    fn conflicts(&self, left: &Job, right: &Job) -> bool {
        let root = |job: &Job| {
            crate::ledger::task::owner(&self.data, &job.id).unwrap_or_else(|| job.id.clone())
        };
        let (a, b) = (root(left), root(right));
        if a == b
            || crate::ledger::task::merge_sources(&self.data, &a).contains(&b)
            || crate::ledger::task::merge_sources(&self.data, &b).contains(&a)
        {
            return true;
        }
        left.resources
            .iter()
            .any(|key| right.resources.contains(key))
    }

    pub(super) fn runner_host_for_job(&self, job: &Job) -> Option<String> {
        self.execution_job_host(job)
            .filter(|host| !self.draining_runners.contains(host))
    }

    pub(super) fn eligible(&self, job: &Job) -> bool {
        self.eligible_if_dependencies(job, || {
            blocking_dependency(&self.data, &job.depends_on).is_none()
        })
    }

    fn eligible_if_dependencies(&self, job: &Job, ready: impl FnOnce() -> bool) -> bool {
        !job.held && ready() && self.waiting_reason_with_dependency(job, || None).is_none()
    }

    pub(super) fn blocked_dependency(&self, job: &Job) -> Option<String> {
        match crate::ledger::task::dependency_wait(&self.data, &job.depends_on) {
            Some(crate::ledger::task::DependencyWait::Blocked(reason)) => Some(reason),
            _ => None,
        }
    }

    pub(super) fn waiting_reason(&self, job: &Job) -> Option<String> {
        self.waiting_reason_with_dependency(job, || {
            blocking_dependency(&self.data, &job.depends_on)
        })
    }

    fn waiting_reason_with_dependency(
        &self,
        job: &Job,
        dependency: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if job.held {
            return Some("已暂停，等待显式继续".into());
        }
        if inspect_job_card(&self.data, job, |record| record.awaiting_receipt_review())
            == Some(true)
        {
            return Some("已交付，等待独立验收；原执行不重跑".into());
        }
        // 让位交接卡：老 job 还在跑就不开跑。它手上那个工具调用会跑完，
        // 这时候并行干同一件事会建出两份产物。
        if let Some(old) = super::lane_yield::yielded_job_of(&job.submission_id) {
            if self
                .jobs
                .get(old)
                .is_some_and(|old| old.life == Life::Inflight)
            {
                return Some(format!(
                    "等待被让位的那一轮 {old} 收口（工具边界停一步，避免同一件事跑两遍）"
                ));
            }
        }
        if let Some(id) = crate::ledger::task::owner(&self.data, &job.id) {
            let sources = crate::ledger::task::merge_sources(&self.data, &id);
            if !sources.is_empty()
                && (self.jobs.values().any(|other| {
                    sources.contains(&other.id)
                        || crate::ledger::task::owner(&self.data, &other.id)
                            .is_some_and(|id| sources.contains(&id))
                }) || sources.iter().any(|id| {
                    crate::ledger::task::load(&self.data, id)
                        .is_some_and(|record| !record.pending.is_empty())
                }))
            {
                return Some("等待合并来源任务结束或待决问题处理".into());
            }
        }
        if crate::ledger::task::owner(&self.data, &job.id)
            .and_then(|id| crate::ledger::task::load(&self.data, &id))
            .is_some_and(|record| {
                crate::ledger::task::answer_withdrawn(&record, &job.submission_id)
            })
        {
            return Some("确认回答已撤回，等待重新确认".into());
        }
        if let Some(reason) = dependency() {
            return Some(reason);
        }
        if !interactive(&self.data, job)
            && crate::ledger::task::owner(&self.data, &job.id)
                .as_deref()
                .is_some_and(|task_id| self.task_has_pending_gate(task_id))
        {
            return Some("任务存在待决问题，等待确认".into());
        }
        let runner = &shown_runner(job);
        let host = self.runner_host_for_job(job);
        if host.is_none() {
            if self.has_local_turn_manifest(runner) {
                return Some("等待执行席位（执行器已登记）".into());
            }
            if self.runner_host(runner).is_some() && self.execution_job_host(job).is_none() {
                return Some("等待同设备带工具执行席位（已排除无工具连接）".into());
            }
            if self.assignee_missing(runner) {
                return Some(crate::ledger::task::MISSING_ASSIGNEE.to_string());
            }
            return Some("等待执行席位，将自动派发".into());
        }
        // 交互 lane 只看有没有卡：有卡就排卡，没卡才算一场对话。
        let foreground = interactive(&self.data, job);
        let active: Vec<_> = self
            .jobs
            .values()
            .filter(|other| other.id != job.id && other.life == Life::Inflight)
            .collect();
        if !job.chat
            && host.as_deref() == Some(HUB_CHAT_HOST)
            && self.uses_external_executor(runner)
        {
            if let Some(other) = active
                .iter()
                .find(|other| !other.chat && shown_runner(other) == *runner)
            {
                return Some(format!("执行器正在处理任务 {}", other.id));
            }
        }
        if foreground {
            if let Some(current) = self.running_session_job(
                &job.runner,
                job.scope,
                &job.asker,
                job.to.as_deref(),
                Some(&job.id),
            ) {
                return Some(format!("等待同一会话 {} 收口", current.id));
            }
            // 交互 lane 按执行宿主分池：一台设备各有一池，别人的问话不排在自己前面。
            // 池的容量跟任务 lane 一致（缺省 BACKGROUND_SLOTS），只有真占满才排队；
            // 宿主解析不出的在跑任务不挡路，交判死去收。
            let this_host = host.clone();
            let running: Vec<_> = active
                .iter()
                .filter(|other| interactive(&self.data, other))
                .filter(|other| shares_lane(&this_host, &self.runner_host_for_job(other)))
                .collect();
            let limit = match self.node_session_limit(host.as_deref().unwrap_or_default()) {
                Ok(limit) => limit,
                Err(error) => return Some(error),
            };
            if running.len() >= limit {
                return Some(format!(
                    "等待对话任务 {}（{}；对话槽位 {}/{}）",
                    running[0].id,
                    shown_runner(running[0]),
                    running.len(),
                    limit
                ));
            }
            return None;
        }
        let background: Vec<_> = active
            .into_iter()
            .filter(|other| !interactive(&self.data, other))
            .collect();
        if job.cron {
            // 定时任务走专用槽：不与用户任务抢，也不因任务排队而饿死。
            let host = host.unwrap();
            let limit = match self.node_cron_limit(&host) {
                Ok(limit) => limit,
                Err(error) => return Some(error),
            };
            if self.node_cron_count(&host) >= limit {
                return Some(format!(
                    "等待定时任务槽位（{}/{}）",
                    self.node_cron_count(&host),
                    limit
                ));
            }
            return None;
        }
        if let Some(other) = background.iter().find(|other| self.conflicts(job, other)) {
            return Some(format!(
                "等待任务 {}（{}；任务链或资源冲突）",
                other.id,
                shown_runner(other)
            ));
        }
        let host = host.unwrap();
        let limit = match self.node_background_limit(&host) {
            Ok(limit) => limit,
            Err(error) => return Some(error),
        };
        if self.node_task_count(&host) >= limit {
            return Some(format!(
                "等待后台槽位：{}",
                background
                    .iter()
                    .map(|other| format!("{}（{}）", other.id, shown_runner(other)))
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        None
    }

    /// 失效依赖放行后留痕：任务日志一行 + 卡 result 一行，不静默。
    ///
    /// 卡上 `depends_on` 保持原样，用户自己去清；同一行写过就不再重复。
    fn trace_stale_dependencies(&self) -> bool {
        let mut wrote = false;
        let mut dependencies = DependencyStatuses::default();
        for job in self.jobs.values() {
            let stale = dependencies.stale(&self.data, &job.depends_on);
            if stale.is_empty() {
                continue;
            }
            let Some(card) = card_owner(&self.data, job) else {
                continue;
            };
            let Some(mut record) = crate::ledger::task::load(&self.data, &card) else {
                continue;
            };
            let mut notes = Vec::new();
            for (id, why) in stale {
                let line = format!("依赖 {id} 已失效，放行（{why}）");
                if record.result.contains(&line) {
                    continue;
                }
                crate::ledger::task::append_log(
                    &self.data,
                    &card,
                    "dependency_stale",
                    None,
                    &job.id,
                    &line,
                );
                notes.push(line);
            }
            if notes.is_empty() {
                continue;
            }
            record.result = crate::ledger::task_fold::with_note(&record.result, &notes.join("\n"));
            if let Err(error) = crate::ledger::task::save(&self.data, &record) {
                let _ = crate::log_err(&self.data, &format!("失效依赖留痕写入失败：{error}"));
                continue;
            }
            wrote = true;
        }
        wrote
    }

    /// Re-evaluate every candidate, rather than blocking independent work behind
    /// a higher-priority job that currently conflicts.
    pub(super) fn schedule(&mut self) {
        use super::jobs::LaunchResult;

        if self.scheduling {
            return;
        }
        self.scheduling = true;
        let reconciled = self.reconcile_running_task_liveness(None, now_ms());
        let settled = self.settle_answered_confirmations();
        // 先放行老 job 已收口的交接卡，再进派发循环：顺序反了就会拿旧正文先跑一步。
        let released = self.release_yielded_cards();
        let traced = self.trace_stale_dependencies();
        self.activate_pending();
        self.expire_verification_repairs(now_ms(), self.verification_repair_timeout_ms());
        self.queue_planned_tasks();
        let mut queue_write_failed = false;
        let mut ordered = self.queued_dispatch_order();
        let mut sequence = self.seq;
        loop {
            let mut dependencies = DependencyStatuses::default();
            let next = ordered.iter().find(|id| {
                self.jobs.get(*id).is_some_and(|job| {
                    job.life == Life::Queued
                        && (!queue_write_failed || interactive(&self.data, job))
                        && self.eligible_if_dependencies(job, || {
                            dependencies.wait(&self.data, &job.depends_on).is_none()
                        })
                })
            });
            let Some(id) = next else { break };
            match self.launch_eligible(id) {
                LaunchResult::Handled => {}
                LaunchResult::Blocked => break,
                LaunchResult::QueueWriteFailed => queue_write_failed = true,
            }
            // A synchronous startup failure can settle a job and submit a follow-up.
            if self.seq != sequence {
                ordered = self.queued_dispatch_order();
                sequence = self.seq;
            }
        }
        let mut dependencies = DependencyStatuses::default();
        let waiting: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && job.receipt_review.is_none())
            .map(|job| {
                use crate::ledger::task::DependencyWait;
                let dependency = match (!job.held)
                    .then(|| dependencies.wait(&self.data, &job.depends_on))
                    .flatten()
                {
                    Some(DependencyWait::Blocked(reason)) => {
                        return (job.id.clone(), format!("已阻塞：{reason}"));
                    }
                    pending => pending,
                };
                let reason = self
                    .waiting_reason_with_dependency(job, || dependency.map(DependencyWait::reason))
                    .unwrap_or_else(|| "等待调度派发".into());
                (
                    job.id.clone(),
                    format!("{} 正在处理（排队中：{reason}）", shown_runner(job)),
                )
            })
            .filter(|(id, status)| self.jobs[id].status != *status)
            .collect();
        let changed = !waiting.is_empty();
        for (id, status) in waiting {
            self.update_status(&id, status);
        }
        self.scheduling = false;
        if self.task_publication_pending.replace(false)
            || changed
            || settled
            || reconciled
            || released
            || traced
        {
            self.publish_tasks();
        }
    }

    fn queued_dispatch_order(&self) -> Vec<String> {
        sorted_queue(
            self.jobs
                .values()
                .filter(|job| job.life == Life::Queued)
                .map(|job| (job.id.as_str(), job.priority, job.seq)),
        )
        .into_iter()
        .map(|(id, _, _)| id.to_owned())
        .collect()
    }
}

/// 本机 OS 登录用户名：CLI、cron 与任务卡记录的提出人常是登录用户（如 sm0397），
/// 而工作区主人记的是人名；同一台机器上这两个名字指同一个人。
pub(super) fn local_os_user() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::task::{TaskRecord, TaskStatus};

    #[test]
    fn send_tab_queue_positions_preserve_priority_fifo_and_tie_break() {
        let ranks = rank_queue([
            ("low", -1, 0),
            ("later", 7, 9),
            ("tie-b", 7, 3),
            ("tie-a", 7, 3),
            ("highest", 8, 15),
        ]);
        for (index, id) in ["highest", "tie-a", "tie-b", "later", "low"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(ranks[id], index as u64 + 1);
        }
    }

    /// 临时目录造卡：只在这里落地，不碰 `~/.rumi`。
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-dependency-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时目录");
        dir
    }

    fn put(data: &Path, id: &str, status: TaskStatus, deleted: bool) {
        let record = TaskRecord {
            id: id.into(),
            title: id.into(),
            status,
            deleted,
            ..Default::default()
        };
        crate::ledger::task::save(data, &record).expect("造卡");
    }

    #[test]
    fn missing_dependency_does_not_block() {
        let data = scratch("missing");
        let deps = vec!["aa000000001-dep".to_string()];
        assert_eq!(
            DependencyStatuses::default().stale(&data, &deps),
            vec![("aa000000001-dep".to_string(), "记录缺失")]
        );
        assert!(blocking_dependency(&data, &deps).is_none());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn deleted_dependency_does_not_block() {
        let data = scratch("deleted");
        put(&data, "aa000000002-dep", TaskStatus::Paused, true);
        let deps = vec!["aa000000002-dep".to_string()];
        assert_eq!(
            DependencyStatuses::default().stale(&data, &deps),
            vec![("aa000000002-dep".to_string(), "已删除")]
        );
        assert!(blocking_dependency(&data, &deps).is_none());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn unfinished_dependency_still_blocks() {
        let data = scratch("unfinished");
        put(&data, "aa000000003-dep", TaskStatus::Paused, false);
        let deps = vec!["aa000000003-dep".to_string()];
        assert!(DependencyStatuses::default().stale(&data, &deps).is_empty());
        assert_eq!(
            blocking_dependency(&data, &deps),
            Some("等待依赖 aa000000003-dep（paused）".into())
        );
        // 失效项夹在中间：跳过后仍按原顺序拦第一个真该等的。
        let mixed = vec![
            "aa000000004-gone".to_string(),
            "aa000000003-dep".to_string(),
        ];
        assert_eq!(
            blocking_dependency(&data, &mixed),
            Some("等待依赖 aa000000003-dep（paused）".into())
        );
        put(&data, "aa000000005-done", TaskStatus::Done, false);
        assert!(blocking_dependency(&data, &["aa000000005-done".to_string()]).is_none());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn unsuccessful_terminal_dependency_blocks_instead_of_waiting() {
        use crate::ledger::task::{
            self, dependency_wait, projected, view, DependencyWait, TaskSource,
        };

        let data = scratch("terminal");
        let active = "aa000000001-active";
        let dependency = "aa000000002-dep";
        let id = "aa000000003-card";
        put(&data, active, TaskStatus::Running, false);
        let card = TaskRecord {
            id: id.into(),
            title: id.into(),
            goal: "核验依赖阻塞".into(),
            scope: "room".into(),
            source: TaskSource {
                from: "owner".into(),
                ..Default::default()
            },
            dispatch_id: id.into(),
            status: TaskStatus::Queued,
            depends_on: vec![active.into(), dependency.into()],
            ..Default::default()
        };
        let legacy = TaskRecord {
            id: "aa000000004-legacy".into(),
            dispatch_id: String::new(),
            ..card.clone()
        };
        task::save(&data, &card).unwrap();
        task::save(&data, &legacy).unwrap();
        for status in [
            TaskStatus::NotExecuted,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            put(&data, dependency, status, false);
            let Some(DependencyWait::Blocked(reason)) = dependency_wait(&data, &card.depends_on)
            else {
                panic!("terminal prerequisite must take precedence over an active one");
            };
            assert!(reason.contains(dependency) && reason.contains(status.as_str()));
            let listed = task::list(&data);
            let board = view(&data, &[], "owner");
            for id in [&card.id, &legacy.id] {
                let shown = projected(&data, id).unwrap();
                assert_eq!(shown.status, TaskStatus::Blocked);
                assert_eq!(shown.result, reason);
                let listed = listed.iter().find(|record| &record.id == id).unwrap();
                assert_eq!(listed.status, shown.status);
                assert_eq!(listed.result, shown.result);
                let row = board.iter().find(|row| &row.id == id).unwrap();
                assert_eq!(row.status, "blocked");
                assert_eq!(row.result, reason);
                assert_eq!(task::load(&data, id).unwrap().status, TaskStatus::Queued);
            }
        }
        put(&data, dependency, TaskStatus::Done, false);
        assert!(matches!(
            dependency_wait(&data, &card.depends_on),
            Some(DependencyWait::Pending(_))
        ));
        let board = view(&data, &[], "owner");
        for id in [&card.id, &legacy.id] {
            let shown = projected(&data, id).unwrap();
            assert_eq!(shown.status, TaskStatus::Queued);
            assert_eq!(shown.result, format!("等待依赖 {active}（running）"));
            let row = board.iter().find(|row| &row.id == id).unwrap();
            assert_eq!(row.status, "queued");
            assert_eq!(row.result, shown.result);
        }
        put(&data, active, TaskStatus::Done, false);
        let mut waiting = task::load(&data, id).unwrap();
        waiting.result = format!("等待依赖 {active}（running）");
        task::save(&data, &waiting).unwrap();
        let started = task::on_job(
            &data,
            &task::JobEvent {
                id,
                phase: "inflight",
                kind: "task",
                scope: "room",
                from: "owner",
                runner: "worker",
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(started.status, TaskStatus::Running);
        assert!(started.result.is_empty());
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn waiting_card_can_clear_dependencies() {
        // 等依赖、等槽位的 job 是 Queued：清 depends_on 直接放行。
        assert!(!blocks_task_update(false, true, Life::Queued, false));
        assert!(!blocks_task_update(false, true, Life::Queued, true));
        // 已在跑工具轮次：照原文拒，不因这次收窄放宽。
        assert!(blocks_task_update(false, true, Life::Inflight, true));
        // 资源的旧口径不动：只要已派发就拒。
        assert!(blocks_task_update(true, false, Life::Inflight, false));
        assert!(blocks_task_update(true, true, Life::Inflight, false));
    }

    fn acceptance_record(status: TaskStatus) -> TaskRecord {
        TaskRecord {
            id: "1a24bd6a5ca-35".into(),
            title: "补写验收".into(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn planned_queued_and_paused_cards_take_acceptance_update() {
        for status in [TaskStatus::Planned, TaskStatus::Queued, TaskStatus::Paused] {
            let mut rec = acceptance_record(status);
            let stale =
                apply_acceptance_update(&mut rec, vec![" 收尾贴证据 ".into(), "跑单测".into()])
                    .expect("可直接补写验收");
            assert_eq!(rec.acceptance, ["收尾贴证据", "跑单测"]);
            assert_eq!(rec.status, status);
            assert!(!stale, "没有旧结论就不用标 stale");
            assert!(!rec.acceptance_stale);
        }
    }

    #[test]
    fn running_or_closed_card_rejects_acceptance_update() {
        for status in [TaskStatus::Running, TaskStatus::Done, TaskStatus::Cancelled] {
            let mut rec = acceptance_record(status);
            let error = apply_acceptance_update(&mut rec, vec!["一条".into()])
                .expect_err("执行中或已结案该拒");
            assert!(error.contains("不能改验收项"), "{status:?}: {error}");
            assert!(rec.acceptance.is_empty(), "被拒不该写进去");
        }
    }

    #[test]
    fn queued_card_with_current_delivery_still_requires_pausing() {
        let mut rec = acceptance_record(TaskStatus::Queued);
        rec.dispatch_id = "current".into();
        rec.delivery_dispatch_id = rec.dispatch_id.clone();
        rec.delivery_job = rec.id.clone();
        rec.delivery_result = "已交付".into();
        let error = apply_acceptance_update(&mut rec, vec!["新一条".into()]).unwrap_err();
        assert!(error.contains("已有本轮交付"), "{error}");
        assert!(rec.acceptance.is_empty());
    }

    #[test]
    fn acceptance_update_rejects_dirty_items() {
        let mut rec = acceptance_record(TaskStatus::Paused);
        let over: Vec<String> = (1..=6).map(|i| format!("第 {i} 条")).collect();
        let error = apply_acceptance_update(&mut rec, over).expect_err("超限该拒");
        assert!(error.contains("超过上限 5"), "{error}");
        let error = apply_acceptance_update(&mut rec, vec!["  ".into()]).expect_err("空串该拒");
        assert!(error.contains("不能为空串"), "{error}");
        let error = apply_acceptance_update(&mut rec, vec!["重复".into(), " 重复 ".into()])
            .expect_err("重复该拒");
        assert!(error.contains("验收项重复"), "{error}");
        assert!(rec.acceptance.is_empty(), "三次被拒都不该落库");
    }

    #[test]
    fn acceptance_update_marks_stale_when_results_exist() {
        let mut rec = acceptance_record(TaskStatus::Paused);
        rec.acceptance_result = vec![rumi_core::protocol::AcceptanceResult {
            text: "旧结论".into(),
            result: "pass".into(),
            evidence: "旧证据".into(),
            step: 0,
        }];
        let stale = apply_acceptance_update(&mut rec, vec!["新一条".into()]).expect("可补");
        assert!(stale);
        assert!(rec.acceptance_stale, "旧结论还在就得标 stale");
        assert_eq!(rec.acceptance_result.len(), 1, "旧结论不清空");
    }
}
