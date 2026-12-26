//! One conversation lane and non-preemptive background lanes per execution node.
//! 对话 lane 不设容量上限：房间对话不等执行位，也不被后台任务占位；
//! 同一会话内仍按顺序串行，后台结果只投递进对话，不占对话资源。
//! 后台槽上限的解析在 crate::limits：`{data}/execution-nodes.json` 的 default / nodes / cron。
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

/// 只改依赖时，已派发的 job 不会再读它，但工具执行中的 job 仍保持原门禁。
fn blocks_task_update(resources: bool, depends_on: bool, life: Life, tool_wait: bool) -> bool {
    if resources {
        return life == Life::Inflight;
    }
    depends_on && life == Life::Inflight && tool_wait
}

pub(super) fn load_queue(data: &Path) -> std::io::Result<HashMap<String, Job>> {
    use crate::ledger::task;

    #[derive(Deserialize)]
    struct SavedJob {
        #[serde(flatten)]
        job: Job,
        /// 旧自动复审队列项：链路已删，读入即弃。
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
    for SavedJob { job, review_of } in jobs {
        if job.life != Life::Queued || interactive(data, &job) || !ids.insert(job.id.clone()) {
            return Err(std::io::Error::other("待处理队列快照无效"));
        }
        if !review_of.is_empty() {
            crate::log_err(data, &format!("跳过已退役的自动复审队列项：{}", job.id));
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
            let Some(card) = card.filter(|card| {
                card.dispatch_id.is_empty() || card.dispatch_id == job.dispatch_id
            }) else {
                crate::log_err(data, &format!("跳过未持久化或已失效的派单批次：{}", job.id));
                continue;
            };
            // A stale queue can still name the current batch after its receipt was saved.
            if card.deleted
                || card.closed_off()
                || (card.status.is_execution_terminal() && card.jobs.last() == Some(&job.id))
                || (card.has_delivery() && card.delivery_job == job.id)
            {
                crate::log_err(data, &format!("跳过任务卡已收口的排队记录：{}", job.id));
                continue;
            }
        }
        queue.insert(job.id.clone(), job);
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
            !record.deleted && !record.pending.is_empty()
        });
        if snapshots.is_empty() {
            return;
        }
        for snapshot in snapshots {
            let Some(mut record) = crate::ledger::task::load(&self.data, &snapshot.id) else {
                self.review_error(&snapshot.source.from, "续派任务记录无法读取");
                continue;
            };
            let Some(pending) = record.pending.first().cloned() else {
                continue;
            };
            if pending.ready_at_ms > 0 && now_ms() < pending.ready_at_ms {
                continue;
            }
            // A queued job may already be durable when consuming its task todo failed.
            let remove = if record.deleted {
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
            if record.pause_req
                || self.jobs.values().any(|job| {
                !interactive(&self.data, job)
                    && crate::ledger::task::owner(&self.data, &job.id).as_deref()
                        == Some(&record.id)
            }) {
                continue;
            }
            let runner =
                pinned_runner_parts(&pending.runner, &record.execution_device, pending.rumi);
            if self.runner_host(&runner).is_none()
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
            flags.agent_driver = record.agent_driver.clone();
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
                    Scope::Room,
                    &record.source.from,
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

    /// 到期续跑挂有通用异步复查信息（`TaskRecord.deferred`）的同一张卡。
    ///
    /// 等待期间不占执行槽、不驻留 job；到点或超过次数/截止时把同一张任务卡作为
    /// 续跑任务重新入队，任务仍只走原有 todo/doing/done 与来源回包链路。
    pub(super) fn activate_deferred(&mut self, now: u64) -> bool {
        use crate::ledger::task::TaskStatus;
        let snapshots = crate::ledger::task::matching(&self.data, |record| {
            !record.deleted
                && record.status != TaskStatus::Done
                && record.deferred.is_some()
        });
        let mut changed = false;
        for snapshot in snapshots {
            let Some(record) = crate::ledger::task::load(&self.data, &snapshot.id) else {
                continue;
            };
            let Some(deferred) = record.deferred.clone() else {
                continue;
            };
            if record.pause_req || record.status == TaskStatus::Done {
                continue;
            }
            let deadline_reached = deferred.deadline_reached(now);
            if !deadline_reached && now < deferred.next_check_at_ms {
                continue;
            }
            if self.jobs.values().any(|job| {
                !interactive(&self.data, job)
                    && crate::ledger::task::owner(&self.data, &job.id).as_deref()
                        == Some(record.id.as_str())
            }) {
                continue;
            }
            let next_attempt = deferred.attempts.saturating_add(1);
            let final_round = deadline_reached || deferred.max_checks_reached(next_attempt);
            if !final_round
                && crate::agent::rig_rmcp::task_probe_configured(&self.data, &deferred.check_tool)
            {
                if self.pending_deferred_probes.contains(&record.id) {
                    continue;
                }
                let task_id = record.id.clone();
                let tool = deferred.check_tool.clone();
                let args = deferred.check_args.clone();
                let data = self.data.clone();
                let tx = self.local_job_tx.clone();
                self.pending_deferred_probes.insert(task_id.clone());
                tokio::spawn(async move {
                    let result = crate::agent::rig_rmcp::probe_task_tool(&data, &tool, &args).await;
                    let _ = tx.send(LocalJobEvent::DeferredProbe { task_id, result });
                });
                continue;
            }
            let woke = self.wake_deferred(&record, deferred, next_attempt, final_round, None, now);
            if woke {
                changed = true;
            } else {
                // 以前这里一 return false 就静默 continue：复查到期却一直不跑也没人知道。
                // 现在把「派不出去」记在卡上，积到一定次数/时长由停住报警报出去。
                self.note_deferred_dispatch_failure(&record.id, now);
            }
        }
        changed
    }

    /// 复查到期却没派出去（执行端不可达 / 入队失败）：记在 `deferred` 上供停住报警判定。
    fn note_deferred_dispatch_failure(&mut self, task_id: &str, now: u64) {
        use crate::ledger::task;
        let Some(mut record) = task::load(&self.data, task_id) else {
            return;
        };
        let Some(mut deferred) = record.deferred.clone() else {
            return;
        };
        let first = deferred.dispatch_fail_streak == 0;
        deferred.note_dispatch_failure(now);
        let streak = deferred.dispatch_fail_streak;
        record.deferred = Some(deferred);
        record.updated_ms = now;
        if let Err(error) = task::save(&self.data, &record) {
            crate::log_err(&self.data, &format!("复查派发失败记账失败 {task_id}：{error}"));
            return;
        }
        if first || streak % 20 == 0 {
            task::append_log(
                &self.data,
                task_id,
                "deferred_dispatch_failed",
                None,
                "",
                &format!("复查到期派不出去（连续 {streak} 次）"),
            );
        }
    }

    /// 收到一次无模型探测的结果：只沿同一张卡处理，不新建任务或状态。
    pub(super) fn finish_deferred_probe(&mut self, task_id: String, result: Result<String, String>) {
        use crate::ledger::task::{self, TaskStatus};
        self.pending_deferred_probes.remove(&task_id);
        let now = now_ms();
        let Some(mut record) = task::load(&self.data, &task_id) else {
            return;
        };
        if record.deleted || record.pause_req || record.status == TaskStatus::Done {
            return;
        }
        let Some(mut deferred) = record.deferred.clone() else {
            return;
        };
        // 探测在途时模型/用户已续约到未来：这次旧结果不能抢跑。
        if now < deferred.next_check_at_ms && !deferred.deadline_reached(now) {
            return;
        }
        if self.jobs.values().any(|job| {
            !interactive(&self.data, job)
                && task::owner(&self.data, &job.id).as_deref() == Some(task_id.as_str())
        }) {
            return;
        }
        let next_attempt = deferred.attempts.saturating_add(1);
        let final_round = deferred.deadline_reached(now) || deferred.max_checks_reached(next_attempt);
        match result {
            Ok(raw) => {
                let fingerprint = crate::sha256_hex(raw.as_bytes());
                let unchanged = deferred.probe_fingerprint.as_deref() == Some(fingerprint.as_str());
                deferred.probe_fingerprint = Some(fingerprint);
                deferred.last_probe_at_ms = Some(now);
                if unchanged && !final_round {
                    deferred.attempts = next_attempt;
                    deferred.next_check_at_ms = now.saturating_add(deferred.interval_ms);
                    record.deferred = Some(deferred.clone());
                    record.updated_ms = now;
                    if let Err(error) = task::save(&self.data, &record) {
                        crate::log_err(&self.data, &format!("自动探测顺延保存失败 {task_id}：{error}"));
                        return;
                    }
                    task::append_log(
                        &self.data,
                        &task_id,
                        "probe_unchanged",
                        None,
                        "",
                        &format!("只读探测无变化，顺延到 {}", deferred.next_check_at_ms),
                    );
                    self.publish_tasks();
                    return;
                }
                // 首次建基线、发生变化或到达边界：沿用原模型续跑，仅多带一份新的观测。
                let _ = self.wake_deferred(&record, deferred, next_attempt, final_round, Some(now), now);
            }
            Err(error) => {
                // 探测失败不跳过：交回原模型判断（fail-open），不让工具故障造成静默漏事件。
                crate::log_err(&self.data, &format!("自动探测失败 {task_id}：{error}"));
                task::append_log(&self.data, &task_id, "probe_error", None, "", &error);
                let _ = self.wake_deferred(&record, deferred, next_attempt, final_round, None, now);
            }
        }
    }

    /// 把同一张 `deferred` 卡续成普通任务 job。调用前已完成「无变化顺延/不需要探测」
    /// 的门槛；这里只负责原协议里的入队和下一轮 bookkeeping。
    fn wake_deferred(
        &mut self,
        record: &crate::ledger::task::TaskRecord,
        deferred: crate::ledger::task::DeferredFollowUp,
        next_attempt: u32,
        final_round: bool,
        probed_at: Option<u64>,
        now: u64,
    ) -> bool {
        let asker = if record.source.from.trim().is_empty() {
            rumi_core::protocol::DEFAULT_SOURCE.to_string()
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
            return false;
        }
        let text = crate::ledger::task::check_prompt(record, &deferred, final_round);
        let parent = record.jobs.last().cloned().unwrap_or_default();
        let mut flags = AskFlags::task(None);
        flags.parent = parent;
        flags.task = true;
        flags.managed = true;
        flags.goal = Some(record.goal.clone());
        flags.agent_driver = record.agent_driver.clone();
        flags.priority = record.priority;
        flags.resources = record.resources.clone();
        flags.depends_on = record.depends_on.clone();
        flags.edit = self.edit_granted(&asker, &runner);
        if self
            .assign(&runner, Scope::Room, &asker, text, flags)
            .is_none()
        {
            return false;
        }
        let Some(mut current) = crate::ledger::task::load(&self.data, &record.id) else {
            return false;
        };
        if let Some(mut current_deferred) = current.deferred.clone() {
            if final_round {
                current.deferred = None;
            } else {
                current_deferred.attempts = next_attempt;
                current_deferred.next_check_at_ms = now.saturating_add(current_deferred.interval_ms);
                // 派发成功就把「一直派不出去」的记录清掉，停住报警随之解除。
                current_deferred.clear_dispatch_failure();
                if let Some(at) = probed_at {
                    current_deferred.probe_fingerprint = deferred.probe_fingerprint.clone();
                    current_deferred.last_probe_at_ms = Some(at);
                }
                current.deferred = Some(current_deferred);
            }
            current.updated_ms = now;
            if let Err(error) = crate::ledger::task::save(&self.data, &current) {
                crate::log_err(&self.data, &format!("异步复查推进失败 {}：{error}", record.id));
                return false;
            }
            return true;
        }
        false
    }

    /// 待开始的卡自动进排队：口径是「所有待开始任务都可以进入排队」。
    ///
    /// 这里只负责把卡变成一条真实的 job。依赖未完成、席位不足都由
    /// `waiting_reason` 在队列里拦，不在这里各自重写一遍，避免两处口径打架。
    pub(super) fn queue_planned_tasks(&mut self) {
        use crate::ledger::task::{self, TaskStatus};
        let planned = task::matching(&self.data, |record| {
            !record.deleted
                && record.status == TaskStatus::Todo
                && !record.pause_req
                && record.deferred.is_none()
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
            // 上一轮已执行收口（失败/停止/完成）的卡不自动重派：三态下它们回 todo
            // 只是「仍待处理」，重派须显式 start/resume 或改派，避免失败无限重试。
            let last_phase = rows
                .iter()
                .filter(|row| record.jobs.iter().any(|job| job == &row.id))
                .max_by_key(|row| row.updated_ms)
                .map(|row| row.phase.as_str());
            if last_phase.is_some_and(|phase| !crate::ledger::is_unfinished_task_phase(phase)) {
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
            let scope = Scope::Room;
            let _ = &origin;
            let mut flags = AskFlags::task(None);
            flags.parent = parent;
            flags.task = true;
            flags.managed = true;
            flags.goal = Some(record.goal.clone());
            flags.agent_driver = record.agent_driver.clone();
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            flags.edit = self.edit_granted(&asker, &runner);
            let text = crate::ledger::control::resume_prompt(&record.id, &record.goal, "", None);
            if self
                .assign(&runner, scope, &asker, text, flags)
                .is_none()
            {
                continue;
            }
            if let Some(mut current) = task::load(&self.data, &record.id) {
                if current.status == TaskStatus::Todo {
                    current.result = format!("自动排队：待开始卡片已进入执行队列（{runner}）");
                    current.updated_ms = rumi_core::protocol::now_ms();
                    if let Err(error) = task::save(&self.data, &current) {
                        self.review_error(&asker, &format!("待开始卡片入队状态保存失败：{error}"));
                    }
                }
            }
        }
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
    ) -> Result<(), String> {
        let schedule_updated = priority.is_some() || resources.is_some() || depends_on.is_some();
        if !schedule_updated {
            return Err("缺少优先级、资源或依赖更新".into());
        }
        let rows = crate::ledger::query(
            &self.data,
            &crate::ledger::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let canonical = crate::task_ops::resolve_task_id(&self.data, id);
        let task = crate::ledger::task::view_with_deleted(&self.data, &rows, who)
            .into_iter()
            .find(|task| {
                canonical.as_deref() == Some(task.id.as_str())
                    || task.id == id
                    || task.job_id == id
                    || task.jobs.iter().any(|job| job == id)
            })
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let mut record = crate::ledger::task::load(&self.data, &task.id).ok_or("任务记录不存在")?;
        // 软删卡与旧记录的 source.from 常为空串：不拦，否则这类卡永远改不动；
        // 有提出人的卡仍只允许本人改。
        if !record.source.from.trim().is_empty() && record.source.from != who {
            return Err("只能更新自己提出的任务".into());
        }
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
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
        let originals: Vec<_> = self
            .jobs
            .values()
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
        crate::ledger::task::append_log(&self.data, &task.id, "schedule:update", None, &task.job_id, who);
        self.schedule();
        self.publish_tasks();
        Ok(())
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
    }

    #[cfg(test)]
    pub(super) fn eligible(&self, job: &Job) -> bool {
        self.eligible_if_dependencies(job, || {
            blocking_dependency(&self.data, &job.depends_on).is_none()
        })
    }

    fn eligible_if_dependencies(&self, job: &Job, ready: impl FnOnce() -> bool) -> bool {
        !job.held && ready() && self.waiting_reason_with_dependency(job, || None).is_none()
    }

    pub(super) fn blocked_dependency(&self, job: &Job) -> Option<String> {
        crate::ledger::task::dependency_wait(&self.data, &job.depends_on)
            .map(crate::ledger::task::DependencyWait::reason)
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
                return Some("等待合并来源任务结束或续派待办处理".into());
            }
        }
        if let Some(reason) = dependency() {
            return Some(reason);
        }
        let runner = &shown_runner(job);
        let host = self.runner_host_for_job(job);
        if host.is_none() {
            if self.has_local_turn_manifest(runner) {
                return Some("等待执行，将自动开始".into());
            }
            if self.runner_host(runner).is_some() && self.execution_job_host(job).is_none() {
                return Some("等待执行，将自动开始".into());
            }
            if self.assignee_missing(runner) {
                return Some(crate::ledger::task::MISSING_ASSIGNEE.to_string());
            }
            return Some("等待执行，将自动开始".into());
        }
        // 交互 lane 只看有没有卡：有卡就排卡，没卡才算一场对话。
        let foreground = interactive(&self.data, job);
        let active: Vec<_> = self
            .jobs
            .values()
            .filter(|other| other.id != job.id && other.life == Life::Inflight)
            .collect();
        if foreground {
            if let Some(current) = self.running_session_job(
                &job.runner,
                job.scope,
                &job.asker,
                Some(&job.id),
            ) {
                return Some(format!("等待同一会话 {} 收口", current.id));
            }
            // 对话 lane 不等执行位、不设并发限额：别的对话与后台任务都不挡房间对话。
            // 同一会话的先后仍由上面的 running_session_job 串行保证。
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
            return Some(format!("等待任务 {}（任务链或资源冲突）", other.id));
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
                    .map(|other| format!("{}（{}）", other.id, public_runner(other)))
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
        let traced = self.trace_stale_dependencies();
        self.activate_pending();
        let deferred = self.activate_deferred(now_ms());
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
            .filter(|job| job.life == Life::Queued)
            .map(|job| {
                let dependency = (!job.held)
                    .then(|| dependencies.wait(&self.data, &job.depends_on))
                    .flatten();
                let reason = self
                    .waiting_reason_with_dependency(job, || {
                        dependency.map(crate::ledger::task::DependencyWait::reason)
                    })
                    .unwrap_or_else(|| "等待调度派发".into());
                // 排队细节沉入后台：状态行只说在做。
                let _ = reason;
                (job.id.clone(), format!("{} 正在处理", public_runner(job)))
            })
            .filter(|(id, status)| self.jobs[id].status != *status)
            .collect();
        let changed = !waiting.is_empty();
        for (id, status) in waiting {
            self.update_status(&id, status);
        }
        // 停住报警扫一遍：这一轮已经派完，谁还没人管、复查还派不出去现在就看得出来了。
        self.alarm_scan(now_ms());
        self.scheduling = false;
        if self.task_publication_pending.replace(false)
            || changed
            || reconciled
            || traced
            || deferred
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
        put(&data, "aa000000002-dep", TaskStatus::Todo, true);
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
        put(&data, "aa000000003-dep", TaskStatus::Todo, false);
        let deps = vec!["aa000000003-dep".to_string()];
        assert!(DependencyStatuses::default().stale(&data, &deps).is_empty());
        assert_eq!(
            blocking_dependency(&data, &deps),
            Some("等待依赖 aa000000003-dep（todo）".into())
        );
        // 失效项夹在中间：跳过后仍按原顺序拦第一个真该等的。
        let mixed = vec![
            "aa000000004-gone".to_string(),
            "aa000000003-dep".to_string(),
        ];
        assert_eq!(
            blocking_dependency(&data, &mixed),
            Some("等待依赖 aa000000003-dep（todo）".into())
        );
        put(&data, "aa000000005-done", TaskStatus::Done, false);
        assert!(blocking_dependency(&data, &["aa000000005-done".to_string()]).is_none());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn three_state_dependency_waits_until_done() {
        use crate::ledger::task::{dependency_wait, DependencyWait};

        let data = scratch("three-state");
        let dependency = "aa000000002-dep";
        let deps = vec![dependency.to_string()];
        // 三态下前置未 done 一律等待，不再有「前置失败阻塞」细分。
        for status in [TaskStatus::Todo, TaskStatus::Doing] {
            put(&data, dependency, status, false);
            let Some(DependencyWait::Pending(reason)) = dependency_wait(&data, &deps) else {
                panic!("unfinished prerequisite must wait");
            };
            assert!(reason.contains(dependency) && reason.contains(status.as_str()));
        }
        put(&data, dependency, TaskStatus::Done, false);
        assert!(dependency_wait(&data, &deps).is_none());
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
}
