//! One conversation lane and non-preemptive background lanes per execution node.
//! Optional `execution-nodes.json`: {"default":3,"nodes":{"owner/device":2}}.
//! Missing limits use BACKGROUND_SLOTS; invalid or zero limits stop dispatch.

use super::*;

pub(super) const RUMI_DEV_ROLE: &str = "rumi-dev";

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
            .map(|seat| crate::protocol::device_agent_target(&seat.person, &seat.device, ""))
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
                return Ok(crate::protocol::BACKGROUND_SLOTS);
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
            .unwrap_or(crate::protocol::BACKGROUND_SLOTS))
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
            if self.runner_host(&pending.runner).is_none() {
                continue;
            }
            let mut flags = AskFlags::task(pending.watch.clone());
            flags.parent = pending.parent.clone();
            flags.iter = pending.iter;
            flags.loop_on = pending.loop_on;
            flags.loop_max = pending.loop_max;
            flags.loop_total = pending.loop_total;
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
                    &pending.runner,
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

#[cfg(test)]
mod tests {
    use super::*;

    async fn hub() -> Hub {
        let data = std::env::temp_dir().join(format!("rumi-scheduler-{}", nid()));
        start_hub("127.0.0.1", 0, String::new(), data)
            .await
            .unwrap()
    }

    fn submit(inner: &mut Inner, runner: &str, priority: i32, resources: &[&str]) -> String {
        inner
            .clients
            .entry(runner.into())
            .or_insert_with(Outbox::new);
        let mut flags = AskFlags::task(None);
        flags.managed = true;
        flags.loop_on = false;
        flags.priority = priority;
        flags.resources = resources.iter().map(|value| value.to_string()).collect();
        inner
            .assign(runner, Scope::Room, "owner", None, runner.into(), flags)
            .unwrap()
    }

    fn running(inner: &Inner) -> usize {
        inner
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight)
            .count()
    }

    fn node(inner: &mut Inner, device: &str, session: &str) -> String {
        let (host, _) = inner
            .join(
                &Outbox::new(),
                ClientMsg::Join {
                    name: "fiction-node-owner".into(),
                    token: String::new(),
                    agent: true,
                    editor: true,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: session.into(),
                },
            )
            .unwrap();
        let mount = crate::agent::backends::Mount {
            owner: "fiction-node-owner".into(),
            cwd: inner.data.display().to_string(),
            ..Default::default()
        };
        std::fs::create_dir_all(inner.data.join("agents")).unwrap();
        std::fs::write(inner.data.join("agents/fiction-node-worker.md"), "worker").unwrap();
        inner
            .mounts
            .insert("fiction-node-worker".into(), mount.clone());
        inner.register_device_mount(&host, "fiction-node-worker", &mount);
        host
    }

    fn target(device: &str) -> String {
        crate::protocol::device_agent_target("fiction-node-owner", device, "fiction-node-worker")
    }

    #[tokio::test]
    async fn node_pool_fourth_job_uses_idle_node_and_each_node_has_default_capacity() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = node(&mut inner, "a", "");
            let b = node(&mut inner, "b", "");
            for _ in 0..crate::protocol::BACKGROUND_SLOTS {
                let id = submit(&mut inner, &target("a"), 0, &[]);
                assert_eq!(inner.jobs[&id].host, a);
            }
            let pinned = submit(&mut inner, &target("a"), 0, &[]);
            assert!(inner.jobs[&pinned].life == Life::Queued);
            let automatic = inner.resolve_runner(None).unwrap();
            assert!(
                !automatic.contains('/'),
                "automatic routing must not pin a device"
            );
            assert_eq!(inner.runner_host(&automatic), Some(b.clone()));
            let fourth = submit(&mut inner, "fiction-node-worker", 0, &[]);
            assert_eq!(inner.jobs[&fourth].host, b);
            assert!(inner.jobs[&fourth].life == Life::Inflight);
            for _ in 1..crate::protocol::BACKGROUND_SLOTS {
                submit(&mut inner, "fiction-node-worker", 0, &[]);
            }
            assert_eq!(
                inner.node_background_count(&a),
                crate::protocol::BACKGROUND_SLOTS
            );
            assert_eq!(
                inner.node_background_count(&b),
                crate::protocol::BACKGROUND_SLOTS
            );
            let queued = submit(&mut inner, "fiction-node-worker", 0, &[]);
            assert!(inner.jobs[&queued].life == Life::Queued);
            assert!(inner.resolve_runner(None).is_err());
            inner.jobs.remove(&fourth);
            inner.schedule();
            assert!(inner.jobs[&queued].life == Life::Inflight);
            assert_eq!(inner.jobs[&queued].host, b);
            assert!(inner.jobs[&pinned].life == Life::Queued);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn node_pool_offline_fallback_preserves_cross_node_resource_exclusion() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = node(&mut inner, "a", "");
            let b = node(&mut inner, "b", "");
            let first = submit(&mut inner, &target("a"), 0, &["shared"]);
            let conflict = submit(&mut inner, &target("b"), 0, &["shared"]);
            assert!(inner.jobs[&conflict].life == Life::Queued);
            let movable = submit(&mut inner, "fiction-node-worker", 0, &[]);
            assert_eq!(inner.jobs[&movable].host, b);
            inner.clients.remove(&b);
            inner.requeue_runner_host(&b);
            inner.schedule();
            assert_eq!(inner.jobs[&movable].host, a);
            assert!(inner.jobs[&movable].life == Life::Inflight);
            assert!(inner.runner_host(&target("b")).is_none());
            assert!(inner.jobs[&conflict].life == Life::Queued);
            node(&mut inner, "b", "");
            inner.jobs.remove(&first);
            inner.schedule();
            assert!(inner.jobs[&conflict].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn node_pool_configuration_and_runner_tui_pair_share_capacity() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = node(&mut inner, "a", "");
            let paired = node(&mut inner, "a", crate::client::runner::SESSION);
            let b = node(&mut inner, "b", "");
            assert_eq!(inner.execution_node(&a), inner.execution_node(&paired));
            std::fs::write(
                data.join("execution-nodes.json"),
                r#"{"default":2,"nodes":{"fiction-node-owner/a":1}}"#,
            )
            .unwrap();
            submit(&mut inner, &target("a"), 0, &[]);
            let pinned = submit(&mut inner, &target("a"), 0, &[]);
            assert!(inner.jobs[&pinned].life == Life::Queued);
            for _ in 0..2 {
                let id = submit(&mut inner, "fiction-node-worker", 0, &[]);
                assert_eq!(inner.jobs[&id].host, b);
                assert!(inner.jobs[&id].life == Life::Inflight);
            }
            assert_eq!(inner.node_background_count(&paired), 1);
            let queued = submit(&mut inner, "fiction-node-worker", 0, &[]);
            assert!(inner.jobs[&queued].life == Life::Queued);
            for config in [r#"{"default":0}"#, "{", r#"{"nodes":{"other":0}}"#] {
                std::fs::write(data.join("execution-nodes.json"), config).unwrap();
                assert!(inner.node_background_limit(&a).is_err());
                assert!(inner.runner_host("fiction-node-worker").is_none());
                assert!(inner.waiting_reason(&inner.jobs[&queued]).is_some());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn node_pool_unqualified_rumi_routes_to_idle_editor() {
        let scheduler_hub = hub().await;
        let data;
        {
            let mut inner = scheduler_hub.inner.lock().await;
            data = inner.data.clone();
            let a = node(&mut inner, "a", "");
            let b = node(&mut inner, "b", "");
            for _ in 0..crate::protocol::BACKGROUND_SLOTS {
                submit(&mut inner, &target("a"), 0, &[]);
            }

            #[tokio::test]
            async fn rumi_edit_jobs_require_rumi_dev_role() {
                let hub = hub().await;
                let data;
                {
                    let mut inner = hub.inner.lock().await;
                    data = inner.data.clone();
                    let (a, _) = inner
                        .join(
                            &Outbox::new(),
                            ClientMsg::Join {
                                name: "fiction-owner".into(),
                                token: String::new(),
                                agent: true,
                                editor: true,
                                silent: false,
                                device: "fiction-a".into(),
                                client_kind: ClientKind::Desktop,
                                session: "a".into(),
                            },
                        )
                        .unwrap();
                    let (b, _) = inner
                        .join(
                            &Outbox::new(),
                            ClientMsg::Join {
                                name: "fiction-owner".into(),
                                token: String::new(),
                                agent: true,
                                editor: true,
                                silent: false,
                                device: "fiction-b".into(),
                                client_kind: ClientKind::Desktop,
                                session: "b".into(),
                            },
                        )
                        .unwrap();
                    crate::client::device::set_device_roles(
                        &data,
                        "fiction-b",
                        vec![RUMI_DEV_ROLE.into()],
                    )
                    .unwrap();
                    let mut flags = AskFlags::task(None);
                    flags.task = true;
                    flags.loop_on = false;
                    flags.edit = true;
                    flags.rumi = true;
                    flags.resources = vec!["fiction-resource".into()];
                    let id = inner
                        .assign(
                            RUMI,
                            Scope::Room,
                            "fiction-owner",
                            None,
                            "fiction edit".into(),
                            flags,
                        )
                        .unwrap();
                    assert!(inner.jobs[&id].life == Life::Inflight);
                    assert_eq!(inner.jobs[&id].host, b);
                    assert_ne!(inner.jobs[&id].host, a);
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(data).unwrap();
            }

            #[tokio::test]
            async fn rumi_edit_jobs_wait_when_no_rumi_dev_online() {
                let hub = hub().await;
                let data;
                {
                    let mut inner = hub.inner.lock().await;
                    data = inner.data.clone();
                    inner
                        .join(
                            &Outbox::new(),
                            ClientMsg::Join {
                                name: "fiction-owner".into(),
                                token: String::new(),
                                agent: true,
                                editor: true,
                                silent: false,
                                device: "fiction-a".into(),
                                client_kind: ClientKind::Desktop,
                                session: "a".into(),
                            },
                        )
                        .unwrap();
                    let mut flags = AskFlags::task(None);
                    flags.task = true;
                    flags.loop_on = false;
                    flags.edit = true;
                    flags.rumi = true;
                    let id = inner
                        .assign(
                            RUMI,
                            Scope::Room,
                            "fiction-owner",
                            None,
                            "fiction edit".into(),
                            flags,
                        )
                        .unwrap();
                    assert!(inner.jobs[&id].life == Life::Queued);
                    assert!(inner
                        .waiting_reason(&inner.jobs[&id])
                        .unwrap()
                        .contains(RUMI_DEV_ROLE));
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(data).unwrap();
            }
            assert_eq!(inner.runner_host(RUMI), Some(b.clone()));
            let id = submit(&mut inner, RUMI, 0, &[]);
            assert_eq!(inner.jobs[&id].host, b);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(
                inner.node_background_count(&a),
                crate::protocol::BACKGROUND_SLOTS
            );
        }
        scheduler_hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_explains_dependency_wait_and_tick_dispatches_after_disk_update() {
        use crate::jobs::task::{self, TaskRecord, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("fiction-worker".into(), Outbox::new());
            let mut dependency = TaskRecord {
                id: "fiction-dependency".into(),
                status: TaskStatus::Blocked,
                ..Default::default()
            };
            task::save(&data, &dependency).unwrap();
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.depends_on = vec![dependency.id.clone()];
            let id = inner
                .assign(
                    "fiction-worker",
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "fiction task".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&id].status.contains("fiction-dependency"));
            assert!(inner.jobs[&id].status.contains("blocked"));
            dependency.deleted = true;
            task::save(&data, &dependency).unwrap();
            inner.cron_tick(now_ms() as i64);
            assert!(inner.jobs[&id].status.contains("已删除"));
            inner.send_tasks("fiction-worker");
            let out = inner.clients["fiction-worker"].inner.lock().unwrap();
            assert!(out.q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|task|
                    task.job_id == id && task.result.contains("fiction-dependency") && task.result.contains("已删除"))
            )));
            drop(out);
            dependency.deleted = false;
            dependency.status = TaskStatus::Done;
            task::save(&data, &dependency).unwrap();
            inner.cron_tick(now_ms() as i64);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queued_work_uses_remaining_editor_socket_when_primary_disconnects() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner
                .join_primary(
                    &Outbox::new(),
                    "fiction-owner",
                    "first-device",
                    "",
                    ClientKind::Unknown,
                    true,
                    true,
                )
                .unwrap();
            let (extra, _) = inner
                .join_extra(
                    &Outbox::new(),
                    "fiction-owner",
                    "other-device",
                    "",
                    ClientKind::Unknown,
                    true,
                    true,
                )
                .unwrap();
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.resources = vec!["fiction-shared-resource".into()];
            let first = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "first".into(),
                    flags,
                )
                .unwrap();
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.resources = vec!["fiction-shared-resource".into()];
            let next = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "next".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&next].life == Life::Queued);
            assert!(inner.jobs[&next].status.contains(&first));
            inner.drop_peer("fiction-owner", None);
            assert!(!inner.jobs.contains_key(&first));
            assert!(inner.jobs[&next].life == Life::Inflight);
            assert_eq!(inner.jobs[&next].host, extra);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dependencies_are_validated_persisted_and_gate_dispatch() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let upstream = submit(&mut inner, "upstream", 0, &[]);
            inner.clients.insert("worker".into(), Outbox::new());
            inner.start_independent(
                "owner",
                "owner",
                "dependent".into(),
                "worker".into(),
                None,
                false,
                0,
                Vec::new(),
                vec![upstream.clone(), upstream.clone()],
                None,
            );
            let dependent = inner
                .jobs
                .values()
                .find(|job| job.runner == "worker")
                .unwrap()
                .id
                .clone();
            assert!(inner.jobs[&dependent].life == Life::Queued);
            assert_eq!(
                load_queue(&data).unwrap()[&dependent].depends_on.as_slice(),
                std::slice::from_ref(&upstream)
            );
            assert_eq!(
                crate::jobs::task::load(&data, &dependent)
                    .unwrap()
                    .depends_on
                    .as_slice(),
                std::slice::from_ref(&upstream)
            );
            assert!(inner
                .validate_dependencies("owner", &upstream, vec![dependent.clone()])
                .is_err());
            assert!(inner
                .validate_dependencies("owner", "", vec!["missing".into()])
                .is_err());
            inner
                .update_task("owner", &dependent, None, None, Some(Vec::new()))
                .unwrap();
            assert!(inner.jobs[&dependent].life == Life::Inflight);
            assert!(crate::jobs::task::load(&data, &dependent)
                .unwrap()
                .depends_on
                .is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn blocked_output_creates_answerable_question_and_resumes_only_its_task() {
        use crate::protocol::{TaskAnswer, TaskAnswerRejection};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            let unrelated = submit(&mut inner, "other-fiction", 0, &[]);
            let mut original = crate::jobs::task::load(&data, &id).unwrap();
            original.acceptance = vec!["保留原验收".into()];
            crate::jobs::task::save(&data, &original).unwrap();
            inner.finish_inflight(
                "worker-fiction",
                &id,
                Phase::Done,
                r#"RUMI_LOOP {"kind":"task","decision":"blocked","blocker_kind":"product","reason":"请选择发布范围","question":{"id":"untrusted","version":"old","title":"发布范围","prompt":"仅本地，还是同时发布？","default_option":"local","options":[{"id":"local","label":"仅本地","cost":"不变更远端"},{"id":"publish","label":"同时发布","cost":"变更远端服务"}],"allow_input":true}}"#.into(),
            );
            let blocked = crate::jobs::task::load(&data, &id).unwrap();
            let question = &blocked
                .confirmation
                .as_ref()
                .expect("blocked 必须有回答入口")
                .question;
            assert_eq!(blocked.status, crate::jobs::task::TaskStatus::Blocked);
            assert_eq!(question.id, id);
            assert_eq!(question.version, id);
            assert_eq!(question.options.len(), 2);
            assert_eq!(question.default_option.as_deref(), Some("local"));
            assert!(inner.room.iter().any(|line| matches!(
                line, Hist::Prog { text, .. } if text == &question.prompt
            )));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let visible = crate::jobs::task::view(&data, &rows, "owner");
            assert_eq!(
                visible
                    .iter()
                    .find(|task| task.id == id)
                    .unwrap()
                    .confirmation,
                blocked.confirmation
            );
            let answer = TaskAnswer {
                task_id: id.clone(),
                question_id: question.id.clone(),
                version: question.version.clone(),
                submission_id: "local-answer".into(),
                choice: Some("local".into()),
                text: String::new(),
            };
            let stale = TaskAnswer {
                version: "old".into(),
                ..answer.clone()
            };
            assert_eq!(
                inner.answer_task("owner", &stale).unwrap_err().kind,
                TaskAnswerRejection::Updated
            );
            assert!(crate::jobs::task::load(&data, &id)
                .unwrap()
                .pending
                .is_empty());
            inner.clients.remove("worker-fiction");
            inner.answer_task("owner", &answer).unwrap();
            inner.answer_task("owner", &answer).unwrap();
            let queued = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(queued.pending.len(), 1);
            assert_eq!(queued.goal, original.goal);
            assert_eq!(queued.acceptance, original.acceptance);
            assert!(queued.pending[0].text.contains("选择：local — 仅本地"));
            assert!(!queued.pending[0].text.contains("选择：publish"));
            assert!(queued.pending[0].text.contains("已确认代价：不变更远端"));
            assert!(!queued.pending[0].text.contains("已确认代价：变更远端服务"));
            assert!(queued.pending[0].text.contains("回答已接收不代表任务完成"));
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.jobs.contains_key(&unrelated));
            inner.clients.insert("worker-fiction".into(), Outbox::new());
            inner.schedule();
            inner.answer_task("owner", &answer).unwrap();
            assert_eq!(inner.jobs.len(), 2);
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == id)
                .unwrap()
                .clone();
            inner.finish_inflight(
                "worker-fiction",
                &next.id,
                Phase::Done,
                r#"请提供目标路径。
RUMI_LOOP {"kind":"task","decision":"blocked","blocker_kind":"information","reason":"缺少目标路径","question":{"prompt":"请提供目标路径","allow_input":true}}"#.into(),
            );
            let updated = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(updated.confirmation.as_ref().unwrap().question.id, next.id);
            assert_eq!(
                inner.answer_task("owner", &answer).unwrap_err().kind,
                TaskAnswerRejection::Updated
            );
            let question = &updated.confirmation.as_ref().unwrap().question;
            inner
                .answer_task(
                    "owner",
                    &TaskAnswer {
                        task_id: id.clone(),
                        question_id: question.id.clone(),
                        version: question.version.clone(),
                        submission_id: "path-answer".into(),
                        choice: None,
                        text: "/project/output".into(),
                    },
                )
                .unwrap();
            let running = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(running.status, crate::jobs::task::TaskStatus::Running);
            assert_eq!(running.goal, original.goal);
            assert_eq!(running.acceptance, original.acceptance);
            assert!(inner
                .jobs
                .values()
                .any(|job| job.parent == next.id && job.text.contains("输入：/project/output")));
            assert!(inner.jobs.contains_key(&unrelated));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn missing_or_invalid_blocked_question_is_repaired_without_inventing_a_decision() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for question in [
                serde_json::Value::Null,
                serde_json::json!({"prompt": "请选择", "options": [
                    {"id": "same", "label": "甲"}, {"id": "same", "label": "乙"}
                ]}),
            ] {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    Phase::Done,
                    format!(
                        "RUMI_LOOP {}",
                        serde_json::json!({
                            "kind": "task", "decision": "blocked", "blocker_kind": "product",
                            "reason": "请决定发布范围", "question": question
                        })
                    ),
                );
                let record = crate::jobs::task::load(&data, &id).unwrap();
                assert!(record.confirmation.is_none());
                assert_ne!(record.status, crate::jobs::task::TaskStatus::Blocked);
                let next = inner
                    .jobs
                    .values()
                    .find(|job| job.parent == id)
                    .unwrap()
                    .clone();
                assert!(next.text.contains("question"));
                assert!(!inner.room.iter().any(|line| matches!(
                    line, Hist::Prog { text, .. } if text.contains("技术障碍，不是产品取舍")
                )));
                inner.finish_inflight("worker-fiction", &next.id, Phase::Error, STOPPED.into());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn technical_recovery_never_creates_a_question_or_exposes_internal_instructions() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for iter in [1, 4, 8] {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let job = inner.jobs.get_mut(&id).unwrap();
                job.iter = iter;
                job.loop_max = 4;
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    Phase::Done,
                    r#"RUMI_LOOP {"kind":"task","decision":"blocked","blocker_kind":"technical","reason":"工具桥连接失败","question":{"prompt":"请选择换工具","allow_input":true}}"#.into(),
                );
                let record = crate::jobs::task::load(&data, &id).unwrap();
                assert!(record.confirmation.is_none());
                assert_ne!(record.status, crate::jobs::task::TaskStatus::Blocked);
                let next = inner
                    .jobs
                    .values()
                    .find(|job| job.parent == id)
                    .unwrap()
                    .clone();
                assert!(next.text.contains("工具桥连接失败"));
                assert!(next.text.contains("同一路径最多两次"));
                assert!(!inner.room.iter().any(|line| matches!(
                    line, Hist::Prog { text, .. } if text.contains("技术障碍，不是产品取舍")
                        || text.contains("副作用未知不得盲目重放")
                )));
                inner.finish_inflight("worker-fiction", &next.id, Phase::Error, STOPPED.into());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn confirmation_answer_is_durable_idempotent_and_withdrawable_before_dispatch() {
        use crate::protocol::{TaskAnswer, TaskConfirmation, TaskQuestion};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker", 0, &[]);
            inner.finish_inflight("worker", &id, Phase::Error, STOPPED.into());
            inner.clients.remove("worker");
            let mut record = crate::jobs::task::load(&data, &id).unwrap();
            record.status = crate::jobs::task::TaskStatus::Blocked;
            record.confirmation = Some(TaskConfirmation {
                question: TaskQuestion {
                    id: id.clone(),
                    prompt: "确认范围".into(),
                    allow_input: true,
                    ..Default::default()
                },
                answer: None,
                step: 0,
                withdrawn: false,
            });
            crate::jobs::task::save(&data, &record).unwrap();
            let answer = TaskAnswer {
                task_id: id.clone(),
                question_id: id.clone(),
                version: String::new(),
                submission_id: "answer".into(),
                choice: None,
                text: "仅本地".into(),
            };
            assert!(inner.answer_task("other", &answer).is_err());
            inner.answer_task("owner", &answer).unwrap();
            inner.answer_task("owner", &answer).unwrap();
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(record.pending.len(), 1);
            assert!(record.pending[0].text.contains("仅本地"));
            assert_eq!(record.confirmation.unwrap().answer, Some(answer.clone()));
            assert!(inner.withdraw_task_answer("other", &answer).is_err());
            inner.withdraw_task_answer("owner", &answer).unwrap();
            inner.withdraw_task_answer("owner", &answer).unwrap();
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert!(record.pending.is_empty());
            assert!(record.confirmation.unwrap().withdrawn);
            assert!(inner.answer_task("owner", &answer).is_err());
            inner.clients.insert("worker".into(), Outbox::new());
            inner.schedule();
            assert!(inner.jobs.is_empty());
            let mut record = crate::jobs::task::load(&data, &id).unwrap();
            let confirmation = record.confirmation.as_mut().unwrap();
            confirmation.withdrawn = false;
            confirmation.answer = None;
            record.status = crate::jobs::task::TaskStatus::Blocked;
            crate::jobs::task::save(&data, &record).unwrap();
            let answer = TaskAnswer {
                submission_id: "online-answer".into(),
                ..answer
            };
            inner.answer_task("owner", &answer).unwrap();
            inner.answer_task("owner", &answer).unwrap();
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.jobs.values().all(|job| job.life == Life::Inflight));
            assert!(inner.withdraw_task_answer("owner", &answer).is_err());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn independent_jobs_share_runner_and_workspace_within_three_slots() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("owner".into(), Outbox::new());
            std::fs::create_dir_all(data.join("agents")).unwrap();
            for name in ["worker", "other"] {
                std::fs::write(data.join(format!("agents/{name}.md")), "worker").unwrap();
                inner.mounts.insert(
                    name.into(),
                    crate::agent::backends::Mount {
                        owner: "owner".into(),
                        cwd: data.to_str().unwrap().into(),
                        ..Default::default()
                    },
                );
            }
            let first = submit(&mut inner, "worker", 0, &[]);
            let second = submit(&mut inner, "worker", 0, &[]);
            let third = submit(&mut inner, "other", 0, &[]);
            let queued = submit(&mut inner, "worker", 10, &[]);
            for id in [&first, &second, &third] {
                assert!(inner.jobs[id].life == Life::Inflight);
            }
            assert_eq!(running(&inner), 3);
            assert!(inner.jobs[&queued].life == Life::Queued);

            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign("worker", Scope::Room, "owner", None, "进度".into(), flags)
                .unwrap();
            assert!(inner.jobs[&front].life == Life::Inflight);
            assert_eq!(running(&inner), 4);
            assert!(inner.jobs[&queued].life == Life::Queued);
            inner.jobs.remove(&second);
            inner.promote("worker");
            assert!(inner.jobs[&queued].life == Life::Inflight);
            assert!(inner.jobs[&first].life == Life::Inflight);
            assert!(inner.jobs[&third].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn same_task_chain_stays_serial_while_independent_same_runner_work_runs() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "worker", 0, &[]);
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.parent = first.clone();
            let next = inner
                .assign(
                    "worker",
                    Scope::Room,
                    "owner",
                    None,
                    "同链续派".into(),
                    flags,
                )
                .unwrap();
            let independent = submit(&mut inner, "worker", 0, &[]);
            assert!(inner.jobs[&next].life == Life::Queued);
            assert!(inner.jobs[&independent].life == Life::Inflight);
            assert_eq!(running(&inner), 2);
            inner.jobs.remove(&first);
            inner.promote("worker");
            assert!(inner.jobs[&next].life == Life::Inflight);
            assert!(inner.jobs[&independent].life == Life::Inflight);
            assert_eq!(running(&inner), 2);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn spare_slots_skip_shared_resource_conflicts() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("owner".into(), Outbox::new());
            std::fs::create_dir_all(data.join("agents")).unwrap();
            for (name, cwd) in [
                ("a", "project"),
                ("b", "project/subdir"),
                ("c", "independent"),
                ("d", "service"),
            ] {
                let cwd = data.join(cwd);
                std::fs::create_dir_all(&cwd).unwrap();
                std::fs::write(data.join(format!("agents/{name}.md")), "worker").unwrap();
                inner.mounts.insert(
                    name.into(),
                    crate::agent::backends::Mount {
                        owner: "owner".into(),
                        cwd: cwd.to_str().unwrap().into(),
                        ..Default::default()
                    },
                );
            }
            let active = submit(&mut inner, "a", 0, &["api"]);
            let same_runner = submit(&mut inner, "a", 200, &["api"]);
            let same_workspace = submit(&mut inner, "b", 100, &["api"]);
            let same_resource = submit(&mut inner, "d", 90, &["api"]);
            assert_eq!(running(&inner), 1);
            let independent = submit(&mut inner, "c", -1, &[]);
            assert!(inner.jobs[&independent].life == Life::Inflight);
            assert_eq!(running(&inner), 2);
            for id in [&same_runner, &same_workspace, &same_resource] {
                assert!(inner.jobs[id].life == Life::Queued);
            }
            inner.jobs.remove(&active);
            inner.promote("a");
            assert!(inner.jobs[&same_runner].life == Life::Inflight);
            assert!(inner.jobs[&same_workspace].life == Life::Queued);
            assert!(inner.jobs[&same_resource].life == Life::Queued);
            assert_eq!(running(&inner), 2);
            inner.jobs.remove(&same_runner);
            inner.promote("a");
            for id in [&independent, &same_workspace] {
                assert!(inner.jobs[id].life == Life::Inflight);
            }
            assert!(inner.jobs[&same_resource].life == Life::Queued);
            assert_eq!(running(&inner), 2);
            inner.jobs.remove(&same_workspace);
            inner.promote("b");
            assert!(inner.jobs[&same_resource].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pending_ack_recovery_does_not_enqueue_the_same_continuation_twice() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            submit(&mut inner, "slot-fiction-a", 0, &[]);
            submit(&mut inner, "slot-fiction-b", 0, &[]);
            submit(&mut inner, "priority-fiction", 10, &[]);
            inner.clients.insert("next-fiction".into(), Outbox::new());
            let mut record = crate::jobs::task::load(&data, &id).unwrap();
            let pending = crate::jobs::task::PendingContinuation {
                parent: id.clone(),
                runner: "next-fiction".into(),
                text: "验证新增要求".into(),
                iter: 2,
                loop_max: crate::agent::job_loop::DEFAULT_MAX,
                ..Default::default()
            };
            record.pending.push(pending.clone());
            crate::jobs::task::save(&data, &record).unwrap();
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "真实执行成功".into());
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == id)
                .unwrap()
                .clone();
            assert!(next.life == Life::Queued);
            assert!(load_queue(&data).unwrap().contains_key(&next.id));
            let mut stale = crate::jobs::task::load(&data, &id).unwrap();
            stale.pending.push(pending);
            crate::jobs::task::save(&data, &stale).unwrap();
            inner.schedule();
            assert!(crate::jobs::task::load(&data, &id)
                .unwrap()
                .pending
                .is_empty());
            assert_eq!(
                inner.jobs.values().filter(|job| job.parent == id).count(),
                1
            );
            assert!(inner.jobs.contains_key(&next.id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pause_preserves_pending_requirements_but_stop_discards_them() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for action in [
                crate::protocol::TaskAction::Pause,
                crate::protocol::TaskAction::Stop,
            ] {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                record.pending.push(crate::jobs::task::PendingContinuation {
                    parent: id.clone(),
                    runner: "next-fiction".into(),
                    text: "新增要求".into(),
                    ..Default::default()
                });
                crate::jobs::task::save(&data, &record).unwrap();
                crate::jobs::control::record(&data, &id, action, "owner", &id).unwrap();
                inner.finish_inflight("worker-fiction", &id, Phase::Error, STOPPED.into());
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(
                    after.pending.len(),
                    usize::from(action == crate::protocol::TaskAction::Pause)
                );
                assert!(inner.jobs.is_empty());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn blocked_tasks_do_not_auto_activate_pending_continuations() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "已完成".into());
            assert!(!inner.jobs.contains_key(&id));
            let mut record = crate::jobs::task::load(&data, &id).unwrap();
            record.status = crate::jobs::task::TaskStatus::Blocked;
            record.pending.push(crate::jobs::task::PendingContinuation {
                parent: id.clone(),
                runner: "worker-fiction".into(),
                text: "补充后继续".into(),
                iter: 2,
                ..Default::default()
            });
            crate::jobs::task::save(&data, &record).unwrap();
            inner.schedule();
            assert!(inner
                .jobs
                .values()
                .all(|job| !(job.parent == id && job.text == "补充后继续")));
            assert_eq!(
                crate::jobs::task::load(&data, &id).unwrap().pending.len(),
                1
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn blocked_task_gate_prevents_queued_next_round_from_launching() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "worker-fiction", 0, &[]);
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.parent = active.clone();
            let deferred = inner
                .assign(
                    "worker-fiction",
                    Scope::Room,
                    "owner",
                    None,
                    "补充后继续".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&deferred].life == Life::Queued);
            let source = inner.jobs[&active].clone();
            inner.mark_blocked(&source, "等待用户补充");
            assert_eq!(
                crate::jobs::task::load(&data, &active).unwrap().status,
                crate::jobs::task::TaskStatus::Blocked
            );
            inner.jobs.remove(&active);
            inner.promote("worker-fiction");
            assert!(inner.jobs[&deferred].life == Life::Queued);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_may_identify_its_own_chain_head_without_a_parent_cycle() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight(
                "worker-fiction",
                &id,
                Phase::Done,
                format!(
                "RUMI_LOOP {{\"decision\":\"continue\",\"task_id\":\"{id}\",\"task\":\"验证边界\"}}"
            ),
            );
            assert_eq!(inner.jobs.len(), 1);
            let next = inner.jobs.values().next().unwrap();
            assert_eq!(next.parent, id);
            assert_ne!(next.id, id);
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert!(!record.goal.contains("验证边界"));
            assert!(next.text.contains("验证边界"));
            assert_eq!(crate::jobs::task::owner(&data, &next.id), Some(id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn review_ingress_and_recovery_discard_structured_guards() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            let before = crate::jobs::task::load(&data, &id).unwrap();
            let guard = r#"{"kind":"guard","reason":"重复派发已忽略"}"#;
            inner.queue_review(&source, Phase::Blocked, guard);
            assert!(inner.reviews.is_empty());
            inner.reviews.insert(
                id.clone(),
                ReviewEvent {
                    asker: source.asker.clone(),
                    runner: source.runner.clone(),
                    goal: source.goal.clone(),
                    result: guard.into(),
                    phase: "blocked".into(),
                    review_id: String::new(),
                },
            );
            inner.deliver_reviews();
            assert!(inner.reviews.is_empty());
            assert!(load_disk(&data).3.is_empty());
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.jobs.values().all(|job| job.review_of.is_empty()));
            assert!(load_queue(&data).unwrap().is_empty());
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_result_uses_real_runner_and_deduplicates_queued_reviews_by_source() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            submit(&mut inner, RUMI, 0, &[]);
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            submit(&mut inner, "slot-fiction", 0, &[]);
            submit(&mut inner, "priority-fiction", 10, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "真实执行成功".into());
            let review = inner
                .jobs
                .values()
                .find(|job| job.review_of == id)
                .unwrap()
                .clone();
            assert!(review.life == Life::Queued);
            assert_eq!(review.runner, RUMI);
            assert_eq!(review.host, "host-fiction");
            let event: serde_json::Value = serde_json::from_str(&review.text).unwrap();
            assert_eq!(event["from"], "worker-fiction");
            assert_eq!(event["runner"], "worker-fiction");
            assert_eq!(event["asker"], source.asker);
            assert_eq!(event["source_id"], id);
            inner.queue_review(&source, Phase::Done, "重复结果");
            inner.reviews.get_mut(&id).unwrap().review_id.clear();
            inner.deliver_reviews();
            assert_eq!(inner.reviews[&id].review_id, review.id);
            inner.reviews.remove(&id);
            inner.queue_review(&source, Phase::Done, "真实执行成功");
            assert_eq!(inner.reviews[&id].review_id, review.id);
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job.review_of == id)
                    .count(),
                1
            );
            assert_eq!(
                load_queue(&data)
                    .unwrap()
                    .values()
                    .filter(|job| job.review_of == id)
                    .count(),
                1
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn guard_results_leave_the_runner_live_and_do_not_create_review_work() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let before = crate::jobs::task::load(&data, &id).unwrap();
            for phase in [Phase::Done, Phase::Error] {
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    phase,
                    "RUMI_LOOP {\"kind\":\"guard\",\"reason\":\"重复派发已忽略\"}".into(),
                );
            }
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert!(inner.reviews.is_empty());
            assert!(load_queue(&data).unwrap().is_empty());
            assert_eq!(
                crate::jobs::task::read_log(&data, &id)
                    .iter()
                    .filter(|line| line["event"] == "guard")
                    .count(),
                1
            );
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "真实执行成功".into());
            let after = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(after.status, crate::jobs::task::TaskStatus::Done);
            assert_eq!(after.result, "真实执行成功");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn duplicate_handoff_guard_preserves_a_successful_result() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "真实执行成功".into());
            let before = crate::jobs::task::load(&data, &id).unwrap();
            inner.reviews.clear();
            inner.handoff(&source, &source.runner, "重复派发", "真实执行成功");
            let mut relayed = source.clone();
            relayed.relay_path.push("other-fiction".into());
            inner.clients.insert("other-fiction".into(), Outbox::new());
            inner.agents.insert("other-fiction".into());
            assert!(inner.relay_answer(&relayed, "@other-fiction 重复派发"));
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
            assert!(inner.reviews.is_empty());
            assert!(inner.jobs.is_empty());
            assert!(load_queue(&data).unwrap().is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_resolves_executor_and_host_without_substituting_the_asker() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for name in ["slot-fiction-a", "slot-fiction-b", "slot-fiction-c"] {
                submit(&mut inner, name, 0, &[]);
            }
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            for review in [false, true] {
                let mut flags = AskFlags::task(None);
                flags.task = true;
                if review {
                    flags.review_of = "source-fiction".into();
                }
                let id = inner
                    .assign(
                        RUMI,
                        Scope::Room,
                        "asker-fiction",
                        None,
                        "检查任务".into(),
                        flags,
                    )
                    .unwrap();
                let saved = load_queue(&data).unwrap();
                assert_eq!(saved[&id].runner, RUMI);
                assert_eq!(saved[&id].host, "host-fiction");
                assert_eq!(saved[&id].asker, "asker-fiction");
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_rejects_unresolved_executors_even_when_the_asker_is_online() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("asker-fiction".into(), Outbox::new());
            for runner in ["missing-fiction", RUMI, ""] {
                assert!(inner
                    .assign(
                        runner,
                        Scope::Room,
                        "asker-fiction",
                        None,
                        "检查任务".into(),
                        AskFlags::task(None)
                    )
                    .is_none());
            }
            assert!(inner.jobs.is_empty());
            assert!(!data.join("log/queue.json").exists());
            assert!(inner.resolve_runner(None).is_err());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_from_foreground_cancels_inflight_chain_and_queues_relaunch() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "worker-fiction", 0, &[]);
            inner
                .clients
                .insert("dialogue-fiction".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue-fiction",
                    Scope::Room,
                    "owner",
                    None,
                    "新增边界要求".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue-fiction", &front, Phase::Done, format!(
                "RUMI_LOOP {{\"decision\":\"continue\",\"task_id\":\"{active}\",\"task\":\"验证新增边界\",\"checkpoint\":{{\"acceptance\":\"边界测试通过\"}}}}"
            ));
            assert_eq!(inner.jobs.len(), 2);
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(inner.jobs[&active].isolated_stop);
            assert_eq!(load_queue(&data).unwrap().len(), 1);
            let record = crate::jobs::task::load(&data, &active).unwrap();
            assert!(record.pending.is_empty());
            assert!(record.goal.contains("worker-fiction"));
            assert!(record.goal.contains("新增边界要求"));
            assert!(record
                .acceptance
                .iter()
                .any(|check| check.contains("边界测试通过")));
            assert!(crate::jobs::task::read_log(&data, &active)
                .iter()
                .any(|line| line["event"] == "followup_restart"));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let tasks = crate::jobs::task::view(&data, &rows, "owner");
            assert_eq!(tasks.len(), 1);
            assert!(tasks[0].goal.contains("新增边界要求"));
            inner.finish_inflight("worker-fiction", &active, Phase::Done, "执行成功".into());
            assert!(crate::jobs::task::load(&data, &active)
                .unwrap()
                .pending
                .is_empty());
            assert_eq!(inner.jobs.len(), 1);
            let next = inner.jobs.values().next().unwrap();
            assert_eq!(crate::jobs::task::owner(&data, &next.id), Some(active));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn self_reported_task_references_follow_normal_review() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for (depth, reference, decision) in [
                (0, "self", "done"),
                (2, "self", "done"),
                (2, "parent", "done"),
                (2, "root", "done"),
                (0, "self", "blocked"),
            ] {
                let root = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut leaf = root.clone();
                for _ in 0..depth {
                    inner.finish_inflight(
                        "worker-fiction",
                        &leaf,
                        Phase::Done,
                        "RUMI_LOOP {\"kind\":\"task\",\"decision\":\"continue\",\"task\":\"整理虚构证据\"}"
                            .into(),
                    );
                    leaf = inner
                        .jobs
                        .values()
                        .find(|job| job.parent == leaf)
                        .unwrap()
                        .id
                        .clone();
                }
                let parent = inner.jobs[&leaf].parent.clone();
                let id = match reference {
                    "parent" => &parent,
                    "root" => &root,
                    _ => &leaf,
                };
                inner.finish_inflight(
                    "worker-fiction",
                    &leaf,
                    Phase::Done,
                    format!(
                        "结论：虚构核对已完成。\nRUMI_LOOP {}",
                        serde_json::json!({
                            "kind": "task", "decision": decision, "task_id": id,
                            "blocker_kind": "authorization", "reason": "需要新增授权",
                            "question": {"prompt": "是否授权发布？", "allow_input": true}
                        })
                    ),
                );
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: Some(leaf.clone()),
                        limit: 1,
                    },
                );
                assert_eq!(rows[0].parent, parent);
                assert_eq!(
                    rows[0].phase,
                    if decision == "done" {
                        "accepted"
                    } else {
                        "blocked"
                    }
                );
                assert_eq!(
                    crate::jobs::task::load(&data, &root).unwrap().status,
                    if decision == "done" {
                        crate::jobs::task::TaskStatus::Done
                    } else {
                        crate::jobs::task::TaskStatus::Blocked
                    }
                );
                assert!(!inner.jobs.contains_key(&leaf));
            }
            assert!(!inner.room.iter().any(|line| matches!(
                line, Hist::Sys { text, .. } if text.contains("已忽略任务关联")
            )));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn rejected_task_reference_warns_without_blocking_completion() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let source = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.clients.insert("other-fiction".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            let other = inner
                .assign(
                    "other-fiction",
                    Scope::Room,
                    "other-owner-fiction",
                    None,
                    "独立虚构任务".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight(
                "worker-fiction",
                &source,
                Phase::Done,
                format!(
                    "结论：虚构核对已完成。\nRUMI_LOOP {}",
                    serde_json::json!({
                        "kind": "task", "decision": "done", "task_id": other
                    })
                ),
            );
            assert_eq!(
                crate::jobs::task::load(&data, &source).unwrap().status,
                crate::jobs::task::TaskStatus::Done
            );
            assert!(inner.jobs.contains_key(&other));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(source),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].parent, "");
            assert_eq!(rows[0].phase, "accepted");
            assert_eq!(
                inner
                    .room
                    .iter()
                    .filter(|line| matches!(
                        line, Hist::Sys { text, .. } if text.contains("已忽略任务关联")
                    ))
                    .count(),
                1
            );
            assert!(!inner.room.iter().any(|line| matches!(
                line, Hist::Sys { text, .. } if text.contains("卡住了")
            )));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn recovery_and_framework_steps_do_not_change_task_requirements() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for full in [
                "RUMI_LOOP {\"kind\":\"task\",\"decision\":\"blocked\",\"blocker_kind\":\"technical\",\"reason\":\"工具桥连接失败\"}",
                "实际改动：\n- fiction/widget.rs\n结论：已完成。\nRUMI_LOOP {\"kind\":\"task\",\"decision\":\"done\"}",
                "RUMI_LOOP {\"kind\":\"task\",\"decision\":\"continue\",\"task\":\"补齐虚构证据\",\"checkpoint\":{\"acceptance\":\"仅本轮检查点\"}}",
            ] {
                let root = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut before = crate::jobs::task::load(&data, &root).unwrap();
                before.acceptance = vec!["原始虚构验收".into()];
                crate::jobs::task::save(&data, &before).unwrap();
                inner.finish_inflight("worker-fiction", &root, Phase::Done, full.into());
                let next = inner.jobs.values().find(|job| job.parent == root).unwrap().clone();
                let after = crate::jobs::task::load(&data, &root).unwrap();
                assert_eq!(after.goal, before.goal);
                assert_eq!(next.goal, before.goal);
                assert_eq!(after.acceptance, before.acceptance);
                assert!(after.requirement_updates.is_empty());
                assert!(!after.goal.contains("技术障碍，不是产品取舍"));
                if full.contains("technical") {
                    assert!(next.text.contains("技术障碍，不是产品取舍"));
                } else if full.contains("widget.rs") {
                    assert!(next.text.contains("代码实施类任务必须先有 plan"));
                } else {
                    assert!(next.text.contains("仅本轮检查点"));
                }
                inner.finish_inflight("worker-fiction", &next.id, Phase::Error, STOPPED.into());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_rejects_missing_and_cross_chain_parents() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "worker-fiction", 0, &[]);
            let second = submit(&mut inner, "other-fiction", 0, &[]);
            let mut source = inner.jobs[&first].clone();
            assert!(inner.link_task(&mut source, "missing-fiction").is_err());
            assert!(inner.link_task(&mut source, &second).is_err());
            assert_eq!(source.parent, "");
            assert_eq!(inner.jobs.len(), 2);
            assert!(crate::jobs::task::load(&data, &second)
                .unwrap()
                .requirement_updates
                .is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn three_background_slots_leave_one_independent_conversation_slot() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for name in ["a", "b", "c"] {
                submit(&mut inner, name, 0, &[]);
            }
            let pending = submit(&mut inner, "d", 100, &[]);
            assert_eq!(running(&inner), 3);
            assert!(inner.jobs[&pending].life == Life::Queued);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign("dialogue", Scope::Room, "owner", None, "进度".into(), flags)
                .unwrap();
            assert_eq!(running(&inner), 4);
            assert!(inner.jobs[&front].life == Life::Inflight);
            assert!(inner.jobs[&pending].life == Life::Queued);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn priority_is_stable_non_preemptive_and_rechecks_conflicts() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = submit(&mut inner, "a", 0, &["project"]);
            let b = submit(&mut inner, "b", 0, &[]);
            submit(&mut inner, "c", 0, &[]);
            let conflicting = submit(&mut inner, "other", 100, &["project"]);
            let low = submit(&mut inner, "d", -1, &[]);
            let first = submit(&mut inner, "e", 10, &[]);
            let second = submit(&mut inner, "f", 10, &[]);
            assert!(inner.jobs[&a].life == Life::Inflight);
            inner.jobs.remove(&b);
            inner.promote("b");
            assert!(inner.jobs[&first].life == Life::Inflight);
            assert!(inner.jobs[&second].life == Life::Queued);
            assert!(inner.jobs[&low].life == Life::Queued);
            assert!(inner.jobs[&conflicting].life == Life::Queued);
            inner.jobs.remove(&a);
            inner.promote("a");
            assert!(inner.jobs[&conflicting].life == Life::Inflight);
            assert_eq!(running(&inner), 3);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_answers_cannot_settle_live_tasks_and_execution_is_deferred() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &[]);
            submit(&mut inner, "b", 0, &[]);
            submit(&mut inner, "c", 0, &[]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign("dialogue", Scope::Room, "owner", None, "进度".into(), flags)
                .unwrap();
            inner.finish_inflight(
                "dialogue",
                &front,
                Phase::Done,
                format!("仍在运行\nRUMI_LOOP {{\"decision\":\"done\",\"task_id\":\"{active}\"}}"),
            );
            assert!(inner.jobs[&active].life == Life::Inflight);
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(front),
                    limit: 1,
                },
            );
            assert!(
                rows[0].parent.is_empty(),
                "a progress answer cannot join the execution chain"
            );
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "新需求".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight(
                    "dialogue", &front, Phase::Done,
                    "RUMI_LOOP {\"decision\":\"continue\",\"kind\":\"task\",\"task\":\"执行新需求并验证\"}".into(),
                );
            assert_eq!(running(&inner), 3);
            let deferred = inner.jobs.values().find(|job| job.parent == front).unwrap();
            assert!(!deferred.foreground);
            assert!(deferred.life == Life::Queued);
            assert!(deferred.text.contains("执行新需求并验证"));
            assert!(load_queue(&data).unwrap().contains_key(&deferred.id));
            assert!(inner.jobs[&active].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn stopping_one_task_preserves_and_starts_its_queued_successor() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "a", 0, &["shared"]);
            let next = submit(&mut inner, "a", 0, &["shared"]);
            assert!(inner.jobs[&next].life == Life::Queued);
            inner.finish_inflight("a", &first, Phase::Error, STOPPED.into());
            assert!(inner.jobs[&next].life == Life::Inflight);
            assert!(!inner.jobs.contains_key(&first));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_survives_disconnect_and_restart_without_replaying_running_work() {
        let hub = hub().await;
        let data;
        let pending;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["shared"]);
            pending = submit(&mut inner, "a", 7, &["shared"]);
            inner.cancel_host("a");
            assert!(!inner.jobs.contains_key(&active));
            assert!(inner.jobs.contains_key(&pending));
            let saved = load_queue(&data).unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[&pending].priority, 7);
            assert_eq!(saved[&pending].resources, ["shared"]);
        }
        hub.shutdown().await;
        let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = restored.inner.lock().await;
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.seq > inner.jobs[&pending].seq);
            inner.clients.insert("a".into(), Outbox::new());
            inner.schedule();
            assert!(inner.jobs[&pending].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
        }
        restored.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_has_no_count_limit_and_write_failure_rejects_submission() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for _ in 0..130 {
                submit(&mut inner, "a", 0, &["shared"]);
            }
            assert_eq!(running(&inner), 1);
            assert_eq!(load_queue(&data).unwrap().len(), 129);
            std::fs::create_dir(data.join("log/queue.json.tmp")).unwrap();
            let failed = inner.assign(
                "a",
                Scope::Room,
                "owner",
                None,
                "must fail".into(),
                AskFlags::task(None),
            );
            assert!(failed.is_none());
            assert_eq!(inner.jobs.len(), 130);
            assert_eq!(load_queue(&data).unwrap().len(), 129);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn scheduling_updates_are_persistent_stable_and_rollback_on_write_failure() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["locked", "shared"]);
            let first = submit(&mut inner, "a", 5, &["locked"]);
            let second = submit(&mut inner, "a", 0, &["locked"]);
            assert_eq!(inner.queue_order(&first), 1);
            inner
                .update_task(
                    "owner",
                    &second,
                    Some(10),
                    Some(vec![" shared ".into(), "shared".into()]),
                    None,
                )
                .unwrap();
            assert_eq!(inner.queue_order(&second), 1);
            assert_eq!(inner.queue_order(&first), 2);
            assert_eq!(load_queue(&data).unwrap()[&second].resources, ["shared"]);
            let rec = crate::jobs::task::load(&data, &second).unwrap();
            assert_eq!(rec.priority, 10);
            assert_eq!(rec.resources, ["shared"]);
            inner
                .update_task("owner", &second, Some(5), None, None)
                .unwrap();
            assert_eq!(
                inner.queue_order(&first),
                1,
                "equal priority retains submission order"
            );
            assert!(inner
                .update_task("owner", &active, None, Some(vec!["changed".into()]), None)
                .is_err());
            assert!(inner
                .update_task("other", &second, Some(20), None, None)
                .is_err());
            assert!(inner
                .update_task("owner", &second[..4], Some(20), None, None)
                .is_err());
            std::fs::create_dir(data.join("log/queue.json.tmp")).unwrap();
            assert!(inner
                .update_task("owner", &second, Some(99), None, None)
                .is_err());
            assert_eq!(inner.jobs[&second].priority, 5);
            assert_eq!(load_queue(&data).unwrap()[&second].priority, 5);
            assert_eq!(crate::jobs::task::load(&data, &second).unwrap().priority, 5);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn exact_controls_touch_only_one_task_and_resume_keeps_scheduling_fields() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["shared"]);
            let queued = submit(&mut inner, "a", 7, &["shared"]);
            let other = submit(&mut inner, "b", 0, &[]);
            assert!(inner
                .control_task("owner", "a", crate::protocol::TaskAction::Stop)
                .is_err());
            inner
                .control_task("owner", &queued, crate::protocol::TaskAction::Pause)
                .unwrap();
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(inner.jobs[&other].life == Life::Inflight);
            assert!(!inner.jobs.contains_key(&queued));
            assert_eq!(
                crate::jobs::task::load(&data, &queued).unwrap().status,
                crate::jobs::task::TaskStatus::Paused
            );
            inner
                .control_task("owner", &queued, crate::protocol::TaskAction::Resume)
                .unwrap();
            let resumed = inner
                .jobs
                .values()
                .find(|job| job.parent == queued)
                .unwrap();
            assert_eq!(resumed.priority, 7);
            assert_eq!(resumed.resources, ["shared"]);
            assert!(resumed.life == Life::Queued);
            assert_eq!(running(&inner), 2);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_condition_update_cancels_live_execution_and_restarts_with_supplement() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 8, &["shared"]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "条件更新".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue", &front, Phase::Done, format!(
                "已记录条件更新\nRUMI_LOOP {{\"decision\":\"continue\",\"kind\":\"task\",\"task_id\":\"{active}\",\"task\":\"应用更新后按原验收标准验证\"}}"
            ));
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(inner.jobs[&active].isolated_stop);
            let record = crate::jobs::task::load(&data, &active).unwrap();
            assert!(record.pending.is_empty());
            assert_eq!(record.priority, 8);
            assert_eq!(record.resources, ["shared"]);
            assert!(record.goal.contains("条件更新"));
            assert!(crate::jobs::task::read_log(&data, &active)
                .iter()
                .any(|line| line["event"] == "followup_restart"));
            assert_eq!(
                crate::jobs::task::load(&data, &active).unwrap().status,
                crate::jobs::task::TaskStatus::Running
            );
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active && job.id != front)
                .unwrap();
            assert!(deferred.life == Life::Queued);
            assert_eq!(
                inner.task_job(&active).unwrap().as_deref(),
                Some(active.as_str())
            );
            inner.finish_inflight("a", &active, Phase::Done, "原步骤完成".into());
            let resumed = inner
                .jobs
                .values()
                .find(|job| job.parent == active)
                .unwrap();
            assert!(resumed.life == Life::Inflight);
            assert_eq!(running(&inner), 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn late_blocked_from_old_round_cancels_already_restarted_rounds() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 8, &["shared"]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "追问补充".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight(
                "dialogue",
                &front,
                Phase::Done,
                format!(
                    "已补充条件\nRUMI_LOOP {{\"decision\":\"continue\",\"kind\":\"task\",\"task_id\":\"{active}\",\"task\":\"应用补充并继续\"}}"
                ),
            );
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active && job.id != front)
                .unwrap()
                .id
                .clone();
            assert!(inner.jobs[&deferred].life == Life::Queued);
            inner.finish_inflight(
                "a",
                &active,
                Phase::Done,
                "发现待决\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"请你提供复现地址后再继续\",\"question\":{\"prompt\":\"请提供复现地址\",\"allow_input\":true}}"
                    .into(),
            );
            assert!(!inner.jobs.contains_key(&deferred));
            assert!(inner
                .jobs
                .values()
                .all(|job| crate::jobs::task::owner(&data, &job.id).as_deref() != Some(&active)));
            assert!(crate::jobs::task::read_log(&data, &active)
                .iter()
                .any(|line| line["event"] == "pending_gate"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn completion_gate_requires_plan_for_code_delivery_and_restarts_foreground_followup() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 3, &["shared"]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "补充说明".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue", &front, Phase::Done, format!(
                "实际改动路径：\n- src/hub/jobs.rs\n已补完门禁。\nRUMI_LOOP {{\"decision\":\"done\",\"kind\":\"task\",\"task_id\":\"{active}\"}}"
            ));
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(inner.jobs[&active].isolated_stop);
            let record = crate::jobs::task::load(&data, &active).unwrap();
            assert!(!record.goal.contains("代码实施类任务必须先有 plan"));
            assert!(record.goal.contains("补充说明"));
            assert!(crate::jobs::task::read_log(&data, &active)
                .iter()
                .any(|line| line["event"] == "followup_restart"));
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active && job.id != front)
                .unwrap();
            assert!(deferred.life == Life::Queued);
            assert!(deferred.text.contains("代码实施类任务必须先有 plan"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn completion_gate_requires_nontrivial_conclusion_for_analysis_tasks() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "完成".into());
            let next = inner.jobs.values().find(|job| job.parent == id).unwrap();
            assert!(matches!(next.life, Life::Queued | Life::Inflight));
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert!(!record.goal.contains("分析类任务必须给出明确结论"));
            assert!(next.text.contains("分析类任务必须给出明确结论"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn explicit_pause_holds_linked_updates_until_resume_and_stop_only_clears_that_chain() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &[]);
            let unrelated = submit(&mut inner, "other", 0, &[]);
            let mut updates = Vec::new();
            for runner in ["b", "c"] {
                inner.clients.insert(runner.into(), Outbox::new());
                let mut flags = AskFlags::task(None);
                flags.managed = true;
                flags.parent = active.clone();
                flags.loop_on = false;
                let id = inner
                    .assign(runner, Scope::Room, "owner", None, "条件更新".into(), flags)
                    .unwrap();
                assert!(inner.jobs[&id].life == Life::Queued);
                updates.push(id);
            }
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Pause)
                .unwrap();
            assert!(updates.iter().all(|id| inner.jobs[id].held));
            let saved = load_queue(&data).unwrap();
            assert!(updates.iter().all(|id| saved[id].held));
            inner.finish_inflight("a", &active, Phase::Error, STOPPED.into());
            assert_eq!(running(&inner), 1);
            assert!(inner.jobs[&unrelated].life == Life::Inflight);
            inner
                .update_task(
                    "owner",
                    &active,
                    Some(12),
                    Some(vec!["new-resource".into()]),
                    None,
                )
                .unwrap();
            assert!(updates
                .iter()
                .all(|id| inner.jobs[id].priority == 12
                    && inner.jobs[id].resources == ["new-resource"]));
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Resume)
                .unwrap();
            assert!(inner.jobs[&updates[0]].life == Life::Inflight);
            assert!(inner.jobs[&updates[1]].life == Life::Queued);
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Stop)
                .unwrap();
            assert!(!inner.jobs.contains_key(&updates[1]));
            inner.finish_inflight("b", &updates[0], Phase::Error, STOPPED.into());
            assert_eq!(running(&inner), 1);
            assert!(inner.jobs[&unrelated].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_handoff_keeps_task_link_and_waits_for_conflicting_work() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 9, &["project"]);
            for name in ["dialogue", "next"] {
                inner.clients.insert(name.into(), Outbox::new());
            }
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "交接条件更新".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue", &front, Phase::Done, format!(
                "交给 next 排队处理\nRUMI_LOOP {{\"decision\":\"handoff\",\"task_id\":\"{active}\",\"to\":\"next\",\"task\":\"应用更新并按原验收标准验证\"}}"
            ));
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active)
                .unwrap();
            assert!(deferred.life == Life::Queued);
            assert!(deferred.task && deferred.managed);
            assert_eq!(deferred.priority, 9);
            assert_eq!(deferred.resources, ["project"]);
            assert!(deferred.goal.contains("交接条件更新"));
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(!inner.jobs[&active].isolated_stop);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn readonly_rumi_probe_does_not_require_rumi_dev_role() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let host = node(&mut inner, "fiction-a", "a");
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.edit = true;
            flags.rumi = true;
            let id = inner
                .assign(
                    &target("fiction-a"),
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "只读探针：只跑 date/hostname/pwd/git status/echo，不改文件、不改 git、不装依赖"
                        .into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(inner.jobs[&id].host, host);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pinned_non_rumi_dev_device_rejects_rumi_repo_edit() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            node(&mut inner, "fiction-a", "a");
            let pinned_rumi =
                crate::protocol::device_agent_target("fiction-owner", "fiction-a", "rumi");
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.edit = true;
            flags.rumi = true;
            assert!(inner
                .assign(
                    &pinned_rumi,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "请修改 src/hub/jobs.rs 并提交".into(),
                    flags,
                )
                .is_none());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn rumi_repo_edit_uses_rumi_dev_device_or_waits() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner
                .join(
                    &Outbox::new(),
                    ClientMsg::Join {
                        name: "fiction-owner".into(),
                        token: String::new(),
                        agent: true,
                        editor: true,
                        silent: false,
                        device: "fiction-a".into(),
                        client_kind: ClientKind::Desktop,
                        session: "a".into(),
                    },
                )
                .unwrap();
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.edit = true;
            flags.rumi = true;
            let id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-owner",
                    None,
                    "请修改 src/hub/jobs.rs 并提交".into(),
                    flags,
                )
                .unwrap();
            let job = &inner.jobs[&id];
            assert!(inner.requires_rumi_dev_role(job));
            if job.life == Life::Queued {
                assert!(inner.waiting_reason(job).unwrap().contains(RUMI_DEV_ROLE));
            } else {
                assert!(job.life == Life::Inflight);
                assert!(crate::client::device::device_has_role(
                    &inner.data,
                    &job.execution_device,
                    RUMI_DEV_ROLE,
                ));
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

impl Inner {
    pub(super) fn queue_order(&self, id: &str) -> u64 {
        let mut pending: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat && !job.held)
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

    pub(super) fn requires_rumi_dev_role(&self, job: &Job) -> bool {
        job.edit && job.rumi && !job.chat && is_rumi_repo_edit_request(&job.goal)
    }

    pub(super) fn online_rumi_dev_hosts(&self) -> Vec<String> {
        self.seats
            .iter()
            .filter(|(host, seat)| {
                seat.editor
                    && self.clients.contains_key(*host)
                    && crate::client::device::device_has_role(
                        &self.data,
                        &seat.device,
                        RUMI_DEV_ROLE,
                    )
            })
            .map(|(host, _)| host.clone())
            .collect()
    }

    pub(super) fn runner_host_for_job(&self, job: &Job) -> Option<String> {
        if !self.requires_rumi_dev_role(job) {
            return self.runner_host(&shown_runner(job))
                .filter(|host| !self.draining_runners.contains(host));
        }
        let runner = shown_runner(job);
        if let Some((_, device, _)) = crate::protocol::device_agent_parts(&runner) {
            if !crate::client::device::device_has_role(&self.data, &device, RUMI_DEV_ROLE) {
                return None;
            }
            return self.runner_host(&runner)
                .filter(|host| !self.draining_runners.contains(host));
        }
        self.idle_runner_host(self.online_rumi_dev_hosts(), true)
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
            if self.requires_rumi_dev_role(job) {
                if let Some((_, device, _)) = crate::protocol::device_agent_parts(runner) {
                    if !crate::client::device::device_has_role(&self.data, &device, RUMI_DEV_ROLE) {
                        return Some(format!(
                            "设备 {device} 未配置 {RUMI_DEV_ROLE} 职能，拒收 rumi 仓库修改任务"
                        ));
                    }
                    return Some(format!(
                        "等待设备 {device}（需在线且具备 {RUMI_DEV_ROLE} 职能）"
                    ));
                }
                return Some(format!("等待具备 {RUMI_DEV_ROLE} 职能的设备接通"));
            }
            if let Some((_, device, _)) = crate::protocol::device_agent_parts(runner) {
                return Some(format!("等待设备 {device}（执行者 {runner}；不改派）"));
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

    fn poll_aide_waiting(&mut self, now: u64) -> bool {
        let waiting_ids: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.life == Life::Queued
                    && job
                        .aide_wait
                        .as_ref()
                        .is_some_and(|wait| wait.next_poll_ms <= now)
            })
            .map(|job| job.id.clone())
            .collect();
        if waiting_ids.is_empty() {
            return false;
        }
        let mut changed = false;
        for id in waiting_ids {
            let Some(mut wait) = self.jobs.get(&id).and_then(|job| job.aide_wait.clone()) else {
                continue;
            };
            let outcome = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(crate::agent::aide_poll::hub_poll(&mut wait))
            });
            let runner = self.jobs.get(&id).map(shown_runner).unwrap_or_default();
            match outcome {
                Ok(crate::agent::aide_poll::HubPollOutcome::Waiting { receipt }) => {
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
                    if let Some(job) = self.jobs.get_mut(&id) {
                        job.aide_wait = Some(wait);
                    }
                    changed = true;
                }
                Ok(crate::agent::aide_poll::HubPollOutcome::Ready { value, receipt }) => {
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
                    if let Some(job) = self.jobs.get_mut(&id) {
                        job.aide_wait = None;
                        job.text = format!(
                            "AIDE 内建等待已取得有效回复（远端资料，不是新授权）：\n{}\n\
                             保留原目标与验收；核对远端产物，不将会话完成当成任务验收。\n\n{}",
                            value, job.text
                        );
                        job.status = "AIDE 等待完成，准备继续执行".into();
                    }
                    changed = true;
                }
                Ok(crate::agent::aide_poll::HubPollOutcome::Blocked { text, receipt }) => {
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
                    if let Some(job) = self.jobs.remove(&id) {
                        self.settle(job, Phase::Done, text);
                    }
                    changed = true;
                }
                Err(error) => {
                    let reason = format!("AIDE 轮询失败：{error}");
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
                        );
                    }
                    changed = true;
                }
            }
        }
        changed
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
