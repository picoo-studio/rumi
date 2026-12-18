//! Hub presence responsibility.

use super::*;

impl Inner {
    pub(super) fn local_execution_device(&self) -> Option<&str> {
        self.local_device
            .as_ref()
            .map(|(device, _)| device.as_str())
            .or_else(|| self.machine.first().map(String::as_str))
    }

    pub(super) fn local_turn_alias(&self, runner: &str) -> Option<String> {
        let (owner, device, agent) = rumi_core::protocol::device_agent_parts(runner)?;
        (owner == "*"
            && self.local_execution_device() == Some(device.as_str())
            && crate::executor::has_local_turn_manifest(&self.data, &agent))
        .then_some(agent)
    }

    pub(super) fn has_local_turn_manifest(&self, executor: &str) -> bool {
        if rumi_core::protocol::is_device_agent_target(executor) {
            self.local_turn_alias(executor).is_some()
        } else {
            crate::executor::has_local_turn_manifest(&self.data, executor)
        }
    }

    /// Validate the assignment target independently of seat availability.
    /// Empty means "let the hub pick".
    pub(super) fn assignee_rejection(&self, runner: &str) -> Option<String> {
        let name = runner.trim();
        if name.is_empty() || rumi_core::protocol::is_rumi(name) {
            return None;
        }
        if name.contains('/') {
            return self.resolve_qualified_runner(name).err();
        }
        if self.assignee_missing(name) {
            return Some(format!("执行器 {name} 已归档"));
        }
        let hosts = self.executor_hosts(name);
        if !hosts.is_empty() || self.runner_host_unselected(name).is_some() {
            return None;
        }
        let mut executors = crate::executor::list_active_names(&self.data);
        executors.extend(self.announced_executor_names());
        executors.sort();
        executors.dedup();
        Some(format!(
            "无法指派给 {name}：未知执行器。可指派给 rumi、在线执行器（{}）或兼容执行端",
            executors.join("、")
        ))
    }

    /// True when the executor has been archived, so the task cannot
    /// wait for it to come back and must be reassigned.
    pub(super) fn assignee_missing(&self, runner: &str) -> bool {
        let name = runner.trim();
        if name.is_empty() || rumi_core::protocol::is_rumi(name) {
            return false;
        }
        crate::executor::is_archived_name(&self.data, name)
            || self.announced_executor_archived(name)
    }

    pub(super) fn peers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .clients
            .keys()
            .filter(|n| !self.silent.contains(n.as_str()))
            .map(|k| self.person_of(k))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    pub(super) fn person_of(&self, key: &str) -> String {
        self.seats
            .get(key)
            .map(|s| s.person.clone())
            .unwrap_or_else(|| key.to_string())
    }

    pub(super) fn keys_of(&self, person: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .seats
            .iter()
            .filter(|(k, s)| s.person == person && self.clients.contains_key(k.as_str()))
            .map(|(k, _)| (*k).clone())
            .collect();
        keys.sort();
        keys
    }

    pub(super) fn live(&self, name: &str) -> bool {
        if name.is_empty() || self.silent.contains(name) {
            return false;
        }
        self.clients.contains_key(name) || self.seats.values().any(|s| s.person == name)
    }

    /// An idle agent device of this person for an unqualified runner.

    pub(super) fn agent_socket(&self, person: &str) -> Option<String> {
        let keys: Vec<String> = self
            .seats
            .iter()
            .filter(|(k, s)| s.person == person && s.agent && self.clients.contains_key(k.as_str()))
            .map(|(k, _)| (*k).clone())
            .collect();
        self.idle_runner_host(keys, false)
    }

    pub(super) fn device_list(&self) -> Vec<Device> {
        let linked = crate::client::device::load_linked_devices(&self.data);
        let mut list: Vec<Device> = self
            .seats
            .iter()
            .filter(|(k, _)| {
                self.clients.contains_key(k.as_str()) && !self.silent.contains(k.as_str())
            })
            .map(|(_, s)| {
                let status = self
                    .seats
                    .iter()
                    .filter(|(key, seat)| {
                        self.clients.contains_key(*key)
                            && seat.device == s.device
                            && seat.agent
                            && seat.session == crate::client::runner::SESSION
                    })
                    .max_by_key(|(_, seat)| seat.gen)
                    .map(|(_, seat)| seat)
                    .unwrap_or(s);
                Device {
                    name: s.person.clone(),
                    device: s.device.clone(),
                    kind: s.kind,
                    roles: linked.roles.get(&s.device).cloned().unwrap_or_default(),
                    sha: status.sha.clone(),
                    update_state: status.update_state.clone(),
                    update_error: status.update_error.clone(),
                    deployment: self.deployment_for_device(&s.device),
                }
            })
            .collect();
        if let Some((device, state)) = &self.local_device {
            if !list.iter().any(|row| row.device == *device) {
                list.push(Device {
                    name: "hub".into(),
                    device: device.clone(),
                    kind: ClientKind::Desktop,
                    deployment: Some(state.clone()),
                    ..Default::default()
                });
            }
        }
        list.sort_by(|a, b| (&a.name, &a.device).cmp(&(&b.name, &b.device)));
        list.dedup_by(|a, b| a.name == b.name && a.device == b.device);
        list
    }

    pub(super) fn deployment_for_device(
        &self,
        device: &str,
    ) -> Option<rumi_core::protocol::DeploymentState> {
        let reports: Vec<_> = self
            .seats
            .iter()
            .filter(|(key, seat)| seat.device == device && self.clients.contains_key(*key))
            .filter_map(|(_, seat)| seat.deployment.as_ref())
            .chain(
                self.local_device
                    .as_ref()
                    .filter(|(label, _)| label == device)
                    .map(|(_, state)| state),
            )
            .collect();
        let mut state = (*reports.iter().max_by_key(|state| state.observed_at_ms)?).clone();
        // The newest OS inventory defines liveness; another data directory may know
        // a running process's self-reported version that this reporter cannot read.
        for process in &mut state.processes {
            if process.sha.is_empty() || process.sha == "unknown" {
                if let Some(known) =
                    reports
                        .iter()
                        .flat_map(|report| &report.processes)
                        .find(|known| {
                            known.pid == process.pid
                                && known.started_at == process.started_at
                                && known.role == process.role
                                && !known.sha.is_empty()
                                && known.sha != "unknown"
                        })
                {
                    *process = known.clone();
                }
            }
        }
        Some(state)
    }

    pub(super) fn agents(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .agents
            .iter()
            .filter(|n| self.live(n))
            .cloned()
            .collect();
        // rumi 的 duty 有内嵌兜底，本机恒有人格可用，所以恒在列。
        names.push(RUMI.to_string());
        names.sort();
        names.dedup();
        names
    }

    pub(super) fn reachable_agents(&self) -> Vec<String> {
        self.agents()
            .into_iter()
            .filter(|n| self.runner_host(n).is_some())
            .collect()
    }

    /// Silent dispatch sees names that can take a job. If nobody is reachable,
    /// rumi stays listed so the hub can say who is offline.

    pub(super) fn dispatch_agents(&self) -> Vec<String> {
        let live = self.reachable_agents();
        if live.is_empty() {
            self.agents()
        } else {
            live
        }
    }

    pub(super) fn executor_names(&self) -> Vec<String> {
        let mut names = crate::executor::list_active_names(&self.data);
        names.extend(self.announced_executor_names());
        if let Ok(servers) = self.session_mcp_names() {
            names.extend(servers);
        }
        names.retain(|name| !rumi_core::protocol::is_rumi(name));
        names.push(RUMI.into());
        names.sort();
        names.dedup();
        names
    }

    /// 在线设备上报的未归档执行器名。
    fn announced_executor_names(&self) -> Vec<String> {
        self.seats
            .iter()
            .filter(|(key, _)| self.clients.contains_key(*key))
            .flat_map(|(_, seat)| {
                seat.executors
                    .iter()
                    .filter(|card| !card.archived)
                    .map(|card| card.id.clone())
            })
            .collect()
    }

    fn announced_executor_archived(&self, name: &str) -> bool {
        self.seats
            .iter()
            .filter(|(key, _)| self.clients.contains_key(*key))
            .any(|(_, seat)| {
                seat.executors
                    .iter()
                    .any(|card| card.id == name && card.archived)
            })
    }

    /// 某个名字是否是某台在线设备上报的执行器。
    pub(super) fn is_online_executor(&self, name: &str) -> bool {
        self.seats
            .iter()
            .filter(|(key, _)| self.clients.contains_key(*key))
            .any(|(_, seat)| {
                seat.executors
                    .iter()
                    .any(|card| card.id == name && !card.archived)
            })
    }

    /// 某个执行器名能落到的全部宿主：在线设备上报 + Hub 本机目录。
    pub(super) fn executor_hosts(&self, name: &str) -> Vec<String> {
        // 与 Hub 本机 TUI/runner 同数据目录的设备标签；同标签的上报归 Hub 本机执行。
        let local_device = crate::client::device::stable_device(&self.data);
        let mut hosts: Vec<String> = Vec::new();
        for (key, seat) in &self.seats {
            if !self.clients.contains_key(key)
                || !seat
                    .executors
                    .iter()
                    .any(|card| card.id == name && !card.archived)
            {
                continue;
            }
            if !local_device.is_empty() && seat.device == local_device {
                hosts.push(HUB_CHAT_HOST.into());
            } else {
                hosts.push(self.execution_host(key.clone(), false));
            }
        }
        if crate::executor::is_registered_active(&self.data, name) {
            hosts.push(HUB_CHAT_HOST.into());
        }
        hosts.sort();
        hosts.dedup();
        hosts
    }

    /// 执行器摘要卡：Hub 本机读本地目录，远端读设备上报。
    pub(super) fn executor_card(
        &self,
        runner: &str,
    ) -> Option<rumi_core::protocol::ExecutorCard> {
        let name = runner.trim();
        if let Some((_, device, id)) = rumi_core::protocol::device_agent_parts(name) {
            let announced = self
                .seats
                .iter()
                .filter(|(key, seat)| {
                    self.clients.contains_key(*key)
                        && seat.device.eq_ignore_ascii_case(device.as_str())
                })
                .find_map(|(_, seat)| {
                    seat.executors
                        .iter()
                        .find(|card| card.id == id && !card.archived)
                });
            return announced
                .cloned()
                .or_else(|| crate::executor::card(&self.data, &id));
        }
        let host = self.runner_host(name)?;
        if host == HUB_CHAT_HOST {
            return crate::executor::card(&self.data, name);
        }
        let seat = self.seats.get(&host)?;
        seat.executors
            .iter()
            .find(|card| card.id == name && !card.archived)
            .cloned()
    }

    /// 点名会话注入用的 (duty, rules_scope)：Hub 本机读本地目录，远端读上报卡。
    pub(super) fn executor_prompt(&self, runner: &str) -> (String, String) {
        let name = runner.trim();
        if rumi_core::protocol::is_rumi(name) {
            return crate::executor::prompt_for(&self.data, RUMI);
        }
        if let Some(card) = self.executor_card(name) {
            let duty = (!card.duty.trim().is_empty()).then_some(card.duty);
            return crate::prompts::duty::prompt_for(&card.id, card.rules_scope, duty);
        }
        crate::executor::prompt_for(&self.data, name)
    }

    pub(super) fn executor_usage(&self, runner: &str) -> Option<String> {
        let card = self.executor_card(runner)?;
        let usage = card.usage.trim();
        (!usage.is_empty()).then(|| crate::clip_head(usage, 1_000))
    }

    pub(super) fn ensure_task_executor(&self, runner: &str) -> Result<(), String> {
        if self
            .executor_card(runner)
            .is_some_and(|card| card.session_only)
        {
            return Err(format!(
                "执行器 {} 仅用于会话操作；未建卡或派单",
                runner.trim()
            ));
        }
        Ok(())
    }

    /// 在线设备上报的 MCP server 能力（设备名 → 小写 server 名）。
    pub(super) fn online_mcp_servers(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut map: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (key, seat) in &self.seats {
            if seat.device.is_empty() || !self.clients.contains_key(key) {
                continue;
            }
            let entry = map.entry(seat.device.clone()).or_default();
            entry.extend(seat.mcp_servers.iter().cloned());
        }
        for servers in map.values_mut() {
            servers.sort();
            servers.dedup();
        }
        map
    }

    /// 设备席位上报执行器摘要（只存内存；断线随 seat 一起消失）。
    pub(super) fn set_executors(
        &mut self,
        name: &str,
        list: Vec<rumi_core::protocol::ExecutorCard>,
        mcp_servers: Vec<String>,
    ) {
        let Some(seat) = self.seats.get_mut(name) else {
            return;
        };
        let mut seen = std::collections::HashSet::new();
        seat.executors = list
            .into_iter()
            .filter(|card| valid_name(&card.id) && seen.insert(card.id.clone()))
            .take(128)
            .collect();
        let mut servers: Vec<String> = mcp_servers
            .into_iter()
            .map(|server| server.trim().to_ascii_lowercase())
            .filter(|server| !server.is_empty())
            .take(128)
            .collect();
        servers.sort();
        servers.dedup();
        seat.mcp_servers = servers;
        let presence = self.presence();
        self.fanout(&presence, None);
    }

    pub(super) fn session_mcp_names(&self) -> Result<Vec<String>, String> {
        use crate::security::perm::{self, Lane};

        let policy = perm::load(Some(&self.data), Lane::Session);
        let mut names = crate::agent::rig_rmcp::session_server_names(&self.data, &policy)?;
        names.retain(|name| !self.assignee_missing(name));
        Ok(names)
    }

    pub(super) fn backend_rows(&self) -> Vec<rumi_core::protocol::Backend> {
        use rumi_core::protocol::Backend;

        let mut rows: Vec<_> = self
            .agents
            .iter()
            .filter(|name| self.clients.contains_key(*name))
            .map(|name| Backend {
                name: name.clone(),
                owner: name.clone(),
                state: Backend::READY.into(),
            })
            .collect();
        rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        rows.extend(self.device_backends());
        rows
    }

    pub(super) fn runner_host(&self, runner: &str) -> Option<String> {
        if runner.contains('/') {
            return self.qualified_host(runner).ok();
        }
        if self.assignee_missing(runner) {
            return None;
        }
        if let Some(host) = self.runner_host_unselected(runner) {
            return Some(self.execution_host(host, rumi_core::protocol::is_rumi(runner)));
        }
        if rumi_core::protocol::is_rumi(runner) {
            return Some(HUB_CHAT_HOST.into());
        }
        let hosts = self.executor_hosts(runner);
        if hosts.iter().any(|host| host == HUB_CHAT_HOST) {
            return Some(HUB_CHAT_HOST.into());
        }
        hosts.into_iter().next()
    }

    /// 为裸执行器名挑选唯一首选设备：优先 Hub 本机，其次首个在线上报该执行器的设备。
    pub(super) fn preferred_executor_device(&self, name: &str) -> Option<String> {
        let name = name.trim();
        if name.is_empty() || rumi_core::protocol::is_rumi(name) {
            return self.local_execution_device().map(str::to_owned);
        }
        let hosts = self.executor_hosts(name);
        if hosts.iter().any(|host| host == HUB_CHAT_HOST) {
            if let Some(device) = self.local_execution_device() {
                return Some(device.to_string());
            }
        }
        let mut devices: Vec<String> = self
            .seats
            .iter()
            .filter(|(key, seat)| {
                self.clients.contains_key(*key)
                    && !seat.device.is_empty()
                    && seat
                        .executors
                        .iter()
                        .any(|card| card.id == name && !card.archived)
            })
            .map(|(_, seat)| seat.device.clone())
            .collect();
        devices.sort();
        devices.dedup();
        devices.into_iter().next()
    }

    /// 规范化执行者目标：不同身份前缀（mac/、hub/）统一收成 */device/agent；
    /// 多设备同名裸执行器自动定死到首选设备，避免模型自己猜身份写法。
    pub(super) fn canonical_runner(&self, runner: &str) -> String {
        let name = runner.trim();
        if name.is_empty() {
            return String::new();
        }
        if rumi_core::protocol::is_rumi(name) {
            return RUMI.to_string();
        }
        if let Some((_, device, agent)) = rumi_core::protocol::device_agent_parts(name) {
            let agent = if rumi_core::protocol::is_rumi(&agent) {
                RUMI.to_string()
            } else {
                agent
            };
            return rumi_core::protocol::device_agent_target("*", &device, &agent);
        }
        let hosts = self.executor_hosts(name);
        if hosts.len() > 1 {
            if let Some(device) = self.preferred_executor_device(name) {
                return rumi_core::protocol::device_agent_target("*", &device, name);
            }
        }
        name.to_string()
    }

    /// 提取规范化的 (device, agent) 键，用于去重与合并判断（忽略 mac/ 与 hub/ 前缀差异）。
    pub(super) fn executor_identity_key(&self, runner: &str) -> (String, String) {
        let name = runner.trim();
        if let Some((_, device, agent)) = rumi_core::protocol::device_agent_parts(name) {
            return (device.to_ascii_lowercase(), agent.to_ascii_lowercase());
        }
        let device = self
            .preferred_executor_device(name)
            .unwrap_or_default()
            .to_ascii_lowercase();
        (device, name.to_ascii_lowercase())
    }

    pub(super) fn same_executor_target(&self, left: &str, right: &str) -> bool {
        left.trim() == right.trim()
            || self.executor_identity_key(left) == self.executor_identity_key(right)
    }

    fn runner_host_unselected(&self, runner: &str) -> Option<String> {
        if self.silent.contains(runner) {
            return None;
        }
        if runner == RUMI {
            return self.editor.as_ref().and_then(|person| {
                let mut hosts: Vec<_> = self
                    .keys_of(person)
                    .into_iter()
                    .filter(|key| self.seats.get(key).is_some_and(|seat| seat.editor))
                    .collect();
                if self.clients.contains_key(person) && !self.seats.contains_key(person) {
                    hosts.push(person.clone());
                }
                self.idle_runner_host(hosts, true)
            });
        }
        if let Some(key) = self.agent_socket(runner) {
            return Some(key);
        }
        if self.clients.contains_key(runner) {
            return Some(runner.to_string());
        }
        None
    }

    pub(super) fn presence(&self) -> ServerMsg {
        ServerMsg::Presence {
            peers: self.peers(),
            agents: self.executor_names(),
            devices: self.device_list(),
            backends: self.backend_rows(),
        }
    }
}
