//! Device directory, end-to-end probes, and exact agent routing.

use super::*;
use crate::protocol::{device_agent_target, DeviceAction};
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
    pub(super) fn apply_freshness(&mut self, sha: &str, ci: crate::update::CiState) {
        self.freshness_ci.clear();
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
            match &ci {
                crate::update::CiState::Red => {
                    self.freshness_ci.insert(device, "ci_red".into());
                }
                crate::update::CiState::Pending => {
                    self.freshness_ci.insert(device, "ci_pending".into());
                }
                crate::update::CiState::Blocked(reason) => {
                    self.freshness_ci.insert(device, reason.clone());
                }
                crate::update::CiState::Green => {
                    if self.freshness_sent.insert((device, sha.into())) {
                        self.send_to(&host, &ServerMsg::DeviceUpdate { sha: sha.into() });
                    }
                }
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
        let dir = std::env::temp_dir().join(format!("rumi-devices-{}", nid()));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        (hub, dir)
    }

    #[tokio::test]
    async fn freshness_dispatches_only_green_ci_and_reports_red_pending_without_chat() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (runner, out) = join(&mut inner, "desk", true, crate::client::runner::SESSION);
            crate::client::device::set_device_roles(&dir, "desk", vec!["rumi-dev".into()]).unwrap();
            inner.on_client(
                &runner,
                crate::device_state::status_message(crate::protocol::DeploymentState {
                    repository: crate::protocol::RepositoryState {
                        head: Some("1111111111111111111111111111111111111111".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
            let sha = "2222222222222222222222222222222222222222";
            let room = inner.room.len();
            for (ci, reason) in [
                (crate::update::CiState::Red, "ci_red"),
                (crate::update::CiState::Pending, "ci_pending"),
                (
                    crate::update::CiState::Blocked("ci_new_failures：suite::new".into()),
                    "ci_new_failures：suite::new",
                ),
            ] {
                inner.apply_freshness(sha, ci);
                assert!(!frames(&out)
                    .iter()
                    .any(|msg| matches!(msg, ServerMsg::DeviceUpdate { .. })));
                assert_eq!(inner.device_list()[0].update_state, reason);
                assert_eq!(inner.device_list()[0].update_error, reason);
            }
            inner.apply_freshness(sha, crate::update::CiState::Green);
            inner.apply_freshness(sha, crate::update::CiState::Green);
            assert_eq!(
                frames(&out)
                    .iter()
                    .filter(|msg| matches!(
                        msg, ServerMsg::DeviceUpdate { sha: target } if target == sha
                    ))
                    .count(),
                1
            );
            assert_eq!(inner.room.len(), room);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn freshness_routes_green_update_to_tui_when_runner_absent() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (tui, out) = join(&mut inner, "desk", false, "tui");
            crate::client::device::set_device_roles(&dir, "desk", vec!["rumi-dev".into()]).unwrap();
            inner.on_client(
                &tui,
                crate::device_state::status_message(crate::protocol::DeploymentState {
                    repository: crate::protocol::RepositoryState {
                        head: Some("1111111111111111111111111111111111111111".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
            let sha = "2222222222222222222222222222222222222222";
            inner.apply_freshness(sha, crate::update::CiState::Green);
            inner.apply_freshness(sha, crate::update::CiState::Green);
            assert_eq!(
                frames(&out)
                    .iter()
                    .filter(|msg| matches!(
                        msg, ServerMsg::DeviceUpdate { sha: target } if target == sha
                    ))
                    .count(),
                1
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn deployment_directory_and_presence_share_latest_online_snapshot() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (runner, _) = join(&mut inner, "desk", true, "runner");
            let (tui, _) = join(&mut inner, "desk", false, "tui");
            let (requester, out) = join(&mut inner, "control", false, "");
            let state = crate::protocol::DeploymentState {
                observed_at_ms: 20,
                repository: crate::protocol::RepositoryState {
                    head: Some("abcdef1".into()),
                    dirty: Some(true),
                    behind: Some(3),
                    ..Default::default()
                },
                release: crate::protocol::BinaryState {
                    sha: Some("abcdef1".into()),
                    ..Default::default()
                },
                processes: vec![crate::protocol::ProcessState {
                    role: "runner".into(),
                    pid: 123,
                    sha: "1234567".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut latest = state.clone();
            latest.processes[0].sha = "unknown".into();
            inner.on_client(&runner, crate::device_state::status_message(latest));
            let mut older = state.clone();
            older.observed_at_ms = 10;
            older.repository.behind = Some(0);
            inner.on_client(&tui, crate::device_state::status_message(older));
            let presence = inner.device_list();
            assert_eq!(
                presence.iter().filter(|row| row.device == "desk").count(),
                1
            );
            assert_eq!(
                presence
                    .iter()
                    .find(|row| row.device == "desk")
                    .unwrap()
                    .deployment,
                Some(state.clone())
            );
            inner.devices_request(
                &requester,
                "status".into(),
                DeviceAction::List,
                String::new(),
                String::new(),
                String::new(),
            );
            let listed = reply(&out, "status").unwrap();
            let row = listed["devices"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["device"] == "desk")
                .unwrap();
            assert_eq!(row["deployment"], serde_json::to_value(&state).unwrap());
            assert_eq!(row["summary"], "落后 3 · 脏 · 需重启 runner");
            inner.on_client(
                &runner,
                ClientMsg::DeviceStatus {
                    sha: "abcdef1".into(),
                    update_state: "waiting".into(),
                    update_error: String::new(),
                    deployment: None,
                },
            );
            assert_eq!(inner.deployment_for_device("desk"), Some(state));
            inner.clients.remove(&runner);
            assert_eq!(
                inner.deployment_for_device("desk").unwrap().observed_at_ms,
                10
            );
            inner.clients.remove(&tui);
            assert!(inner.deployment_for_device("desk").is_none());
            inner.local_device = Some(("hub-only".into(), Default::default()));
            assert!(inner
                .device_list()
                .iter()
                .any(|row| row.device == "hub-only" && row.deployment.is_some()));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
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
    async fn device_tools_fail_closed_for_ambiguity_offline_and_missing_receipts() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (host, _) = join(&mut inner, "target", true, "one");
            let (requester, out) = join(&mut inner, "control", false, "");
            let target = device_agent_target("alice", "target", "alice");
            inner.devices_request(
                &requester,
                "timeout".into(),
                DeviceAction::Ping,
                target.clone(),
                String::new(),
                String::new(),
            );
            let (nonce, probe) = inner.device_probes.iter_mut().next().unwrap();
            let nonce = nonce.clone();
            probe.started = Instant::now() - PROBE_WAIT;
            inner.device_pong(&host, &nonce);
            assert!(reply(&out, "timeout").unwrap_err().contains("超时"));
            inner.devices_request(
                &requester,
                "expire".into(),
                DeviceAction::Ping,
                target.clone(),
                String::new(),
                String::new(),
            );
            inner.device_probes.values_mut().next().unwrap().started = Instant::now() - PROBE_WAIT;
            inner.expire_device_probes();
            assert!(reply(&out, "expire")
                .unwrap_err()
                .contains("未取得设备回执"));

            inner.devices_request(
                &requester,
                "generation".into(),
                DeviceAction::Ping,
                target.clone(),
                String::new(),
                String::new(),
            );
            let nonce = inner.device_probes.keys().next().unwrap().clone();
            inner.seats.get_mut(&host).unwrap().gen += 1;
            inner.device_pong(&host, &nonce);
            assert_eq!(
                inner.device_probes.len(),
                1,
                "replacement socket cannot acknowledge old probe"
            );
            inner.expire_device_probes();
            assert!(reply(&out, "generation")
                .unwrap_err()
                .contains("未取得设备回执"));

            let (duplicate, _) = join(&mut inner, "target", true, "two");
            inner.devices_request(
                &requester,
                "ambiguous".into(),
                DeviceAction::Assign,
                target.clone(),
                "do not run".into(),
                String::new(),
            );
            assert!(reply(&out, "ambiguous").unwrap_err().contains("多个连接"));
            assert!(inner.runner_host(&target).is_none());
            assert!(inner.jobs.is_empty());
            inner.clients.remove(&host);
            inner.clients.remove(&duplicate);
            inner.devices_request(
                &requester,
                "offline".into(),
                DeviceAction::Assign,
                target.clone(),
                "do not fall back".into(),
                String::new(),
            );
            assert!(reply(&out, "offline").unwrap_err().contains("不在线"));
            assert!(inner.runner_host(&target).is_none());
            assert!(inner.jobs.is_empty());
            // The same person is still connected on control; never send work there.
            assert!(inner.live("alice"));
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
    async fn device_target_on_secondary_device_resolves_person_owned_mount() {
        let (hub, dir) = hub().await;
        {
            let mut inner = hub.inner.lock().await;
            let (primary, _) = join(&mut inner, "desk-a", true, "");
            let (secondary, out_secondary) = join(&mut inner, "desk-b", true, "");
            let (requester, out_requester) = join(&mut inner, "control", false, "");
            std::fs::write(dir.join("agents/worker.md"), "worker duty").unwrap();
            inner.mount(&primary, "worker", true, None, None);
            let target = device_agent_target("alice", "desk-b", "worker");
            assert_eq!(inner.runner_host(&target), Some(secondary.clone()));
            inner.devices_request(
                &requester,
                "assign-secondary".into(),
                DeviceAction::Assign,
                target,
                "secondary only".into(),
                String::new(),
            );
            let id = reply(&out_requester, "assign-secondary").unwrap()["job_id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(frames(&out_secondary).iter().any(|msg| matches!(msg,
                ServerMsg::Job { job_id, voice, .. } if job_id == &id && voice == "worker")));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod rumi_tests {
    use super::*;

    #[tokio::test]
    async fn qualified_rumi_assignment_matches_short_name_editor_grants() {
        for qualified in [false, true] {
            for (source, edit) in [("fiction-editor", true), ("fiction-visitor", false)] {
                let dir = std::env::temp_dir().join(format!("rumi-runner-grants-{}", nid()));
                let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
                    .await
                    .unwrap();
                {
                    let mut inner = hub.inner.lock().await;
                    inner.editors.insert("fiction-editor".into());
                    let mut clients = Vec::new();
                    for device in ["fiction-desk-a", "fiction-desk-b"] {
                        let out = Outbox::new();
                        let (key, _) = inner
                            .join(
                                &out,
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
                        clients.push((key, out));
                    }
                    let runner = if qualified {
                        device_agent_target("fiction-owner", "fiction-desk-b", RUMI)
                    } else {
                        RUMI.into()
                    };
                    inner.on_dispatch(
                        &clients[0].0,
                        ClientMsg::Assign {
                            text: "fictional runner authorization".into(),
                            runner: Some(runner.clone()),
                            from: Some(source.into()),
                            priority: None,
                            resources: Vec::new(),
                            depends_on: Vec::new(),
                            to: None,
                            loop_on: Some(false),
                            loop_max: None,
                        },
                    );
                    assert_eq!(inner.jobs.len(), 1, "{qualified}/{source}");
                    let job = inner.jobs.values().next().unwrap();
                    assert!(job.rumi, "{qualified}/{source}");
                    assert_eq!(job.edit, edit, "{qualified}/{source}");
                    assert_eq!(job.asker, source);
                    assert_eq!(job.runner, runner);
                    assert_eq!(job.scope, Scope::Room);
                    let (host, out) = &clients[usize::from(qualified)];
                    assert_eq!(job_host(job), host);
                    assert!(out.inner.lock().unwrap().q.iter().any(|item| matches!(
                        serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                        ServerMsg::Job { job_id, rumi: true, edit: actual, .. }
                            if job_id == job.id && actual == edit
                    )));
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn device_tools_route_rumi_to_its_device_without_edit_escalation_or_alias_loss() {
        let dir = std::env::temp_dir().join(format!("rumi-device-editor-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let mut clients = Vec::new();
            for device in ["desk-a", "desk-b"] {
                let out = Outbox::new();
                let (key, _) = inner
                    .join(
                        &out,
                        ClientMsg::Join {
                            name: "alice".into(),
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
                clients.push((key, out));
            }
            let target = device_agent_target("alice", "desk-b", RUMI);
            assert_eq!(inner.runner_host(RUMI), Some(clients[0].0.clone()));
            assert_eq!(inner.resolve_runner(Some(&target)).unwrap(), target);
            assert_eq!(canon_agent(&target), Some(target.clone()));
            inner.devices_request(
                &clients[0].0,
                "assign-rumi".into(),
                DeviceAction::Assign,
                target.clone(),
                "only desk-b rumi".into(),
                String::new(),
            );
            let job = inner
                .jobs
                .values()
                .find(|job| job.runner == target)
                .unwrap();
            assert!(job.rumi && !job.edit);
            assert_eq!(job_host(job), clients[1].0);
            assert_eq!(shown_runner(job), target);
            let sent = clients[1].1.inner.lock().unwrap();
            assert!(sent.q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                ServerMsg::Job { rumi:true, edit:false, voice, .. } if voice.is_empty()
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
            crate::protocol::device_agent_parts(target).filter(|(owner, _, _)| owner == "*");
        let mut endpoints = self.device_endpoints().into_iter().filter(|e| {
            e.target == target
                || selected.as_ref().is_some_and(|(_, device, agent)| {
                    crate::protocol::device_agent_parts(&e.target).is_some_and(
                        |(_, candidate, name)| {
                            candidate == *device
                                && (name == *agent
                                    || crate::protocol::is_rumi(&name)
                                        && crate::protocol::is_rumi(agent))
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

    pub(super) fn device_backends(&self) -> Vec<crate::protocol::Backend> {
        self.device_endpoints()
            .into_iter()
            .map(|endpoint| {
                let seat = &self.seats[&endpoint.host];
                let place = self.device_mounts.get(&(
                    endpoint.agent.clone(),
                    seat.person.clone(),
                    seat.device.clone(),
                ));
                crate::protocol::Backend {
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
            let result = crate::device_state::read_ci_gate(&self.data)
                .map(|gate| json!({"devices":merged,"ci_gate":gate}));
            self.devices_reply(who, id, result);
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
