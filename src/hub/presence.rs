//! Hub presence responsibility.

use super::*;

impl Inner {
    pub(super) fn is_configured_bot(&self, runner: &str) -> bool {
        rumi_core::protocol::valid_name(runner)
            && crate::agent::tools::bot::list_active_names(&self.data)
                .iter()
                .any(|bot| bot == runner)
    }

    /// Assignable names: rumi (or an alias), a configured bot, or something online
    /// now (a device target, a peer agent, or a connected peer). `None` means it may
    /// be assigned; otherwise the reason it cannot. Empty means "let the hub pick".
    pub(super) fn assignee_rejection(&self, runner: &str) -> Option<String> {
        let name = runner.trim();
        if name.is_empty()
            || rumi_core::protocol::is_rumi(name)
            || self.is_configured_bot(name)
            || self.runner_host(name).is_some()
        {
            return None;
        }
        if name.contains('/') {
            return Some(format!(
                "无法指派给 {name}：该设备目标不在线或不存在。只能指派给 rumi、已配置的 bot 或在线设备"
            ));
        }
        let mut bots = crate::agent::tools::bot::list_active_names(&self.data);
        bots.sort();
        let bots = if bots.is_empty() {
            "暂无".to_string()
        } else {
            bots.join("、")
        };
        Some(format!(
            "无法指派给 {name}：它不是 rumi，不是已配置的 bot，也不是在线设备。只能指派给 rumi、已配置的 bot（{bots}）或在线设备"
        ))
    }

    /// True when the runner is a bot that has been archived, so the task cannot
    /// wait for it to come back and must be reassigned.
    pub(super) fn assignee_missing(&self, runner: &str) -> bool {
        let name = runner.trim();
        if name.is_empty() || rumi_core::protocol::is_rumi(name) || self.is_configured_bot(name) {
            return false;
        }
        crate::agent::tools::bot::is_archived_name(&self.data, name)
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
        if crate::agent::backends::duty(&self.data, RUMI).is_some() {
            names.push(RUMI.to_string());
        }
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

    pub(super) fn backend_rows(&self) -> Vec<rumi_core::protocol::Backend> {
        let mut rows =
            crate::agent::backends::classify(&self.agents, |name| self.clients.contains_key(name));
        rows.extend(self.device_backends());
        rows
    }

    pub(super) fn runner_host(&self, runner: &str) -> Option<String> {
        if runner.contains('/') {
            return self.qualified_host(runner).ok();
        }
        if let Some(host) = self.runner_host_unselected(runner) {
            return Some(self.execution_host(host, rumi_core::protocol::is_rumi(runner)));
        }
        // rumi / 已配置 bot：没有在线执行席位时由本 Hub 进程自己跑，不要求它们以设备身份连着。
        if rumi_core::protocol::is_rumi(runner) || self.is_configured_bot(runner) {
            return Some(HUB_CHAT_HOST.into());
        }
        None
    }

    fn runner_host_unselected(&self, runner: &str) -> Option<String> {
        if self.silent.contains(runner) {
            return None;
        }
        if runner == RUMI {
            return self
                .editor
                .as_ref()
                .filter(|_| crate::agent::backends::duty(&self.data, RUMI).is_some())
                .and_then(|person| {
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
        if self.is_configured_bot(runner) {
            return self.runner_host_unselected(RUMI);
        }
        if let Some(key) = self.agent_socket(runner) {
            return Some(key);
        }
        self.clients
            .contains_key(runner)
            .then(|| runner.to_string())
    }

    pub(super) fn presence(&self) -> ServerMsg {
        ServerMsg::Presence {
            peers: self.peers(),
            agents: self.agents(),
            devices: self.device_list(),
            backends: self.backend_rows(),
        }
    }
}
