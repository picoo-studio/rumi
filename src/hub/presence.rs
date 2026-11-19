//! Hub presence responsibility.

use super::*;

impl Inner {
    pub(super) fn agent_route_request(
        &self,
        name: &str,
        msg: &ClientMsg,
    ) -> Option<AgentRouteRequest> {
        let ClientMsg::Say {
            text,
            ask: true,
            runner: Some(runner),
            ..
        } = msg
        else {
            return None;
        };
        if !crate::protocol::is_rumi(runner)
            || self.silent.contains(name)
            || !self.seats.contains_key(name)
            || text.contains('@')
            || text.trim().is_empty()
            || text.chars().count() > crate::agent::local_intent::MAX_CHARS
            || crate::agent::intent::steer_local(text).is_some()
            || crate::agent::intent::smalltalk(text, false)
            || self
                .contexts
                .get("")
                .is_some_and(|context| !context.summary.is_empty())
        {
            return None;
        }
        match self.data.join("local-intent.json").try_exists() {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                crate::log_err(
                    &self.data,
                    &format!("本地 agent 分派配置无法检查，交回 rumi：{error}"),
                );
                return None;
            }
        }
        let asker = self.person_of(name);
        if self
            .jobs
            .values()
            .any(|job| job.scope == Scope::Room && (job.asker == asker || job.rumi))
        {
            return None;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        if !crate::jobs::room_tasks(&rows, &asker, None).is_empty() {
            return None;
        }
        let mut agents = Vec::new();
        let mut hosts = Vec::new();
        for name in self.reachable_agents() {
            if crate::protocol::is_rumi(&name) {
                continue;
            }
            if let (Some(duty), Some(host)) = (
                crate::agent::backends::duty(&self.data, &name),
                self.runner_host(&name),
            ) {
                agents.push(crate::agent::local_intent::Agent { name, duty });
                hosts.push(host);
            }
        }
        if agents.is_empty() || agents.len() > crate::agent::local_intent::MAX_AGENTS {
            return None;
        }
        Some(AgentRouteRequest {
            data: self.data.clone(),
            text: text.trim().to_string(),
            agents,
            hosts,
            epoch: self.route_epoch,
        })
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
                    update_state: self
                        .freshness_ci
                        .get(&s.device)
                        .cloned()
                        .unwrap_or_else(|| status.update_state.clone()),
                    update_error: self
                        .freshness_ci
                        .get(&s.device)
                        .cloned()
                        .unwrap_or_else(|| status.update_error.clone()),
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
    ) -> Option<crate::protocol::DeploymentState> {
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
        names.extend(
            self.mounts
                .keys()
                .filter(|n| crate::agent::backends::duty(&self.data, n).is_some())
                .cloned(),
        );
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
    /// the saved mounts stay so the hub can answer「已挂」instead of「没有 runner」.

    pub(super) fn dispatch_agents(&self) -> Vec<String> {
        let live = self.reachable_agents();
        if live.is_empty() {
            self.agents()
        } else {
            live
        }
    }

    pub(super) fn backend_rows(&self) -> Vec<crate::protocol::Backend> {
        let mut rows = crate::agent::backends::classify(
            &crate::agent::backends::paired(&self.data, &self.mounts),
            &self.agents,
            |name| self.clients.contains_key(name),
            &self.ready,
        );
        for row in &mut rows {
            if let Some(host) = self.registered_mount_host(&row.name) {
                row.state = match host {
                    Some(_) if self.ready.contains(&row.name) => crate::agent::backends::READY,
                    Some(_) => crate::agent::backends::ONLINE,
                    None => crate::agent::backends::MOUNTED,
                }
                .into();
            }
        }
        rows.extend(self.device_backends());
        rows
    }

    pub(super) fn runner_host(&self, runner: &str) -> Option<String> {
        if runner.contains('/') {
            return self.qualified_host(runner).ok();
        }
        self.runner_host_unselected(runner)
            .map(|host| self.execution_host(host, crate::protocol::is_rumi(runner)))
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
        if let Some(mount) = self.mounts.get(runner) {
            if crate::agent::backends::duty(&self.data, runner).is_none() {
                return None;
            }
            if let Some(host) = self.registered_mount_host(runner) {
                return host;
            }
            let mut hosts: Vec<_> = self
                .keys_of(&mount.owner)
                .into_iter()
                .filter(|key| self.seats.get(key).is_some_and(|seat| seat.agent))
                .collect();
            if self.clients.contains_key(&mount.owner) && !self.seats.contains_key(&mount.owner) {
                hosts.push(mount.owner.clone());
            }
            return self.idle_runner_host(hosts, false);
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
