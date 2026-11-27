//! One conversation lane and non-preemptive background lanes per execution node.
//! Optional `execution-nodes.json`: {"default":3,"nodes":{"owner/device":2}}.
//! Missing limits use BACKGROUND_SLOTS; invalid or zero limits stop dispatch.

use super::*;

pub(super) fn spawn_freshness(inner: &Arc<Mutex<Inner>>, cwd: PathBuf) {
    let weak = Arc::downgrade(inner);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(hub) = weak.upgrade() else { break };
            let repo = cwd.clone();
            let result = tokio::task::spawn_blocking(move || {
                let repo = crate::client::device::resolved_update_repo(&repo);
                crate::client::device::origin_main_sha(&repo)
            })
            .await;
            let mut hub = hub.lock().await;
            match result {
                Ok(Ok(sha)) => hub.apply_freshness(&sha),
                error => {
                    let error = match error {
                        Ok(Err(error)) => error,
                        Err(error) => error.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    crate::log_err(&hub.data, &format!("自动保鲜：{error}"));
                }
            }
        }
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeLimits {
    default: Option<usize>,
    #[serde(default)]
    nodes: HashMap<String, usize>,
}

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

pub(super) fn is_rumi_repo_edit_request(text: &str) -> bool {
    matches!(
        crate::agent::intent::parse(text),
        crate::agent::intent::Intent::Edit
    )
}

pub(super) fn load_queue(data: &Path) -> std::io::Result<HashMap<String, Job>> {
    let path = data.join("log/queue.json");
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let jobs: Vec<Job> = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    let mut queue = HashMap::new();
    for job in jobs {
        if job.life != Life::Queued || job.foreground || job.chat || queue.contains_key(&job.id) {
            return Err(std::io::Error::other("待处理队列快照无效"));
        }
        if crate::jobs::task::owner(data, &job.id)
            .and_then(|id| crate::jobs::task::load(data, &id))
            .is_some_and(|record| crate::jobs::task::answer_withdrawn(&record, &job.submission_id))
        {
            continue;
        }
        queue.insert(job.id.clone(), job);
    }
    Ok(queue)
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
                    && !job.foreground
                    && !job.chat
                    && self.execution_node(&job.host) == node
            })
            .count()
    }

    pub(super) fn node_background_limit(&self, host: &str) -> Result<usize, String> {
        let path = self.data.join("execution-nodes.json");
        let limits = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<NodeLimits>(&bytes)
                .map_err(|error| format!("节点执行位配置无效：{error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(rumi_core::protocol::BACKGROUND_SLOTS);
            }
            Err(error) => return Err(format!("节点执行位配置无法读取：{error}")),
        };
        if limits.default == Some(0) || limits.nodes.values().any(|limit| *limit == 0) {
            return Err("节点执行位配置必须大于零".into());
        }
        Ok(limits
            .nodes
            .get(&self.execution_node(host))
            .copied()
            .or(limits.default)
            .unwrap_or(rumi_core::protocol::BACKGROUND_SLOTS))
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
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let visible: HashSet<_> = crate::jobs::task::view(&self.data, &rows, who)
            .into_iter()
            .map(|task| task.id)
            .collect();
        let records: HashMap<_, _> = crate::jobs::task::list(&self.data)
            .into_iter()
            .filter(|record| visible.contains(&record.id))
            .map(|record| (record.id.clone(), record))
            .collect();
        dependencies.sort();
        dependencies.dedup();
        let mut visited = HashSet::new();
        let mut active = HashSet::new();
        let mut stack: Vec<_> = dependencies.iter().cloned().map(|id| (id, false)).collect();
        while let Some((dependency, exiting)) = stack.pop() {
            if exiting {
                active.remove(&dependency);
                visited.insert(dependency);
                continue;
            }
            if dependency == id || active.contains(&dependency) {
                return Err("任务依赖不能引用自身或形成循环".into());
            }
            if visited.contains(&dependency) {
                continue;
            }
            let record = records
                .get(&dependency)
                .ok_or("依赖任务不存在或不可见；请指定完整任务 id")?;
            active.insert(dependency.clone());
            stack.push((dependency, true));
            stack.extend(record.depends_on.iter().cloned().map(|id| (id, false)));
        }
        Ok(dependencies)
    }

    fn activate_pending(&mut self) {
        let snapshots = crate::jobs::task::matching(&self.data, |record| {
            !record.deleted && !record.pending.is_empty()
        });
        if !snapshots.iter().any(|record| !record.pending.is_empty()) {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        for snapshot in snapshots {
            let Some(mut record) = crate::jobs::task::load(&self.data, &snapshot.id) else {
                self.review_error(&snapshot.source.from, "续派任务记录无法读取");
                continue;
            };
            let Some(pending) = record.pending.first().cloned() else {
                continue;
            };
            if pending.ready_at_ms > 0 && now_ms() < pending.ready_at_ms {
                continue;
            }
            if crate::jobs::task::answer_withdrawn(&record, &pending.submission_id) {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("撤回待办清理失败：{error}"));
                }
                continue;
            }
            if record
                .confirmation
                .as_ref()
                .and_then(|confirmation| confirmation.answer.as_ref())
                .is_some_and(|answer| answer.submission_id == pending.submission_id)
                && rows.iter().any(|row| {
                    row.submission_id == pending.submission_id
                        && row.parent == pending.parent
                        && row.runner == pending.runner
                        && row.task == pending.text
                })
            {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(
                        &record.source.from,
                        &format!("确认续派待办消费失败：{error}"),
                    );
                }
                continue;
            }
            if record.deleted || record.status == crate::jobs::task::TaskStatus::Cancelled {
                record.pending.clear();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("清空续派待办失败：{error}"));
                }
                continue;
            }
            // A queued job may already be durable when consuming its task todo failed.
            if self.jobs.values().any(|job| {
                job.parent == pending.parent
                    && job.runner == pending.runner
                    && job.iter == pending.iter
                    && job.text == pending.text
            }) {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("续派待办确认失败：{error}"));
                }
                continue;
            }
            if record.pending.is_empty()
                || matches!(
                    record.status,
                    crate::jobs::task::TaskStatus::Paused
                        | crate::jobs::task::TaskStatus::Blocked
                        | crate::jobs::task::TaskStatus::Cancelled
                )
                || self.jobs.values().any(|job| {
                    !job.foreground
                        && !job.chat
                        && crate::jobs::task::owner(&self.data, &job.id).as_deref()
                            == Some(&record.id)
                })
            {
                continue;
            }
            let waiting_again = record.confirmation.as_ref().is_some_and(|confirmation| {
                confirmation.question.title == "离线排队超时"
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
            flags.iter = pending.iter;
            flags.loop_on = pending.loop_on;
            flags.relay_path = pending.relay_path.clone();
            flags.edit = pending.edit;
            flags.rumi = pending.rumi;
            flags.review_of = pending.review_of.clone();
            flags.submission_id = pending.submission_id.clone();
            flags.goal = Some(record.goal.clone());
            flags.task = true;
            flags.managed = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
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
                if let Some(mut current) = crate::jobs::task::load(&self.data, &record.id) {
                    if current.pending.first() == Some(&pending) {
                        current.pending.remove(0);
                    }
                    if let Err(error) = crate::jobs::task::save(&self.data, &current) {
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

    pub(super) fn settle_answered_confirmations(&mut self) -> bool {
        use crate::jobs::{control, task};
        crate::jobs::enable_cache(&self.data);
        let records = task::matching(&self.data, |record| {
            !record.deleted
                && (matches!(
                    record.status,
                    task::TaskStatus::Blocked | task::TaskStatus::Planned
                ) || (record.status == task::TaskStatus::Queued && record.pending.is_empty()))
                && record.confirmation.as_ref().is_some_and(|confirmation| {
                    confirmation.answer.is_some() && !confirmation.withdrawn
                })
                && !self.jobs.values().any(|job| {
                    !job.foreground
                        && !job.chat
                        && job.review_of.is_empty()
                        && task::owner(&self.data, &job.id).as_deref() == Some(&record.id)
                })
        });
        if records.is_empty() {
            return false;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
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
        let mut jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat)
            .collect();
        jobs.sort_by_key(|job| job.seq);
        let write = || -> std::io::Result<()> {
            let dir = self.data.join("log");
            std::fs::create_dir_all(&dir)?;
            let bytes = serde_json::to_vec(&jobs).map_err(std::io::Error::other)?;
            let tmp = dir.join("queue.json.tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(tmp, dir.join("queue.json"))
        };
        write().map_err(|error| {
            let message = format!("待处理队列保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })
    }
}

impl Inner {
    pub(super) fn queue_order(&self, id: &str) -> u64 {
        let mut pending: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && !job.foreground
                    && !job.chat
                    && !job.held
                    && job.aide_wait.is_none()
            })
            .collect();
        pending.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then(a.seq.cmp(&b.seq))
                .then(a.id.cmp(&b.id))
        });
        pending
            .iter()
            .position(|job| job.id == id)
            .map_or(0, |i| i as u64 + 1)
    }

    pub(super) fn update_task(
        &mut self,
        who: &str,
        id: &str,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
    ) -> Result<(), String> {
        if priority.is_none() && resources.is_none() && depends_on.is_none() {
            return Err("缺少优先级、资源或依赖更新".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let task = crate::jobs::task::view(&self.data, &rows, who)
            .into_iter()
            .find(|task| task.id == id || task.job_id == id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let mut record = crate::jobs::task::load(&self.data, &task.id).ok_or("任务记录不存在")?;
        if record.source.from != who {
            return Err("只能更新自己提出的任务".into());
        }
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let old_job = live.as_ref().and_then(|id| self.jobs.get(id)).cloned();
        if (resources.is_some() || depends_on.is_some())
            && old_job
                .as_ref()
                .is_some_and(|job| job.life == Life::Inflight)
        {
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
                        || crate::jobs::task::owner(&self.data, &job.id).as_deref()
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
        if let Err(error) = self.save_queue() {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            return Err(error);
        }
        if let Err(error) = crate::jobs::task::save(&self.data, &record) {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            self.save_queue()?;
            return Err(format!("任务调度信息保存失败：{error}"));
        }
        crate::jobs::task::append_log(
            &self.data,
            &task.id,
            "schedule:update",
            None,
            &task.job_id,
            who,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn task_job(&self, id: &str) -> Result<Option<String>, String> {
        if self
            .jobs
            .get(id)
            .is_some_and(|job| !job.foreground && !job.chat)
        {
            return Ok(Some(id.into()));
        }
        let mut jobs = self.jobs.values().filter(|job| {
            !job.foreground
                && !job.chat
                && (job.id == id
                    || crate::jobs::task::owner(&self.data, &job.id).as_deref() == Some(id))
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
            crate::jobs::task::owner(&self.data, &job.id).unwrap_or_else(|| job.id.clone())
        };
        let (a, b) = (root(left), root(right));
        if a == b
            || crate::jobs::task::merge_sources(&self.data, &a).contains(&b)
            || crate::jobs::task::merge_sources(&self.data, &b).contains(&a)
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
        self.waiting_reason(job).is_none()
    }

    pub(super) fn waiting_reason(&self, job: &Job) -> Option<String> {
        if job.held {
            return Some("已暂停，等待显式继续".into());
        }
        if let Some(id) = crate::jobs::task::owner(&self.data, &job.id) {
            let sources = crate::jobs::task::merge_sources(&self.data, &id);
            if !sources.is_empty()
                && (self.jobs.values().any(|other| {
                    sources.contains(&other.id)
                        || crate::jobs::task::owner(&self.data, &other.id)
                            .is_some_and(|id| sources.contains(&id))
                }) || sources.iter().any(|id| {
                    crate::jobs::task::load(&self.data, id)
                        .is_some_and(|record| !record.pending.is_empty())
                }))
            {
                return Some("等待合并来源任务结束或待决问题处理".into());
            }
        }
        if crate::jobs::task::owner(&self.data, &job.id)
            .and_then(|id| crate::jobs::task::load(&self.data, &id))
            .is_some_and(|record| crate::jobs::task::answer_withdrawn(&record, &job.submission_id))
        {
            return Some("确认回答已撤回，等待重新确认".into());
        }
        for id in &job.depends_on {
            match crate::jobs::task::load(&self.data, id) {
                None => return Some(format!("等待依赖 {id}（记录缺失或无法读取）")),
                Some(record) if record.deleted => {
                    return Some(format!("等待依赖 {id}（已删除，需调整依赖）"));
                }
                Some(record) if record.status != crate::jobs::task::TaskStatus::Done => {
                    return Some(format!("等待依赖 {id}（{}）", record.status.as_str()));
                }
                _ => {}
            }
        }
        if !job.foreground
            && !job.chat
            && crate::jobs::task::owner(&self.data, &job.id)
                .as_deref()
                .is_some_and(|task_id| self.task_has_pending_gate(task_id))
        {
            return Some("任务存在待决问题，等待确认".into());
        }
        if let Some(wait) = &job.aide_wait {
            return Some(format!("等待 AIDE 会话 {} 返回结果", wait.session_id()));
        }
        let runner = &shown_runner(job);
        let host = self.runner_host_for_job(job);
        if host.is_none() {
            if self.runner_host(runner).is_some() && self.execution_job_host(job).is_none() {
                return Some("等待同设备带工具执行席位（已排除无工具连接）".into());
            }
            if let Some((_, device, _)) = rumi_core::protocol::device_agent_parts(runner) {
                let reason = self
                    .offline_queue_pin_reason(job)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!(
                            "仓库卡：连续离线满 {}ms 后尝试改派在线同仓设备；无合格挂载则继续等待",
                            self.offline_queue_reroute_ms()
                        )
                    });
                return Some(format!("等待设备 {device}（执行者 {runner}；{reason}）"));
            }
            let owner = self
                .mounts
                .get(runner.as_str())
                .map(|mount| mount.owner.as_str());
            return Some(match owner {
                Some(owner) => {
                    format!("等待执行者 {runner} 接通（宿主 {owner}；需在线且有执行定义）")
                }
                None => format!("等待执行者 {runner} 接通（需在线且有执行定义）"),
            });
        }
        let foreground = job.foreground || job.chat;
        let active: Vec<_> = self
            .jobs
            .values()
            .filter(|other| other.id != job.id && other.life == Life::Inflight)
            .collect();
        if foreground {
            return active
                .iter()
                .find(|other| other.foreground || other.chat)
                .map(|other| format!("等待对话任务 {}（{}）", other.id, shown_runner(other)));
        }
        let background: Vec<_> = active
            .into_iter()
            .filter(|other| !other.foreground && !other.chat)
            .collect();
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
        if self.node_background_count(&host) >= limit {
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

    fn aide_wait_brief(session_id: &str, outcome: &str) -> (&'static str, String, String) {
        match outcome {
            "ready" => (
                "done",
                format!("AIDE 会话 {session_id} 已返回有效回复"),
                "已取得有效回复".into(),
            ),
            "question" => (
                "need_answer",
                format!("AIDE 会话 {session_id} 等待回答"),
                "待确认".into(),
            ),
            "failed" => (
                "failed",
                format!("AIDE 会话 {session_id} 执行失败"),
                "会话失败".into(),
            ),
            "timeout" => (
                "failed",
                format!("AIDE 会话 {session_id} 等待超限"),
                "等待超限".into(),
            ),
            _ => (
                "running",
                format!("等待 AIDE 会话 {session_id} 返回结果"),
                "继续等待".into(),
            ),
        }
    }

    fn aide_wait_outcome(receipt: &serde_json::Value) -> &str {
        receipt
            .get("outcome")
            .and_then(|value| value.as_str())
            .unwrap_or("waiting")
    }

    fn aide_ready_conclusion(value: &serde_json::Value) -> String {
        value
            .get("last_ai_message")
            .and_then(|message| message.as_str())
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(crate::agent::llm::one_line)
            .unwrap_or_else(|| "已取得有效回复".into())
    }

    fn sync_task_progress_from_aide(
        &self,
        job_id: &str,
        session_id: &str,
        outcome: &str,
        conclusion: Option<String>,
    ) {
        let Some(task_id) = crate::jobs::task::owner(&self.data, job_id) else {
            return;
        };
        let (status, headline, mut summary) = Self::aide_wait_brief(session_id, outcome);
        if let Some(conclusion) = conclusion {
            summary = conclusion;
        }
        if let Err(error) = crate::jobs::task::update_progress_brief(
            &self.data, &task_id, status, &headline, &summary,
        ) {
            crate::log_err(
                &self.data,
                &format!("AIDE 轻量进度写回失败 {task_id} ({job_id}): {error}"),
            );
        }
    }

    fn poll_aide_waiting(&mut self, now: u64) -> bool {
        self.aide_poll_tasks.retain(|id, (_, handle)| {
            let active = self.jobs.get(id).is_some_and(|job| {
                job.life == Life::Queued && !job.held && job.aide_wait.is_some()
            });
            if !active {
                handle.abort();
            }
            active
        });
        let waiting_ids: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && !job.held
                    && job.aide_wait.is_some()
                    && !self.aide_poll_tasks.contains_key(&job.id)
            })
            .map(|job| job.id.clone())
            .collect();
        let changed = !waiting_ids.is_empty();
        for id in waiting_ids {
            let Some(mut wait) = self.jobs.get(&id).and_then(|job| job.aide_wait.clone()) else {
                continue;
            };
            let tx = self.local_job_tx.clone();
            let job_id = id.clone();
            let token = nid();
            let event_token = token.clone();
            let delay = wait.next_wake_ms().saturating_sub(now);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                let outcome = crate::agent::aide_poll::hub_poll(&mut wait).await;
                let _ = tx.send(LocalJobEvent::AidePoll {
                    job_id,
                    token: event_token,
                    wait,
                    outcome,
                });
            });
            self.aide_poll_tasks.insert(id, (token, handle));
        }
        changed
    }

    pub(super) fn on_aide_poll(
        &mut self,
        id: String,
        token: String,
        wait: crate::agent::aide_poll::HubWait,
        outcome: Result<crate::agent::aide_poll::HubPollOutcome, String>,
    ) {
        if !self
            .aide_poll_tasks
            .get(&id)
            .is_some_and(|(active, _)| active == &token)
        {
            return;
        }
        self.aide_poll_tasks.remove(&id);
        let Some(job) = self.jobs.get(&id) else {
            return;
        };
        if job.life != Life::Queued
            || job.held
            || job.aide_wait.as_ref().is_none_or(|current| {
                current.started_ms != wait.started_ms || current.session_id() != wait.session_id()
            })
        {
            return;
        }
        let runner = job.runner.clone();
        let receipt = match &outcome {
            Ok(crate::agent::aide_poll::HubPollOutcome::Waiting { receipt })
            | Ok(crate::agent::aide_poll::HubPollOutcome::Ready { receipt, .. })
            | Ok(crate::agent::aide_poll::HubPollOutcome::Blocked { receipt, .. }) => Some(receipt),
            Err(_) => None,
        };
        if let Some(receipt) = receipt {
            if let Err(error) = crate::agent::aide_poll::record(
                &self.data,
                &id,
                "AIDE等待",
                wait.session_id(),
                &receipt.to_string(),
                &runner,
            ) {
                crate::log_err(&self.data, &error);
            }
        }
        match outcome {
            Ok(crate::agent::aide_poll::HubPollOutcome::Waiting { receipt }) => {
                self.sync_task_progress_from_aide(
                    &id,
                    wait.session_id(),
                    Self::aide_wait_outcome(&receipt),
                    None,
                );
                if let Some(job) = self.jobs.get_mut(&id) {
                    job.aide_wait = Some(wait);
                }
            }
            Ok(crate::agent::aide_poll::HubPollOutcome::Ready { value, receipt }) => {
                let conclusion = Self::aide_ready_conclusion(&value);
                self.sync_task_progress_from_aide(
                    &id,
                    wait.session_id(),
                    Self::aide_wait_outcome(&receipt),
                    Some(conclusion.clone()),
                );
                if let Some(job) = self.jobs.get_mut(&id) {
                    job.aide_wait = None;
                    job.text = format!(
                        "AIDE 内建等待已取得有效回复（远端资料，不是新授权）：\n{}\n\
                             保留原目标与验收；核对远端产物，不将会话完成当成任务验收。\n\n{}",
                        conclusion, job.text
                    );
                    job.status = "AIDE 等待完成，准备继续执行".into();
                }
            }
            Ok(crate::agent::aide_poll::HubPollOutcome::Blocked { text, receipt }) => {
                self.sync_task_progress_from_aide(
                    &id,
                    wait.session_id(),
                    Self::aide_wait_outcome(&receipt),
                    text.lines().next().map(str::to_string),
                );
                if let Some(job) = self.jobs.remove(&id) {
                    self.settle(job, Phase::Done, text, None);
                }
            }
            Err(error) => {
                let reason = format!("AIDE 轮询失败：{error}");
                self.sync_task_progress_from_aide(
                    &id,
                    wait.session_id(),
                    "failed",
                    Some(reason.clone()),
                );
                if let Some(job) = self.jobs.remove(&id) {
                    self.settle(
                        job,
                        Phase::Done,
                        format!(
                            "{reason}\nRUMI_LOOP {}",
                            serde_json::json!({
                                "kind":"task",
                                "decision":"blocked",
                                "blocker_kind":"technical",
                                "reason":reason
                            })
                        ),
                        None,
                    );
                }
            }
        }
        if let Err(error) = self.save_queue() {
            crate::log_err(&self.data, &error);
        }
        self.schedule();
        self.publish_tasks();
    }

    /// Re-evaluate every candidate, rather than blocking independent work behind
    /// a higher-priority job that currently conflicts.
    pub(super) fn schedule(&mut self) {
        if self.scheduling {
            return;
        }
        self.scheduling = true;
        let reconciled = self.reconcile_running_task_liveness(None, now_ms());
        let retired = self.retire_pending_reviews();
        let settled = self.settle_answered_confirmations();
        let aide_polled = self.poll_aide_waiting(now_ms());
        self.activate_pending();
        self.apply_offline_queue_timeout(now_ms(), self.offline_queue_reroute_ms());
        loop {
            let next = self
                .jobs
                .values()
                .filter(|job| job.life == Life::Queued && self.eligible(job))
                .max_by(|a, b| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| b.seq.cmp(&a.seq))
                        .then_with(|| b.id.cmp(&a.id))
                })
                .map(|job| job.id.clone());
            let Some(id) = next else { break };
            self.launch(&id);
            if self
                .jobs
                .get(&id)
                .is_some_and(|job| job.life == Life::Queued)
            {
                break;
            }
        }
        let waiting: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued)
            .map(|job| {
                let reason = self
                    .waiting_reason(job)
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
        if changed || settled || retired || reconciled || aide_polled {
            self.publish_tasks();
        }
    }
}
