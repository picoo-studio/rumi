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
            for card in &seat.executors {
                if card.archived
                    || card.id.is_empty()
                    || card.id == seat.person
                    || rumi_core::protocol::is_rumi(&card.id)
                {
                    continue;
                }
                endpoints.push(Endpoint {
                    target: device_agent_target(&seat.person, &seat.device, &card.id),
                    host: host.clone(),
                    agent: card.id.clone(),
                });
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
        self.matching_device_endpoint(target)?
            .ok_or_else(|| format!("{target} 不在线或没有此 agent"))
    }

    fn matching_device_endpoint(&self, target: &str) -> Result<Option<Endpoint>, String> {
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
        let mut matched: Vec<Endpoint> = endpoints.collect();
        if selected.is_some() && matched.len() > 1 {
            // 同一设备以不同身份前缀（如 mac/ 与 hub/）连上时，按宿主去重并优先 Hub 本机。
            matched.sort_by(|a, b| {
                let a_local = a.host == HUB_CHAT_HOST;
                let b_local = b.host == HUB_CHAT_HOST;
                b_local.cmp(&a_local).then_with(|| a.host.cmp(&b.host))
            });
            matched.dedup_by(|a, b| a.host == b.host);
            return Ok(matched.into_iter().next());
        }
        if matched.len() > 1 {
            return Err(format!("{target} 对应多个连接，不能确定执行设备"));
        }
        Ok(matched.into_iter().next())
    }

    /// An absent seat can reconnect; only ambiguity blocks assignment.
    pub(super) fn validate_device_target(&self, target: &str) -> Result<(), String> {
        self.matching_device_endpoint(target).map(|_| ())
    }

    pub(super) fn qualified_host(&self, target: &str) -> Result<String, String> {
        if let Some(endpoint) = self.matching_device_endpoint(target)? {
            return Ok(endpoint.host);
        }
        if self.local_turn_alias(target).is_some() {
            return Ok(HUB_CHAT_HOST.into());
        }
        if let Some((owner, device, agent)) = rumi_core::protocol::device_agent_parts(target) {
            if owner == "*"
                && self.local_execution_device() == Some(device.as_str())
                && crate::executor::is_registered_active(&self.data, &agent)
            {
                return Ok(HUB_CHAT_HOST.into());
            }
        }
        Err(format!("{target} 不在线或没有此 agent"))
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
            .map(|endpoint| rumi_core::protocol::Backend {
                name: endpoint.target,
                owner: self.seats[&endpoint.host].person.clone(),
                state: rumi_core::protocol::Backend::ONLINE.into(),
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
