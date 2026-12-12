use super::*;
use rumi_core::protocol::{ExecutionState, LiveTurn, TaskPool, TaskPoolDevice, TaskPoolSlot};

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
    /// 设备身份 `owner/device`；`name` 只是机名，同机多 agent 会重名。
    node: String,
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
            !job.cron_only()
                && (job.scope == Scope::Room
                    || job.asker == person
                    || shown_runner(job) == person
                    || job.to.as_deref() == Some(person))
        };
        let mut active: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight && !job.cron_only())
            .collect();
        active.sort_by_key(|job| job.seq);
        // 视图照配置画；配置坏了记日志后按缺省画，真正的门禁在 node_background_limit。
        let limits = match crate::limits::NodeLimits::load(&self.data) {
            Ok(limits) => limits,
            Err(error) => {
                crate::log_err(&self.data, &error);
                crate::limits::NodeLimits::default()
            }
        };
        let mut devices: HashMap<String, DeviceView> = HashMap::new();
        let mut node_online = HashSet::new();
        for (host, seat) in &self.seats {
            if !seat.agent {
                continue;
            }
            let node = self.execution_node(host);
            node_online.insert(node.clone());
            let limit = limits.background(&node).max(1);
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
                    node: node.clone(),
                    slots: Vec::new(),
                })
                .capacity = limit;
        }
        for (node, limit) in limits.nodes() {
            devices.entry(node.clone()).or_insert_with(|| DeviceView {
                online: false,
                capacity: (*limit).max(1),
                overflow: 0,
                name: node_label(node),
                node: node.clone(),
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
            let limit = limits.background(&node).max(1);
            let entry = devices.entry(node.clone()).or_insert_with(|| DeviceView {
                online: node_online.contains(&node),
                capacity: limit,
                overflow: 0,
                name: if job.execution_device.trim().is_empty() {
                    node_label(&node)
                } else {
                    job.execution_device.clone()
                },
                node: node.clone(),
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
                    node: device.node,
                    online: device.online,
                    capacity: device.capacity,
                    slots: device.slots,
                }
            })
            .collect();
        // 快照要可复现：name 只是机名，同机多 agent 会重名，逐字段比较由 node 兜住顺序。
        devices.sort_by_key(|device| {
            (
                device.name.clone(),
                device.node.clone(),
                device.capacity,
                device
                    .slots
                    .iter()
                    .filter(|slot| slot.state.is_some())
                    .count(),
            )
        });
        // 槽位是各设备 capacity 之和：配置放大到 8 就画 8 格，不再按常量截断/补齐。
        let slots: Vec<_> = devices
            .iter()
            .flat_map(|device| device.slots.iter().map(|slot| slot.state.clone()))
            .collect();
        TaskPool {
            slots,
            devices,
            queued: self
                .jobs
                .values()
                .filter(|job| {
                    job.life == Life::Queued && !job.foreground && !job.chat && !job.cron_only()
                })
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
                if !job.cron_only() {
                    self.publish_tasks();
                }
            }
        }
    }
}
