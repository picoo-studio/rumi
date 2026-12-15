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
        if rumi_core::protocol::valid_name(name)
            && (crate::executor::is_registered_active(&self.data, name)
                || self.runner_host_unselected(name).is_some())
        {
            return None;
        }
        let executors = crate::executor::list_active_names(&self.data);
        Some(format!(
            "无法指派给 {name}：未知执行器。可指派给 rumi、已登记的执行器（{}）或兼容执行端",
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
        if let Ok(servers) = self.session_mcp_names() {
            names.extend(servers);
        }
        names.retain(|name| !rumi_core::protocol::is_rumi(name));
        names.push(RUMI.into());
        names.sort();
        names.dedup();
        names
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
        if rumi_core::protocol::is_rumi(runner)
            || crate::executor::is_registered_active(&self.data, runner)
        {
            return Some(HUB_CHAT_HOST.into());
        }
        None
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
