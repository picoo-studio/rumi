//! Device directory, end-to-end probes, and exact agent routing.

use super::*;
use rumi_core::protocol::{device_agent_target, DeviceAction};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub(super) const PROBE_WAIT: Duration = Duration::from_secs(3);

pub(super) struct Probe {
    requester: String,
    request: String,
    host: String,
    generation: u64,
    target: String,
    started: Instant,
}

impl Inner {
    fn devices_list_payload(&self) -> Value {
        let endpoints = self.device_endpoints();
        let mut devices: Vec<_> = self
            .device_list()
            .into_iter()
            .map(|seat| {
                let agents: Vec<_> = endpoints
                    .iter()
                    .filter(|e| {
                        self.seats
                            .get(&e.host)
                            .is_some_and(|s| s.person == seat.name && s.device == seat.device)
                    })
                    .map(|e| json!({"name":e.agent,"target":e.target}))
                    .collect();
                json!({"owner":seat.name,"device":seat.device,"kind":seat.kind,
                    "roles": seat.roles,
                    "sha": seat.sha.clone(),
                    "update_state": seat.update_state.clone(),
                    "update_error": seat.update_error.clone(),
                    "deployment":seat.deployment,
                    "summary":seat.deployment.as_ref().map(|state| state.summary())
                        .unwrap_or_else(|| "状态未上报".into()),
                    "target":device_agent_target(&seat.name,&seat.device,""),
                    "online":true,"agents":agents})
            })
            .collect();
        devices.sort_by_key(|row| row["target"].as_str().unwrap_or("").to_string());
        let mut merged: Vec<Value> = Vec::with_capacity(devices.len());
        for row in devices {
            if let Some(existing) = merged
                .iter_mut()
                .find(|existing| existing["target"] == row["target"])
            {
                let Some(existing_agents) = existing["agents"].as_array_mut() else {
                    continue;
                };
                if let Some(row_agents) = row["agents"].as_array() {
                    for agent in row_agents {
                        if !existing_agents.contains(agent) {
                            existing_agents.push(agent.clone());
                        }
                    }
                }
            } else {
                merged.push(row);
            }
        }
        json!({"devices":merged})
    }

    pub(super) fn devices_tool_local(
        &mut self,
        action: DeviceAction,
        target: String,
        text: String,
        from: String,
    ) -> Result<Value, String> {
        match action {
            DeviceAction::List => Ok(self.devices_list_payload()),
            DeviceAction::Ping => {
                let target = target.trim().to_string();
                if target.is_empty() {
                    return Err("连接状态需要从设备列表取得精确 target".into());
                }
                self.device_endpoint(&target)?;
                Ok(json!({
                    "target": target,
                    "acknowledged": true,
                    "elapsed_ms": 0
                }))
            }
            DeviceAction::Assign => {
                let target = target.trim().to_string();
                let text = text.trim().to_string();
                if target.is_empty() {
                    return Err("设备不存在或不唯一；请使用设备列表中的精确 target".into());
                }
                if let Err(error) = self.device_endpoint(&target) {
                    return Err(error);
                }
                if text.is_empty() {
                    return Err("任务不能为空".into());
                }
                if !valid_source(&from) {
                    return Err("设备派发缺少有效的连接用户名".into());
                }
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                self.assign(&target, Scope::Room, &from, None, text, flags)
                    .map(|job_id| json!({"target":target,"job_id":job_id,"status":"queued"}))
                    .ok_or_else(|| "设备任务未入队".to_string())
            }
        }
    }

    pub(super) fn apply_freshness(&mut self, sha: &str) {
        if sha.is_empty() {
            return;
        }
        let mut routed: HashMap<String, (String, bool, u64)> = HashMap::new();
        for (key, seat) in self.seats.iter().filter(|(key, seat)| {
            self.clients.contains_key(*key)
                && crate::client::device::device_has_role(&self.data, &seat.device, "rumi-dev")
        }) {
            let preferred = seat.agent && seat.session == crate::client::runner::SESSION;
            let replace = match routed.get(&seat.device) {
                None => true,
                Some((_, existing_preferred, existing_gen)) => {
                    (preferred && !existing_preferred)
                        || (*existing_preferred == preferred && seat.gen > *existing_gen)
                }
            };
            if replace {
                routed.insert(seat.device.clone(), (key.clone(), preferred, seat.gen));
            }
        }
        let mut devices: Vec<_> = routed
            .into_iter()
            .map(|(device, (host, _, _))| (device, host))
            .collect();
        devices.sort();
        for (device, host) in devices {
            let Some(state) = self.deployment_for_device(&device) else {
                continue;
            };
            let matches = |value: &str| crate::client::device::runtime_matches_target(value, sha);
            let behind = sha.is_empty()
                || !state.repository.head.as_deref().is_some_and(matches)
                || !state.release.sha.as_deref().is_some_and(matches)
                || state.processes.iter().any(|process| !matches(&process.sha));
            if !behind {
                continue;
            }
            if self.freshness_sent.insert((device, sha.into())) {
                self.send_to(&host, &ServerMsg::DeviceUpdate { sha: sha.into() });
            }
        }
        self.fanout(&self.presence(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(inner: &mut Inner, device: &str, agent: bool, session: &str) -> (String, Outbox) {
        let out = Outbox::new();
        let (key, _) = inner
            .join(
                &out,
                ClientMsg::Join {
                    name: "alice".into(),
                    token: String::new(),
                    agent,
                    editor: false,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: session.into(),
                },
            )
            .unwrap();
        (key, out)
    }

    fn frames(out: &Outbox) -> Vec<ServerMsg> {
        out.inner
            .lock()
            .unwrap()
            .q
            .iter()
            .map(|item| serde_json::from_slice(&item.frame[4..]).unwrap())
            .collect()
    }

    fn reply(out: &Outbox, request: &str) -> Result<Value, String> {
        frames(out)
            .into_iter()
            .find_map(|msg| match msg {
                ServerMsg::DeviceReply { id, result, error } if id == request => {
                    Some(match error {
                        Some(error) => Err(error),
                        None => Ok(result.unwrap()),
                    })
                }
                _ => None,
            })
            .expect("missing device reply")
    }

    async fn hub() -> (Hub, PathBuf) {
        let dir = crate::test_util::scratch();
        std::fs::create_dir_all(&dir).unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        (hub, dir)
    }

    #[tokio::test]
    async fn device_tools_isolate_same_name_agents_and_require_target_receipt() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (a, out_a) = join(&mut inner, "desk-a", true, "");
            let (b, out_b) = join(&mut inner, "desk-b", true, "");
            let (requester, out) = join(&mut inner, "control", false, "");
            let target = device_agent_target("alice", "desk-b", "alice");
            let original_room = inner.room.len();
            inner.devices_request(
                &requester,
                "list".into(),
                DeviceAction::List,
                String::new(),
                String::new(),
                String::new(),
            );
            let result = reply(&out, "list");
            let result = result.unwrap();
            let rows = result["devices"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            assert!(rows
                .iter()
                .any(|row| row["device"] == "desk-b" && row["agents"][0]["target"] == target));
            assert!(inner.backend_rows().iter().any(|row| row.name == target));
            inner.devices_request(
                &requester,
                "probe".into(),
                DeviceAction::Ping,
                target.clone(),
                String::new(),
                String::new(),
            );
            let nonce = frames(&out_b)
                .into_iter()
                .find_map(|msg| match msg {
                    ServerMsg::DevicePing { id } => Some(id),
                    _ => None,
                })
                .unwrap();
            assert!(!frames(&out_a)
                .iter()
                .any(|m| matches!(m, ServerMsg::DevicePing { .. })));
            assert!(!frames(&out).iter().any(|m| matches!(m,
                ServerMsg::DeviceReply { id, .. } if id == "probe")));
            inner.device_pong(&a, &nonce);
            assert_eq!(
                inner.device_probes.len(),
                1,
                "other device cannot forge a receipt"
            );
            inner.device_pong(&b, &nonce);
            assert_eq!(reply(&out, "probe").unwrap()["acknowledged"], true);
            assert!(inner.device_probes.is_empty());
            assert_eq!(
                inner.room.len(),
                original_room,
                "queries and probes are not chat"
            );

            inner.devices_request(
                &requester,
                "assign".into(),
                DeviceAction::Assign,
                target.clone(),
                "only desk-b".into(),
                "forged-source".into(),
            );
            let assigned = reply(&out, "assign").unwrap();
            let id = assigned["job_id"].as_str().unwrap();
            let job = &inner.jobs[id];
            assert_eq!(job.host, b);
            assert_eq!(job.runner, target);
            assert_eq!(
                job.asker, "alice",
                "non-silent attribution is bound to the socket"
            );
            assert!(
                !job.edit && !job.rumi,
                "device addressing never grants workspace edits"
            );
            assert!(frames(&out_b).iter().any(|msg| matches!(msg,
                ServerMsg::Job { job_id, voice, rumi:false, edit:false, .. }
                    if job_id == id && voice.is_empty())));
            assert!(!frames(&out_a)
                .iter()
                .any(|msg| matches!(msg, ServerMsg::Job { .. })));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn device_tools_list_real_mounts_and_probe_chat_only_devices() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (host, out_host) = join(&mut inner, "desk @a%", true, "");
            let (chat, out_chat) = join(&mut inner, "chat", false, "");
            let (requester, out) = join(&mut inner, "control", false, "");
            std::fs::write(dir.join("agents/worker.md"), "worker duty").unwrap();
            inner.mount(&host, "worker", true, None, None);
            let target = device_agent_target("alice", "desk @a%", "worker");
            assert_eq!(target, "alice/desk%20%40a%25/worker");
            assert_eq!(inner.runner_host(&target), Some(host.clone()));
            inner.devices_request(
                &requester,
                "mount".into(),
                DeviceAction::Assign,
                target,
                "worker only".into(),
                String::new(),
            );
            let id = reply(&out, "mount").unwrap()["job_id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(frames(&out_host).iter().any(|msg| matches!(msg,
                ServerMsg::Job { job_id, voice, .. } if job_id == &id && voice == "worker")));
            inner.devices_request(
                &requester,
                "chat".into(),
                DeviceAction::Ping,
                device_agent_target("alice", "chat", ""),
                String::new(),
                String::new(),
            );
            let nonce = frames(&out_chat)
                .into_iter()
                .find_map(|msg| match msg {
                    ServerMsg::DevicePing { id } => Some(id),
                    _ => None,
                })
                .unwrap();
            inner.device_pong(&chat, &nonce);
            assert_eq!(reply(&out, "chat").unwrap()["acknowledged"], true);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn apply_freshness_sends_update_when_device_behind_without_ci_gate() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (runner, out_runner) =
                join(&mut inner, "desk-a", true, crate::client::runner::SESSION);
            crate::client::device::set_device_roles(&dir, "desk-a", vec!["rumi-dev".into()])
                .expect("set device roles");
            let seat = inner.seats.get_mut(&runner).expect("runner seat exists");
            seat.deployment = Some(rumi_core::protocol::DeploymentState {
                repository: rumi_core::protocol::RepositoryState {
                    head: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                    ..Default::default()
                },
                release: rumi_core::protocol::BinaryState {
                    sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                    ..Default::default()
                },
                processes: vec![rumi_core::protocol::ProcessState {
                    role: "runner".into(),
                    sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
            inner.apply_freshness("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
            assert!(frames(&out_runner).iter().any(|msg| matches!(msg,
                ServerMsg::DeviceUpdate { sha } if sha == "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            )));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}

struct Endpoint {
    target: String,
    host: String,
    agent: String,
}

impl Inner {
    fn device_endpoints(&self) -> Vec<Endpoint> {
        let mut endpoints = Vec::new();
        for (host, seat) in &self.seats {
            if seat.device.is_empty() || !self.clients.contains_key(host) {
                continue;
            }
            if seat.agent {
                endpoints.push(Endpoint {
                    target: device_agent_target(&seat.person, &seat.device, &seat.person),
                    host: host.clone(),
                    agent: seat.person.clone(),
                });
            }
            if seat.editor {
                endpoints.push(Endpoint {
                    target: device_agent_target(&seat.person, &seat.device, RUMI),
                    host: host.clone(),
                    agent: RUMI.into(),
                });
            }
            let mut owned = self.owned_by(host);
            owned.extend(self.owned_by(&seat.person));
            owned.sort();
            owned.dedup();
            for agent in owned {
                if agent == RUMI {
                    continue;
                }
                if self
                    .registered_mount_host(&agent)
                    .and_then(|registered| registered)
                    .as_deref()
                    == Some(host.as_str())
                {
                    continue;
                }
                endpoints.push(Endpoint {
                    target: device_agent_target(&seat.person, &seat.device, &agent),
                    host: host.clone(),
                    agent,
                });
            }
            for ((agent, person, device), _) in &self.device_mounts {
                if person == &seat.person
                    && device == &seat.device
                    && seat.agent
                    && crate::agent::backends::duty(&self.data, agent).is_some()
                {
                    endpoints.push(Endpoint {
                        target: device_agent_target(person, device, agent),
                        host: host.clone(),
                        agent: agent.clone(),
                    });
                }
            }
        }
        for endpoint in &mut endpoints {
            endpoint.host = self.execution_host(endpoint.host.clone(), endpoint.agent == RUMI);
        }
        endpoints.sort_by(|a, b| (&a.target, &a.host).cmp(&(&b.target, &b.host)));
        endpoints.dedup_by(|a, b| a.target == b.target && a.host == b.host);
        endpoints
    }

    fn device_endpoint(&self, target: &str) -> Result<Endpoint, String> {
        let selected =
            rumi_core::protocol::device_agent_parts(target).filter(|(owner, _, _)| owner == "*");
        let mut endpoints = self.device_endpoints().into_iter().filter(|e| {
            e.target == target
                || selected.as_ref().is_some_and(|(_, device, agent)| {
                    rumi_core::protocol::device_agent_parts(&e.target).is_some_and(
                        |(_, candidate, name)| {
                            candidate == *device
                                && (name == *agent
                                    || rumi_core::protocol::is_rumi(&name)
                                        && rumi_core::protocol::is_rumi(agent))
                        },
                    )
                })
        });
        let endpoint = endpoints
            .next()
            .ok_or_else(|| format!("{target} 不在线或没有此 agent"))?;
        if endpoints.next().is_some() {
            return Err(format!("{target} 对应多个连接，不能确定执行设备"));
        }
        Ok(endpoint)
    }

    pub(super) fn qualified_host(&self, target: &str) -> Result<String, String> {
        self.device_endpoint(target).map(|e| e.host)
    }

    pub(super) fn qualified_rumi(&self, target: &str) -> bool {
        self.device_endpoint(target).is_ok_and(|e| e.agent == RUMI)
    }

    fn probe_host(&self, target: &str) -> Result<String, String> {
        if target.matches('/').count() == 2 {
            return self.device_endpoint(target).map(|e| e.host);
        }
        let mut hosts = self.seats.iter().filter(|(host, seat)| {
            self.clients.contains_key(*host)
                && device_agent_target(&seat.person, &seat.device, "") == target
        });
        let (host, _) = hosts.next().ok_or_else(|| format!("{target} 设备不在线"))?;
        if hosts.next().is_some() {
            return Err(format!("{target} 对应多个连接，不能确定测试设备"));
        }
        Ok(host.clone())
    }

    /// Keep the qualified runner on the job; only the execution voice is unqualified.
    pub(super) fn qualified_voice(&self, target: &str) -> Option<String> {
        self.device_endpoint(target).ok().map(|e| {
            if self.seats[&e.host].person == e.agent || e.agent == RUMI {
                String::new()
            } else {
                e.agent
            }
        })
    }

    pub(super) fn device_backends(&self) -> Vec<rumi_core::protocol::Backend> {
        self.device_endpoints()
            .into_iter()
            .map(|endpoint| {
                let seat = &self.seats[&endpoint.host];
                let place = self.device_mounts.get(&(
                    endpoint.agent.clone(),
                    seat.person.clone(),
                    seat.device.clone(),
                ));
                rumi_core::protocol::Backend {
                    name: endpoint.target,
                    owner: seat.person.clone(),
                    state: crate::agent::backends::ONLINE.into(),
                    cwd: place.map(|mount| mount.cwd.clone()).unwrap_or_default(),
                    context: place.map(|mount| mount.context.clone()).unwrap_or_default(),
                }
            })
            .collect()
    }

    fn devices_reply(&mut self, who: &str, id: String, result: Result<Value, String>) {
        let (result, error) = match result {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        self.send_to(who, &ServerMsg::DeviceReply { id, result, error });
    }

    pub(super) fn devices_request(
        &mut self,
        who: &str,
        id: String,
        action: DeviceAction,
        target: String,
        text: String,
        from: String,
    ) {
        if id.is_empty() || id.len() > 128 {
            self.devices_reply(who, id, Err("设备请求 id 无效".into()));
            return;
        }
        if action == DeviceAction::List {
            self.devices_reply(who, id, Ok(self.devices_list_payload()));
            return;
        }
        match action {
            DeviceAction::Ping => {
                let host = match self.probe_host(&target) {
                    Ok(host) => host,
                    Err(error) => {
                        self.devices_reply(who, id, Err(error));
                        return;
                    }
                };
                if self.device_probes.len() >= 256
                    || self
                        .device_probes
                        .values()
                        .filter(|p| p.requester == who)
                        .count()
                        >= 8
                {
                    self.devices_reply(who, id, Err("设备测试请求过多，请等待已有回执".into()));
                    return;
                }
                let nonce = nid();
                let generation = self.seats[&host].gen;
                self.device_probes.insert(
                    nonce.clone(),
                    Probe {
                        requester: who.into(),
                        request: id,
                        host: host.clone(),
                        generation,
                        target,
                        started: Instant::now(),
                    },
                );
                self.send_to(&host, &ServerMsg::DevicePing { id: nonce });
            }
            DeviceAction::Assign => {
                if let Err(error) = self.device_endpoint(&target) {
                    self.devices_reply(who, id, Err(error));
                    return;
                }
                if text.trim().is_empty() {
                    self.devices_reply(who, id, Err("任务不能为空".into()));
                    return;
                }
                let from = if self.silent.contains(who) {
                    from
                } else {
                    self.person_of(who)
                };
                if !valid_source(&from) {
                    self.devices_reply(who, id, Err("设备派发缺少有效的连接用户名".into()));
                    return;
                }
                // Tool attribution is not an edit grant or a user impersonation.
                let mut flags = AskFlags::task(None);
                flags.task = true;
                flags.managed = true;
                let result = self
                    .assign(&target, Scope::Room, &from, None, text, flags)
                    .map(|job_id| json!({"target":target,"job_id":job_id,"status":"queued"}))
                    .ok_or_else(|| "设备任务未入队".to_string());
                self.devices_reply(who, id, result);
            }
            DeviceAction::List => unreachable!(),
        }
    }

    pub(super) fn device_pong(&mut self, who: &str, nonce: &str) {
        let Some(probe) = self.device_probes.get(nonce) else {
            return;
        };
        if probe.host != who
            || !self
                .seats
                .get(who)
                .is_some_and(|s| s.gen == probe.generation)
        {
            return;
        }
        let probe = self.device_probes.remove(nonce).unwrap();
        let elapsed = probe.started.elapsed();
        let result = if elapsed >= PROBE_WAIT {
            Err(format!("{} 连通性测试超时（未取得设备回执）", probe.target))
        } else {
            Ok(json!({"target":probe.target,"acknowledged":true,
                "elapsed_ms":elapsed.as_millis() as u64}))
        };
        self.devices_reply(&probe.requester, probe.request, result);
    }

    pub(super) fn expire_device_probes(&mut self) {
        let expired: Vec<_> = self
            .device_probes
            .iter()
            .filter(|(_, probe)| {
                probe.started.elapsed() >= PROBE_WAIT
                    || !self
                        .seats
                        .get(&probe.host)
                        .is_some_and(|s| s.gen == probe.generation)
                    || !self.clients.contains_key(&probe.requester)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            let probe = self.device_probes.remove(&id).unwrap();
            self.devices_reply(
                &probe.requester,
                probe.request,
                Err(format!(
                    "{} 连通性测试超时或已离线（未取得设备回执）",
                    probe.target
                )),
            );
        }
    }
}
