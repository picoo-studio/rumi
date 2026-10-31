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
            || matches!(
                crate::agent::intent::parse(text),
                crate::agent::intent::Intent::Spawn | crate::agent::intent::Intent::NeedName
            )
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

    /// Socket that should run jobs for this name. The seat holding the name wins
    /// when it is an agent; otherwise another agent device of that person.

    pub(super) fn agent_socket(&self, person: &str) -> Option<String> {
        if self.seats.get(person).is_some_and(|s| s.agent) && self.clients.contains_key(person) {
            return Some(person.to_string());
        }
        let mut keys: Vec<String> = self
            .seats
            .iter()
            .filter(|(k, s)| s.person == person && s.agent && self.clients.contains_key(k.as_str()))
            .map(|(k, _)| (*k).clone())
            .collect();
        keys.sort();
        keys.into_iter().next()
    }

    pub(super) fn device_list(&self) -> Vec<Device> {
        let mut list: Vec<Device> = self
            .seats
            .iter()
            .filter(|(k, _)| {
                self.clients.contains_key(k.as_str()) && !self.silent.contains(k.as_str())
            })
            .map(|(_, s)| Device {
                name: s.person.clone(),
                device: s.device.clone(),
                kind: s.kind,
            })
            .collect();
        list.sort_by(|a, b| (&a.name, &a.device).cmp(&(&b.name, &b.device)));
        list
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

    pub(super) fn handoff_agent(&self, name: &str) -> bool {
        crate::agent::backends::duty(&self.data, name).is_some()
            && (name == RUMI || self.mounts.contains_key(name) || self.agents.contains(name))
    }

    pub(super) fn handoff_agents(&self) -> Vec<String> {
        self.reachable_agents()
            .into_iter()
            .filter(|name| self.handoff_agent(name))
            .collect()
    }

    /// Silent dispatch sees names that can take a job. If nobody is reachable,
    /// the saved mounts stay so the hub can answer「已挂」instead of「没有 runner」.

    pub(super) fn dispatch_agents(&self) -> Vec<String> {
        let live = self.reachable_agents();
        let mut names = if live.is_empty() { self.agents() } else { live };
        if names.len() > 1 {
            names.retain(|name| name != RUMI);
        }
        names
    }

    pub(super) fn backend_rows(&self) -> Vec<crate::protocol::Backend> {
        crate::agent::backends::classify(
            &crate::agent::backends::paired(&self.data, &self.mounts),
            &self.agents,
            |name| self.clients.contains_key(name),
            &self.ready,
        )
    }

    pub(super) fn runner_host(&self, runner: &str) -> Option<String> {
        if self.silent.contains(runner) {
            return None;
        }
        if runner == RUMI {
            return self
                .editor
                .as_ref()
                .filter(|name| {
                    self.clients.contains_key(*name)
                        && crate::agent::backends::duty(&self.data, RUMI).is_some()
                })
                .cloned();
        }
        if let Some(mount) = self.mounts.get(runner) {
            if crate::agent::backends::duty(&self.data, runner).is_none() {
                return None;
            }
            return self
                .clients
                .contains_key(&mount.owner)
                .then(|| mount.owner.clone());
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
