use super::*;
use rumi_core::protocol::{ExecutionState, LiveTurn, TaskPool, TaskPoolDevice, TaskPoolSlot};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeLimits {
    default: Option<usize>,
    #[serde(default)]
    nodes: HashMap<String, usize>,
    /// 定时任务专用槽位（视图只用任务槽，这里认下键以免配置被拒）。
    #[allow(dead_code)]
    cron: Option<usize>,
}

fn parse_host_node(host: &str) -> Option<String> {
    let rest = host.strip_prefix('/')?;
    let (owner, device) = rest.split_once('/')?;
    if owner.is_empty() || device.is_empty() {
        return None;
    }
    Some(rumi_core::protocol::device_agent_target(owner, device, ""))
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
            rumi_core::protocol::device_agent_parts(&job.runner).and_then(|(owner, device, _)| {
                if device.trim().is_empty() {
                    None
                } else {
                    Some(rumi_core::protocol::device_agent_target(
                        &owner, &device, "",
                    ))
                }
            });
        let device = job.execution_device.trim();
        if device.is_empty() {
            return runner_node.unwrap_or_default();
        }
        if let Some((owner, _, _)) = rumi_core::protocol::device_agent_parts(&job.runner) {
            return rumi_core::protocol::device_agent_target(&owner, device, "");
        }
        self.seats
            .values()
            .find(|seat| seat.agent && seat.device == device)
            .map(|seat| rumi_core::protocol::device_agent_target(&seat.person, &seat.device, ""))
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
        let mut default_limit = rumi_core::protocol::BACKGROUND_SLOTS;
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
        slots.truncate(rumi_core::protocol::BACKGROUND_SLOTS);
        slots.resize(rumi_core::protocol::BACKGROUND_SLOTS, None);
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
                gateway_diag: None,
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
            ServerMsg::Tasks {
                pool: Some(pool), ..
            } => pool,
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn task_pool_tracks_slots_queue_tool_lifecycle_and_release() {
        let limit = rumi_core::protocol::BACKGROUND_SLOTS;
        let data = crate::test_util::scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner.clients.insert("observer".into(), Outbox::new());
            inner.on_client("observer", ClientMsg::Tasks);
            assert!(published(&inner).await.slots.iter().all(Option::is_none));
            let mut background: Vec<(String, String)> = Vec::new();
            for i in 0..=limit {
                let runner = format!("bg{i}");
                let id = submit(&mut inner, &runner, false);
                background.push((runner, id));
            }
            let (queued_runner, queued_id) = background.pop().unwrap();
            let (first_runner, first) = background[0].clone();
            let front = submit(&mut inner, "dialogue", true);
            let pool = published(&inner).await;
            assert_eq!(pool.slots, vec![Some(ExecutionState::Running); limit]);
            assert_eq!(pool.queued, 1);
            assert_eq!(pool.turns.len(), limit + 2);
            assert_eq!(pool.devices.len(), 1);
            assert_eq!(pool.devices[0].capacity, limit);
            assert!(pool.turns.iter().any(|turn| turn.job_id == queued_id));
            let wait = ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: now_ms(),
            };
            pulse(&mut inner, "outsider", &first, &wait);
            assert_eq!(
                published(&inner).await,
                pool,
                "wrong host changed slot state"
            );
            pulse(&mut inner, first_runner.as_str(), &first, &wait);
            assert_eq!(published(&inner).await.slots[0], Some(wait));
            pulse(
                &mut inner,
                first_runner.as_str(),
                &first,
                &ExecutionState::Running,
            );
            assert_eq!(
                published(&inner).await.slots[0],
                Some(ExecutionState::Running)
            );
            inner.finish_inflight(&first_runner, &first, Phase::Done, "结论：完成".into(), None);
            assert_eq!(published(&inner).await.queued, 0);
            assert_eq!(published(&inner).await.slots.iter().flatten().count(), limit);
            assert!(inner.jobs[&queued_id].life == Life::Inflight);
            for (runner, id) in background.into_iter().skip(1) {
                inner.finish_inflight(&runner, &id, Phase::Done, "结论：完成".into(), None);
            }
            inner.finish_inflight(&queued_runner, &queued_id, Phase::Done, "结论：完成".into(), None);
            assert!(published(&inner).await.slots.iter().all(Option::is_none));
            assert!(inner.jobs[&front].life == Life::Inflight);
            for id in [first, queued_id] {
                assert!(
                    crate::dispatch_log::task::load(&data, &id).is_some(),
                    "finished background task {id} must remain persisted"
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
