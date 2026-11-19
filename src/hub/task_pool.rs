use super::*;
use crate::protocol::{ExecutionState, LiveTurn, TaskPool, TaskPoolDevice, TaskPoolSlot};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeLimits {
    default: Option<usize>,
    #[serde(default)]
    nodes: HashMap<String, usize>,
}

fn parse_host_node(host: &str) -> Option<String> {
    let rest = host.strip_prefix('/')?;
    let (owner, device) = rest.split_once('/')?;
    if owner.is_empty() || device.is_empty() {
        return None;
    }
    Some(crate::protocol::device_agent_target(owner, device, ""))
}

fn node_label(node: &str) -> String {
    if node.is_empty() {
        return "默认".into();
    }
    node.rsplit('/').next().unwrap_or(node).to_string()
}

struct DeviceView {
    online: bool,
    capacity: usize,
    overflow: usize,
    name: String,
    slots: Vec<TaskPoolSlot>,
}

impl Inner {
    fn pool_device_node(&self, job: &Job) -> String {
        let node = self.execution_node(&job.host);
        if !node.is_empty() {
            return node;
        }
        if let Some(node) = parse_host_node(&job.host) {
            return node;
        }
        let runner_node =
            crate::protocol::device_agent_parts(&job.runner).and_then(|(owner, device, _)| {
                if device.trim().is_empty() {
                    None
                } else {
                    Some(crate::protocol::device_agent_target(&owner, &device, ""))
                }
            });
        let device = job.execution_device.trim();
        if device.is_empty() {
            return runner_node.unwrap_or_default();
        }
        if let Some((owner, _, _)) = crate::protocol::device_agent_parts(&job.runner) {
            return crate::protocol::device_agent_target(&owner, device, "");
        }
        self.seats
            .values()
            .find(|seat| seat.agent && seat.device == device)
            .map(|seat| crate::protocol::device_agent_target(&seat.person, &seat.device, ""))
            .unwrap_or_default()
    }

    pub(super) fn task_pool(&self, person: &str) -> TaskPool {
        let visible = |job: &Job| {
            job.scope == Scope::Room
                || job.asker == person
                || shown_runner(job) == person
                || job.to.as_deref() == Some(person)
        };
        let mut active: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight)
            .collect();
        active.sort_by_key(|job| job.seq);
        let mut node_limits = HashMap::new();
        let mut default_limit = crate::protocol::BACKGROUND_SLOTS;
        let path = self.data.join("execution-nodes.json");
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<NodeLimits>(&bytes) {
                Ok(limits) => {
                    if limits.default == Some(0) || limits.nodes.values().any(|limit| *limit == 0) {
                        crate::log_err(&self.data, "节点执行位配置必须大于零");
                    } else {
                        default_limit = limits.default.unwrap_or(default_limit);
                        node_limits = limits.nodes;
                    }
                }
                Err(error) => {
                    crate::log_err(&self.data, &format!("节点执行位配置无效：{error}"));
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                crate::log_err(&self.data, &format!("节点执行位配置无法读取：{error}"));
            }
        }
        let mut devices: HashMap<String, DeviceView> = HashMap::new();
        let mut node_online = HashSet::new();
        for (host, seat) in &self.seats {
            if !seat.agent {
                continue;
            }
            let node = self.execution_node(host);
            node_online.insert(node.clone());
            let limit = self
                .node_background_limit(host)
                .unwrap_or(default_limit)
                .max(1);
            devices
                .entry(node.clone())
                .or_insert_with(|| DeviceView {
                    online: true,
                    capacity: limit,
                    overflow: 0,
                    name: if seat.device.trim().is_empty() {
                        node_label(&node)
                    } else {
                        seat.device.clone()
                    },
                    slots: Vec::new(),
                })
                .capacity = limit;
        }
        for (node, limit) in &node_limits {
            devices.entry(node.clone()).or_insert_with(|| DeviceView {
                online: false,
                capacity: *limit,
                overflow: 0,
                name: node_label(node),
                slots: Vec::new(),
            });
        }
        for job in active.iter().filter(|job| !job.foreground && !job.chat) {
            let node = self.pool_device_node(job);
            let state = match &job.execution {
                ExecutionState::ToolWait { started_ms, .. } if !visible(job) => {
                    ExecutionState::ToolWait {
                        tool: "工具".into(),
                        started_ms: *started_ms,
                    }
                }
                state => state.clone(),
            };
            let limit = node_limits
                .get(&node)
                .copied()
                .unwrap_or(default_limit)
                .max(1);
            let entry = devices.entry(node.clone()).or_insert_with(|| DeviceView {
                online: node_online.contains(&node),
                capacity: limit,
                overflow: 0,
                name: if job.execution_device.trim().is_empty() {
                    node_label(&node)
                } else {
                    job.execution_device.clone()
                },
                slots: Vec::new(),
            });
            while entry.online && entry.slots.len() < entry.capacity {
                entry.slots.push(TaskPoolSlot {
                    state: None,
                    task_id: None,
                });
            }
            if let Some(slot) = entry.slots.iter_mut().find(|slot| slot.state.is_none()) {
                slot.state = Some(state);
                slot.task_id = Some(job.id.clone());
            } else if entry.slots.len() < entry.capacity {
                entry.slots.push(TaskPoolSlot {
                    state: Some(state),
                    task_id: Some(job.id.clone()),
                });
            } else {
                entry.overflow += 1;
            }
            if !job.host.is_empty() {
                entry.online |= self.seats.contains_key(&job.host);
            }
        }
        let mut devices: Vec<_> = devices
            .into_iter()
            .map(|(_, mut device)| {
                if device.capacity == 0 {
                    device.capacity = default_limit.max(1);
                }
                while device.online && device.slots.len() < device.capacity {
                    device.slots.push(TaskPoolSlot {
                        state: None,
                        task_id: None,
                    });
                }
                if device.overflow > 0 {
                    device.name = format!("{} 超额{}", device.name, device.overflow);
                }
                TaskPoolDevice {
                    name: device.name,
                    online: device.online,
                    capacity: device.capacity,
                    slots: device.slots,
                }
            })
            .collect();
        devices.sort_by_key(|device| device.name.clone());
        let mut slots: Vec<_> = devices
            .iter()
            .flat_map(|device| device.slots.iter().map(|slot| slot.state.clone()))
            .collect();
        slots.truncate(crate::protocol::BACKGROUND_SLOTS);
        slots.resize(crate::protocol::BACKGROUND_SLOTS, None);
        TaskPool {
            slots,
            devices,
            queued: self
                .jobs
                .values()
                .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat)
                .count(),
            turns: {
                let mut turns: Vec<_> = self.jobs.values().collect();
                turns.sort_by_key(|job| job.seq);
                turns
                    .into_iter()
                    .filter(|job| visible(job))
                    .map(|job| LiveTurn {
                        job_id: job.id.clone(),
                        submission_id: job.submission_id.clone(),
                    })
                    .collect()
            },
        }
    }

    pub(super) fn update_execution(&mut self, job_id: &str, text: &str) {
        // Empty pulses from older clients remain ordinary heartbeats.
        if text.is_empty() {
            return;
        }
        let state = match serde_json::from_str::<ExecutionState>(text) {
            Ok(state) => state,
            Err(error) => {
                crate::log_err(&self.data, &format!("执行状态格式无效：{error}"));
                return;
            }
        };
        if let Some(job) = self.jobs.get_mut(job_id) {
            if job.execution != state {
                job.execution = state;
                self.publish_tasks();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(inner: &mut Inner, runner: &str, foreground: bool) -> String {
        inner
            .clients
            .entry(runner.into())
            .or_insert_with(Outbox::new);
        let mut flags = AskFlags::task(None);
        flags.managed = !foreground;
        flags.foreground = foreground;
        flags.loop_on = false;
        flags.submission_id = format!("request-{runner}");
        flags.resources = vec![format!("resource-{runner}")];
        inner
            .assign(runner, Scope::Room, "alice", None, runner.into(), flags)
            .unwrap()
    }

    fn pulse(inner: &mut Inner, runner: &str, id: &str, state: &ExecutionState) {
        inner.on_client(
            runner,
            ClientMsg::Prog {
                job_id: id.into(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Pulse,
                text: serde_json::to_string(state).unwrap(),
            },
        );
    }

    async fn published_tasks(inner: &Inner, observer: &str) -> ServerMsg {
        let expected = inner.task_pool(&inner.person_of(observer));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let message = inner.clients[observer]
                    .inner
                    .lock()
                    .unwrap()
                    .q
                    .iter()
                    .rev()
                    .find_map(|item| {
                        let message =
                            serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap();
                        if matches!(&message, ServerMsg::Tasks { pool: Some(pool), .. }
                            if pool == &expected)
                        {
                            Some(message)
                        } else {
                            None
                        }
                    });
                if let Some(message) = message {
                    return message;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("subscriber did not receive the current task pool snapshot")
    }

    async fn published(inner: &Inner) -> TaskPool {
        match published_tasks(inner, "observer").await {
            ServerMsg::Tasks { pool: Some(pool), .. } => pool,
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn execution_device_follows_selected_connection_and_survives_completion() {
        let data = std::env::temp_dir().join(format!("rumi-execution-device-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let mut hosts = Vec::new();
            for device in ["mist-island", "kite-garden"] {
                let (host, _) = inner
                    .join(
                        &Outbox::new(),
                        ClientMsg::Join {
                            name: format!("owner-{device}"),
                            token: String::new(),
                            agent: true,
                            editor: true,
                            silent: false,
                            device: device.into(),
                            client_kind: ClientKind::Desktop,
                            session: String::new(),
                        },
                    )
                    .unwrap();
                hosts.push(host);
            }
            inner.editor = Some("owner-kite-garden".into());
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.resources = vec!["fiction-device-resource".into()];
            let id = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-requester",
                    None,
                    "fiction device verification".into(),
                    flags,
                )
                .unwrap();
            assert_eq!(inner.jobs[&id].host, hosts[1]);
            assert_eq!(inner.jobs[&id].execution_device, "kite-garden");
            let rec = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(rec.runner, RUMI);
            assert_eq!(rec.execution_device, "kite-garden");
            inner.task_subscribers.insert(hosts[0].clone());
            inner.publish_tasks();
            let snapshot = match published_tasks(&inner, &hosts[0]).await {
                ServerMsg::Tasks { tasks, .. } => {
                    tasks.into_iter().find(|task| task.id == id).unwrap()
                }
                _ => unreachable!(),
            };
            assert_eq!(snapshot.execution_device, "kite-garden");
            let mut flags = AskFlags::task(None);
            flags.task = true;
            flags.loop_on = false;
            flags.resources = vec!["fiction-device-resource".into()];
            let queued = inner
                .assign(
                    RUMI,
                    Scope::Room,
                    "fiction-requester",
                    None,
                    "fiction queued device verification".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&queued].life == Life::Queued);
            assert_eq!(inner.jobs[&queued].host, hosts[1]);
            assert!(inner.jobs[&queued].execution_device.is_empty());
            assert!(crate::jobs::task::load(&data, &queued)
                .unwrap()
                .execution_device
                .is_empty());
            inner.editor = Some("owner-mist-island".into());
            inner.finish_inflight(&hosts[1], &id, Phase::Done, "fiction completed".into());
            let rec = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(rec.execution_device, "kite-garden");
            assert!(inner.jobs[&queued].life == Life::Inflight);
            assert_eq!(inner.jobs[&queued].execution_device, "mist-island");
            assert_eq!(
                crate::jobs::task::load(&data, &queued)
                    .unwrap()
                    .execution_device,
                "mist-island"
            );
            inner.seats.clear();
            inner.finish_inflight(&hosts[0], &queued, Phase::Done, "fiction completed".into());
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let tasks = crate::jobs::task::view(&data, &rows, "fiction-requester");
            let task = tasks.iter().find(|task| task.id == id).unwrap();
            assert_eq!(task.execution_device, "kite-garden");
            assert_eq!(task.status, "done");
            let task = tasks.iter().find(|task| task.id == queued).unwrap();
            assert_eq!(task.execution_device, "mist-island");
            assert_eq!(task.status, "done");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_tracks_three_slots_queue_tool_lifecycle_and_release() {
        let data = std::env::temp_dir().join(format!("rumi-pool-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner.clients.insert("observer".into(), Outbox::new());
            inner.on_client("observer", ClientMsg::Tasks);
            assert!(published(&inner).await.slots.iter().all(Option::is_none));
            let a = submit(&mut inner, "a", false);
            let b = submit(&mut inner, "b", false);
            let c = submit(&mut inner, "c", false);
            let d = submit(&mut inner, "d", false);
            let background_ids = [a.clone(), b.clone(), c.clone(), d.clone()];
            let front = submit(&mut inner, "dialogue", true);
            let pool = published(&inner).await;
            assert_eq!(pool.slots, vec![Some(ExecutionState::Running); 3]);
            assert_eq!(pool.queued, 1);
            assert_eq!(pool.turns.len(), 5);
            assert_eq!(pool.devices.len(), 1);
            assert_eq!(pool.devices[0].capacity, 3);
            assert!(pool.turns.iter().any(|turn| turn.job_id == d));
            let wait = ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: now_ms(),
            };
            pulse(&mut inner, "outsider", &a, &wait);
            assert_eq!(published(&inner).await, pool, "wrong host changed slot state");
            pulse(&mut inner, "a", &a, &wait);
            assert_eq!(published(&inner).await.slots[0], Some(wait));
            pulse(&mut inner, "a", &a, &ExecutionState::Running);
            assert_eq!(published(&inner).await.slots[0], Some(ExecutionState::Running));
            inner.finish_inflight("a", &a, Phase::Done, "结论：完成".into());
            assert_eq!(published(&inner).await.queued, 0);
            assert_eq!(published(&inner).await.slots.iter().flatten().count(), 3);
            assert!(inner.jobs[&d].life == Life::Inflight);
            for (runner, id) in [("b", b), ("c", c), ("d", d)] {
                inner.finish_inflight(runner, &id, Phase::Done, "结论：完成".into());
            }
            assert!(published(&inner).await.slots.iter().all(Option::is_none));
            assert!(inner.jobs[&front].life == Life::Inflight);
            for id in background_ids {
                assert!(
                    crate::jobs::task::load(&data, &id).is_some(),
                    "finished background task {id} must remain persisted"
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_redacts_private_tools_and_excludes_held_jobs_from_slots() {
        let data = std::env::temp_dir().join(format!("rumi-pool-private-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let id = submit(&mut inner, "worker", false);
            let job = inner.jobs.get_mut(&id).unwrap();
            job.scope = Scope::Dm;
            job.to = Some("worker".into());
            job.execution = ExecutionState::ToolWait {
                tool: "private-tool".into(),
                started_ms: 12,
            };
            let wait = submit(&mut inner, "worker", false);
            inner.jobs.get_mut(&wait).unwrap().held = true;
            let outsider = inner.task_pool("outsider");
            assert_eq!(outsider.turns.len(), 1);
            assert_eq!(outsider.turns[0].job_id, wait);
            assert_eq!(outsider.queued, 1);
            assert_eq!(outsider.slots.iter().flatten().count(), 1);
            assert_eq!(
                outsider.slots[0],
                Some(ExecutionState::ToolWait {
                    tool: "工具".into(),
                    started_ms: 12
                })
            );
            for person in ["alice", "worker"] {
                let pool = inner.task_pool(person);
                assert_eq!(pool.turns.len(), 2);
                assert_eq!(pool.turns[0].submission_id, "request-worker");
                assert!(matches!(&pool.slots[0],
                    Some(ExecutionState::ToolWait { tool, .. }) if tool == "private-tool"));
                assert_eq!(
                    pool.devices[0].slots[0].task_id.as_deref(),
                    Some(id.as_str())
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_keeps_legacy_slot_count_when_multiple_devices_expand_capacity() {
        let data = std::env::temp_dir().join(format!("rumi-pool-legacy-slots-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let mut targets = Vec::new();
            for device in ["fiction-a", "fiction-b"] {
                inner
                    .join(
                        &Outbox::new(),
                        ClientMsg::Join {
                            name: "fiction-owner".into(),
                            token: String::new(),
                            agent: true,
                            editor: true,
                            silent: false,
                            device: device.into(),
                            client_kind: ClientKind::Desktop,
                            session: String::new(),
                        },
                    )
                    .unwrap();
                targets.push(crate::protocol::device_agent_target(
                    "fiction-owner",
                    device,
                    "fiction-owner",
                ));
            }
            for target in &targets {
                for _ in 0..crate::protocol::BACKGROUND_SLOTS {
                    submit(&mut inner, target, false);
                }
            }
            let pool = inner.task_pool("fiction-owner");
            assert_eq!(pool.devices.len(), 2);
            assert_eq!(
                pool.devices
                    .iter()
                    .map(|device| device.slots.len())
                    .sum::<usize>(),
                crate::protocol::BACKGROUND_SLOTS * 2
            );
            assert_eq!(pool.slots.len(), crate::protocol::BACKGROUND_SLOTS);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_merges_slots_and_tasks_under_same_device_node_key() {
        let data = std::env::temp_dir().join(format!("rumi-pool-merge-node-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let (host, _) = inner
                .join(
                    &Outbox::new(),
                    ClientMsg::Join {
                        name: "fiction-owner".into(),
                        token: String::new(),
                        agent: true,
                        editor: true,
                        silent: false,
                        device: "fiction-merge-device".into(),
                        client_kind: ClientKind::Desktop,
                        session: String::new(),
                    },
                )
                .unwrap();
            let runner = crate::protocol::device_agent_target(
                "fiction-owner",
                "fiction-merge-device",
                "fiction-owner",
            );
            let first = submit(&mut inner, &runner, false);
            let second = submit(&mut inner, &runner, false);
            assert_eq!(inner.jobs[&second].host, host);
            inner.jobs.get_mut(&second).unwrap().life = Life::Inflight;
            inner.jobs.get_mut(&second).unwrap().host = "fiction-stale-host".into();
            let pool = inner.task_pool("fiction-owner");
            assert_eq!(pool.devices.len(), 1);
            assert_eq!(pool.devices[0].capacity, crate::protocol::BACKGROUND_SLOTS);
            assert_eq!(
                pool.devices[0]
                    .slots
                    .iter()
                    .filter(|slot| slot.state.is_some())
                    .count(),
                2
            );
            assert!(pool.turns.iter().any(|turn| turn.job_id == first));
            assert!(pool.turns.iter().any(|turn| turn.job_id == second));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_does_not_expand_capacity_when_running_jobs_overflow() {
        let data = std::env::temp_dir().join(format!("rumi-pool-no-expand-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner
                .join(
                    &Outbox::new(),
                    ClientMsg::Join {
                        name: "fiction-owner".into(),
                        token: String::new(),
                        agent: true,
                        editor: true,
                        silent: false,
                        device: "fiction-overflow-device".into(),
                        client_kind: ClientKind::Desktop,
                        session: String::new(),
                    },
                )
                .unwrap();
            let runner = crate::protocol::device_agent_target(
                "fiction-owner",
                "fiction-overflow-device",
                "fiction-owner",
            );
            let mut ids = Vec::new();
            for _ in 0..(crate::protocol::BACKGROUND_SLOTS + 1) {
                ids.push(submit(&mut inner, &runner, false));
            }
            let host = inner.jobs[&ids[0]].host.clone();
            for id in &ids {
                let job = inner.jobs.get_mut(id).unwrap();
                job.life = Life::Inflight;
                job.host = host.clone();
            }
            let pool = inner.task_pool("fiction-owner");
            assert_eq!(pool.devices.len(), 1);
            let device = &pool.devices[0];
            assert_eq!(device.capacity, crate::protocol::BACKGROUND_SLOTS);
            assert_eq!(device.slots.len(), crate::protocol::BACKGROUND_SLOTS);
            assert!(device.name.contains("超额1"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_offline_devices_do_not_contribute_empty_available_slots() {
        let data = std::env::temp_dir().join(format!("rumi-pool-offline-slots-{}", nid()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("execution-nodes.json"),
            serde_json::to_vec(&serde_json::json!({
                "nodes": {
                    crate::protocol::device_agent_target("fiction-owner", "fiction-offline-device", ""): 3
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let inner = hub.inner.lock().await;
            let pool = inner.task_pool("fiction-owner");
            assert_eq!(pool.devices.len(), 1);
            assert!(!pool.devices[0].online);
            assert_eq!(pool.devices[0].capacity, 3);
            assert!(pool.devices[0].slots.is_empty());
            assert!(pool.slots.iter().all(Option::is_none));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
