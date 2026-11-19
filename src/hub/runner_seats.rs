//! A runner and a TUI on the same device share one execution seat.

use super::*;
use crate::client::runner::SESSION;

impl Inner {
    pub(super) fn execution_job_host(&self, job: &Job) -> Option<String> {
        let host = self.runner_host(&shown_runner(job))?;
        if job.chat || job.foreground {
            return Some(host);
        }
        let rejected = |key: &str| {
            self.toolless_seats.get(key).is_some_and(|generation| {
                self.seats.get(key).map(|seat| seat.gen).unwrap_or_default() == *generation
            })
        };
        if !rejected(&host) {
            return Some(host);
        }
        let seat = self
            .seats
            .get(&host)
            .filter(|seat| !seat.device.is_empty())?;
        self.seats
            .iter()
            .filter(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && (if job.rumi { other.editor } else { other.agent })
                    && self.clients.contains_key(*key)
                    && !self.silent.contains(*key)
                    && !self.draining_runners.contains(*key)
                    && !rejected(key)
            })
            .min_by_key(|(_, other)| (other.session != SESSION, other.gen))
            .map(|(key, _)| key.clone())
    }

    pub(super) fn reject_toolless_job(&mut self, host: &str, id: &str) {
        let generation = self
            .seats
            .get(host)
            .map(|seat| seat.gen)
            .unwrap_or_default();
        self.toolless_seats.insert(host.into(), generation);
        self.main_repo_guards.remove(id);
        let job = self.jobs.get_mut(id).expect("validated inflight job");
        job.runner = pinned_runner(job);
        job.life = Life::Queued;
        job.host.clear();
        job.answer.clear();
        job.execution = Default::default();
        job.status = "执行席位无工具，等待同设备带工具席位".into();
        let job = job.clone();
        crate::jobs::task::append_log(
            &self.data,
            id,
            "routing",
            None,
            host,
            crate::agent::copilot::EXECUTION_TOOLS_REQUIRED,
        );
        self.archive(&job, "queued", &job.status);
        self.promote(&job.runner);
    }

    pub(super) fn idle_runner_host(&self, hosts: Vec<String>, editor: bool) -> Option<String> {
        let mut hosts: Vec<_> = hosts
            .into_iter()
            .filter(|host| self.clients.contains_key(host) && !self.silent.contains(host))
            .map(|host| self.execution_host(host, editor))
            .collect();
        hosts.sort();
        hosts.dedup();
        let mut ranked = Vec::new();
        for host in hosts {
            let limit = match self.node_background_limit(&host) {
                Ok(limit) => limit,
                Err(error) => {
                    crate::log_err(&self.data, &error);
                    return None;
                }
            };
            let count = self.node_background_count(&host);
            let generation = self
                .seats
                .get(&host)
                .map(|seat| seat.gen)
                .unwrap_or_default();
            ranked.push((count >= limit, count, generation, host));
        }
        ranked.into_iter().min().map(|(_, _, _, host)| host)
    }

    pub(super) fn register_device_mount(
        &mut self,
        host: &str,
        name: &str,
        mount: &crate::agent::backends::Mount,
    ) -> bool {
        let Some(seat) = self.seats.get(host).filter(|seat| !seat.device.is_empty()) else {
            return false;
        };
        self.device_mounts
            .insert(
                (name.into(), seat.person.clone(), seat.device.clone()),
                mount.clone(),
            )
            .as_ref()
            != Some(mount)
    }

    pub(super) fn registered_mount_host(&self, name: &str) -> Option<Option<String>> {
        let registrations: Vec<_> = self
            .device_mounts
            .keys()
            .filter(|(agent, _, _)| agent == name)
            .collect();
        if registrations.is_empty() {
            return None;
        }
        Some(
            self.idle_runner_host(
                self.seats
                    .iter()
                    .filter(|(host, seat)| {
                        seat.agent
                            && self.clients.contains_key(*host)
                            && registrations.iter().any(|(_, person, device)| {
                                person == &seat.person && device == &seat.device
                            })
                    })
                    .map(|(host, _)| host.clone())
                    .collect(),
                crate::protocol::is_rumi(name),
            ),
        )
    }

    pub(super) fn has_runner_pair(&self, host: &str) -> bool {
        let Some(seat) = self.seats.get(host) else {
            return false;
        };
        !seat.device.is_empty()
            && self.seats.iter().any(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && other.session == SESSION
                    && self.clients.contains_key(key)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{runner, ClientOpts};
    use std::time::Duration;
    use tokio::time::timeout;

    fn frames(out: &Outbox) -> Vec<ServerMsg> {
        out.inner
            .lock()
            .unwrap()
            .q
            .iter()
            .map(|item| serde_json::from_slice(&item.frame[4..]).unwrap())
            .collect()
    }

    fn join_tui(inner: &mut Inner, device: &str) -> (String, u64, Outbox) {
        let out = Outbox::new();
        let (key, gen) = inner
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
        (key, gen, out)
    }

    fn options(hub: &Hub, data: &Path) -> ClientOpts {
        ClientOpts {
            host: hub.addr.ip().to_string(),
            port: hub.addr.port(),
            token: String::new(),
            name: Some("fiction-owner".into()),
            allow_tools: true,
            accept_dm: true,
            edit: true,
            data: data.to_path_buf(),
        }
    }

    #[cfg(unix)]
    fn backend(data: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let output = std::process::Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .expect("node test dependency");
        assert!(output.status.success());
        let node = String::from_utf8(output.stdout).unwrap();
        let script = format!(
            r#"#!{}
    const fs = require("fs");
    const root = {};
    let buffer = Buffer.alloc(0);
    function emit(message) {{
      const body = Buffer.from(JSON.stringify(message));
      fs.writeSync(1, `Content-Length: ${{body.length}}\r\n\r\n`);
      fs.writeSync(1, body);
    }}
    function handle(msg) {{
      if (msg.id === undefined) return;
      let result = {{success:true}};
      if (msg.method === "ping") result = {{message:"pong: rumi", protocolVersion:3}};
      if (msg.method === "session.create") result = {{sessionId:msg.params.sessionId}};
      if (msg.method === "session.send") {{
        fs.appendFileSync(root + "/sent", JSON.stringify(msg.params) + "\n");
        const sid = msg.params.sessionId;
        emit({{jsonrpc:"2.0", id:msg.id, result:{{messageId:sid}}}});
        if (msg.params.prompt.includes("fiction-stall") && !fs.existsSync(root + "/resume")) return;
        const event = (type, data) => emit({{jsonrpc:"2.0", method:"session.event",
          params:{{sessionId:sid, event:{{type, data}}}}}});
        event("assistant.message", {{content:"fiction-runner-result"}});
        event("session.idle", {{}});
        return;
      }}
      emit({{jsonrpc:"2.0", id:msg.id, result}});
    }}
    process.stdin.on("data", chunk => {{
      buffer = Buffer.concat([buffer, chunk]);
      for (;;) {{
        const cut = buffer.indexOf("\r\n\r\n");
        if (cut < 0) break;
        const header = /content-length:\s*(\d+)/i.exec(buffer.slice(0, cut).toString());
        if (!header) process.exit(2);
        const end = cut + 4 + Number(header[1]);
        if (buffer.length < end) break;
        const msg = JSON.parse(buffer.slice(cut + 4, end).toString());
        buffer = buffer.slice(end);
        handle(msg);
      }}
    }});
    process.stdin.on("end", () => process.exit(0));
    "#,
            node.trim(),
            serde_json::to_string(data.to_str().unwrap()).unwrap()
        );
        let bin = data.join("fiction-backend");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    async fn wait_for(hub: &Hub, predicate: impl Fn(&Inner) -> bool) {
        timeout(Duration::from_secs(8), async {
            loop {
                if predicate(&*hub.inner.lock().await) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runner condition timed out");
    }

    async fn fixture() -> (Hub, PathBuf, String) {
        let data = crate::test_util::scratch();
        let agent = format!("fiction-{}", nid());
        std::fs::create_dir_all(data.join("agents")).unwrap();
        std::fs::write(
            data.join("agents").join(format!("{agent}.md")),
            "Fictional test duty.",
        )
        .unwrap();
        crate::agent::backends::save(
            &data,
            &HashMap::from([(
                agent.clone(),
                crate::agent::backends::Mount {
                    owner: "fiction-owner".into(),
                    cwd: data.display().to_string(),
                    context: String::new(),
                },
            )]),
        );
        let host = std::net::Ipv4Addr::LOCALHOST.to_string();
        let hub = start_hub(&host, 0, String::new(), data.clone())
            .await
            .unwrap();
        (hub, data, agent)
    }

    async fn assign(hub: &Hub, agent: &str, text: &str) -> String {
        hub.inner
            .lock()
            .await
            .assign(
                agent,
                Scope::Room,
                "fiction-requester",
                None,
                text.into(),
                AskFlags::task(None),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn runner_drain_ack_prevents_later_dispatch() {
        let (hub, data, agent) = fixture().await;
        let out = Outbox::new();
        let mut inner = hub.inner.lock().await;
        let (key, _) = inner
            .join(
                &out,
                ClientMsg::Join {
                    name: "fiction-owner".into(),
                    token: String::new(),
                    agent: true,
                    editor: true,
                    silent: false,
                    device: "fiction-device".into(),
                    client_kind: ClientKind::Desktop,
                    session: SESSION.into(),
                },
            )
            .unwrap();
        inner.on_client(&key, ClientMsg::RunnerDrain { id: "drain".into() });
        assert!(frames(&out).iter().any(|message| matches!(
            message, ServerMsg::RunnerDrainAck { id } if id == "drain"
        )));
        let id = inner
            .assign(
                &agent,
                Scope::Room,
                "fiction-requester",
                None,
                "must wait".into(),
                AskFlags::task(None),
            )
            .unwrap();
        assert!(inner.jobs[&id].life == Life::Queued);
        assert!(!frames(&out).iter().any(|message| matches!(
            message, ServerMsg::Job { job_id, .. } if job_id == &id
        )));
        drop(inner);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_without_tui_mounts_executes_and_reports() {
        let (hub, data, agent) = fixture().await;
        let mut opts = options(&hub, &data);
        let bin = backend(&data);
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process =
            tokio::spawn(
                async move { runner::connection(&mut opts, &bin, &cwd, &mut stopped).await },
            );
        wait_for(&hub, |inner| {
            inner.registered_mount_host(&agent).flatten().is_some()
        })
        .await;
        let out = Outbox::new();
        hub.inner
            .lock()
            .await
            .clients
            .insert("fiction-requester".into(), out.clone());
        let id = assign(&hub, &agent, "fiction normal work").await;
        wait_for(&hub, |inner| !inner.jobs.contains_key(&id)).await;
        assert!(frames(&out).iter().any(|msg| matches!(msg,
                ServerMsg::Prog { job_id, phase: Phase::Done, text, .. }
                    if job_id == &id && text == "fiction-runner-result")));
        assert!(std::fs::read_to_string(data.join("sent"))
            .unwrap()
            .contains("fiction normal work"));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(8), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        crate::agent::copilot::drop_voice(&agent);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn runner_and_tui_share_one_executor_in_both_login_orders() {
        for runner_first in [true, false] {
            let (hub, data, agent) = fixture().await;
            {
                let mut inner = hub.inner.lock().await;
                let device = "fiction-device";
                let runner_out = Outbox::new();
                let runner_msg = || ClientMsg::Join {
                    name: "fiction-owner".into(),
                    token: String::new(),
                    agent: true,
                    editor: true,
                    silent: false,
                    device: device.into(),
                    client_kind: ClientKind::Desktop,
                    session: SESSION.into(),
                };
                let (runner_key, runner_gen, tui_key, tui_gen, tui_out) = if runner_first {
                    let (key, gen) = inner.join(&runner_out, runner_msg()).unwrap();
                    let (tui, tgen, out) = join_tui(&mut inner, device);
                    (key, gen, tui, tgen, out)
                } else {
                    let (tui, tgen, out) = join_tui(&mut inner, device);
                    let (key, gen) = inner.join(&runner_out, runner_msg()).unwrap();
                    (key, gen, tui, tgen, out)
                };
                assert_ne!(runner_key, tui_key);
                assert_eq!(inner.seats.len(), 2);
                let winner = if runner_first { &runner_key } else { &tui_key };
                let loser = if runner_first { &tui_key } else { &runner_key };
                let target = crate::protocol::device_agent_target("fiction-owner", device, &agent);
                for name in [&agent, RUMI, &target] {
                    assert_eq!(inner.runner_host(name).as_ref(), Some(winner));
                }
                let id = inner
                    .assign(
                        &agent,
                        Scope::Room,
                        "fiction-requester",
                        None,
                        "fiction single dispatch".into(),
                        AskFlags::task(None),
                    )
                    .unwrap();
                assert_eq!(&inner.jobs[&id].host, winner);
                let count = |out: &Outbox| {
                    frames(out)
                        .iter()
                        .filter(|msg| {
                            matches!(msg,
                        ServerMsg::Job { job_id, .. } if job_id == &id)
                        })
                        .count()
                };
                assert_eq!(count(&runner_out) + count(&tui_out), 1);
                assert_eq!(count(if runner_first { &tui_out } else { &runner_out }), 0);
                let before = inner.jobs[&id].host.clone();
                let loser_gen = if runner_first { tui_gen } else { runner_gen };
                inner.leave(loser, loser_gen, None);
                assert_eq!(
                    inner.jobs[&id].host, before,
                    "standby disconnect must not cancel work"
                );
                assert!(inner.jobs[&id].life == Life::Inflight);
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_disconnect_requeues_persists_and_resumes_same_job() {
        let (hub, data, agent) = fixture().await;
        let mut opts = options(&hub, &data);
        let bin = backend(&data);
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process =
            tokio::spawn(
                async move { runner::connection(&mut opts, &bin, &cwd, &mut stopped).await },
            );
        wait_for(&hub, |inner| {
            inner.registered_mount_host(&agent).flatten().is_some()
        })
        .await;
        let id = assign(&hub, &agent, "fiction-stall").await;
        timeout(Duration::from_secs(8), async {
            while !data.join("sent").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stop.send(true).unwrap();
        timeout(Duration::from_secs(8), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        wait_for(&hub, |inner| {
            inner
                .jobs
                .get(&id)
                .is_some_and(|job| job.life == Life::Queued)
        })
        .await;
        let queue: Vec<Job> =
            serde_json::from_slice(&std::fs::read(data.join("log/queue.json")).unwrap()).unwrap();
        assert!(queue
            .iter()
            .any(|job| job.id == id && job.life == Life::Queued && job.host.is_empty()));
        std::fs::write(data.join("resume"), "").unwrap();
        let mut opts = options(&hub, &data);
        let bin = data.join("fiction-backend");
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process =
            tokio::spawn(
                async move { runner::connection(&mut opts, &bin, &cwd, &mut stopped).await },
            );
        wait_for(&hub, |inner| !inner.jobs.contains_key(&id)).await;
        assert_eq!(
            std::fs::read_to_string(data.join("sent"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        stop.send(true).unwrap();
        timeout(Duration::from_secs(8), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        crate::agent::copilot::drop_voice(&agent);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_on_second_device_uses_its_local_mount_not_other_tui() {
        let (hub, data, agent) = fixture().await;
        let (_, _, other) = join_tui(&mut *hub.inner.lock().await, "fiction-other-device");
        let mut opts = options(&hub, &data);
        let device = crate::client::device::stable_device(&data);
        let bin = backend(&data);
        let (stop, mut stopped) = watch::channel(false);
        let cwd = data.clone();
        let process =
            tokio::spawn(
                async move { runner::connection(&mut opts, &bin, &cwd, &mut stopped).await },
            );
        wait_for(&hub, |inner| {
            inner.registered_mount_host(&agent).flatten().is_some()
        })
        .await;
        {
            let inner = hub.inner.lock().await;
            let host = inner.runner_host(&agent).unwrap();
            assert_eq!(inner.seats[&host].device, device);
            assert_eq!(inner.seats[&host].session, SESSION);
            let target = crate::protocol::device_agent_target("fiction-owner", &device, &agent);
            assert_eq!(inner.runner_host(&target), Some(host));
            let row = inner
                .backend_rows()
                .into_iter()
                .find(|row| row.name == target)
                .unwrap();
            assert_eq!(Path::new(&row.cwd), data.canonicalize().unwrap());
        }
        let id = assign(&hub, &agent, "fiction second device").await;
        wait_for(&hub, |inner| !inner.jobs.contains_key(&id)).await;
        assert!(!frames(&other).iter().any(|msg| matches!(msg,
                ServerMsg::Job { job_id, .. } if job_id == &id)));
        stop.send(true).unwrap();
        timeout(Duration::from_secs(8), process)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        wait_for(&hub, |inner| inner.runner_host(&agent).is_none()).await;
        crate::agent::copilot::drop_voice(&agent);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_preserves_renamed_identity_and_mounts_on_reconnect() {
        let (hub, data, agent) = fixture().await;
        let mut opts = options(&hub, &data);
        let bin = backend(&data);
        for reconnect in [false, true] {
            let cwd = data.clone();
            let executable = bin.clone();
            let (stop, mut stopped) = watch::channel(false);
            let process = tokio::spawn(async move {
                let result = runner::connection(&mut opts, &executable, &cwd, &mut stopped).await;
                (result, opts)
            });
            wait_for(&hub, |inner| inner.runner_host(&agent).is_some()).await;
            if !reconnect {
                let mut inner = hub.inner.lock().await;
                let host = inner.runner_host(&agent).unwrap();
                inner.on_client(
                    &host,
                    ClientMsg::Rename {
                        name: "fiction-renamed".into(),
                    },
                );
                drop(inner);
                wait_for(&hub, |_| {
                    crate::agent::backends::load(&data)[&agent].owner == "fiction-renamed"
                })
                .await;
            }
            let id = assign(&hub, &agent, "fiction renamed execution").await;
            wait_for(&hub, |inner| !inner.jobs.contains_key(&id)).await;
            stop.send(true).unwrap();
            let (result, updated) = timeout(Duration::from_secs(8), process)
                .await
                .unwrap()
                .unwrap();
            result.unwrap();
            opts = updated;
            assert_eq!(opts.name.as_deref(), Some("fiction-renamed"));
            assert_eq!(
                crate::agent::backends::load(&data)[&agent].owner,
                "fiction-renamed"
            );
            wait_for(&hub, |inner| inner.runner_host(&agent).is_none()).await;
        }
        crate::agent::copilot::drop_voice(&agent);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn same_name_rename_preserves_devices_jobs_and_subscriptions() {
        for existing_target in [false, true] {
            for rename_from_tui in [false, true] {
                let (hub, data, _) = fixture().await;
                {
                    let mut inner = hub.inner.lock().await;
                    let join = |name: &str, device: &str, session: &str| ClientMsg::Join {
                        name: name.into(),
                        token: String::new(),
                        agent: true,
                        editor: true,
                        silent: false,
                        device: device.into(),
                        client_kind: ClientKind::Desktop,
                        session: session.into(),
                    };
                    let target_out = Outbox::new();
                    let target = existing_target.then(|| {
                        inner
                            .join(&target_out, join("fiction-owner", "desk-a", SESSION))
                            .unwrap()
                            .0
                    });
                    let runner_out = Outbox::new();
                    let (runner, _) = inner
                        .join(&runner_out, join("fiction-source", "desk-b", SESSION))
                        .unwrap();
                    let tui_out = Outbox::new();
                    let (tui, _) = inner
                        .join(&tui_out, join("fiction-source", "desk-b", ""))
                        .unwrap();
                    inner.task_subscribers.insert(tui.clone());
                    inner.cron_subscribers.insert(tui.clone());
                    let mut flags = AskFlags::task(Some(tui.clone()));
                    flags.loop_on = false;
                    let id = inner
                        .assign(
                            "fiction-source",
                            Scope::Room,
                            "fiction-requester",
                            None,
                            "fiction rename while running".into(),
                            flags,
                        )
                        .unwrap();
                    assert_eq!(inner.jobs[&id].host, runner);
                    let caller = if rename_from_tui { &tui } else { &runner };
                    let renamed = inner.on_client(
                        caller,
                        ClientMsg::Rename {
                            name: "fiction-owner".into(),
                        },
                    );
                    let renamed_runner =
                        inner.seat_key("fiction-owner", "desk-b", SESSION).unwrap();
                    let renamed_tui = inner.seat_key("fiction-owner", "desk-b", "").unwrap();
                    assert_eq!(
                        renamed,
                        if rename_from_tui {
                            renamed_tui.clone()
                        } else {
                            renamed_runner.clone()
                        }
                    );
                    assert_eq!(inner.peers(), ["fiction-owner"]);
                    assert_eq!(
                        inner.device_list().len(),
                        if existing_target { 2 } else { 1 }
                    );
                    assert!(inner.keys_of("fiction-source").is_empty());
                    assert_eq!(inner.jobs[&id].host, renamed_runner);
                    assert_eq!(inner.jobs[&id].execution_device, "desk-b");
                    assert_eq!(inner.jobs[&id].runner, "fiction-owner");
                    assert_eq!(inner.jobs[&id].watch.as_deref(), Some(renamed_tui.as_str()));
                    assert!(inner.task_subscribers.contains(&renamed_tui));
                    assert!(inner.cron_subscribers.contains(&renamed_tui));
                    assert_eq!(inner.execution_host(renamed_tui, false), renamed_runner);
                    assert!(frames(&runner_out).iter().any(|msg| matches!(msg,
                        ServerMsg::Name { name } if name == "fiction-owner")));
                    assert!(frames(&tui_out).iter().any(|msg| matches!(msg,
                        ServerMsg::Name { name } if name == "fiction-owner")));
                    assert!(!frames(&target_out).iter().any(|msg| matches!(
                        msg,
                        ServerMsg::Cancel { .. } | ServerMsg::Name { .. }
                    )));
                    if let Some(target) = target {
                        assert_eq!(inner.seats[&target].device, "desk-a");
                        assert!(inner.clients.contains_key(&target));
                    }
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(data).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn same_name_primary_disconnect_keeps_other_device_mounted_job() {
        let (hub, data, agent) = fixture().await;
        {
            let mut inner = hub.inner.lock().await;
            let (primary, generation, _) = join_tui(&mut inner, "desk-a");
            let (other, _, other_out) = join_tui(&mut inner, "desk-b");
            let mount = inner.mounts[&agent].clone();
            inner.register_device_mount(&other, &agent, &mount);
            let mut flags = AskFlags::task(None);
            flags.loop_on = false;
            let id = inner
                .assign(
                    &agent,
                    Scope::Room,
                    "fiction-requester",
                    None,
                    "fiction surviving device".into(),
                    flags,
                )
                .unwrap();
            assert_eq!(inner.jobs[&id].host, other);
            inner.leave(&primary, generation, None);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert_eq!(inner.jobs[&id].host, other);
            assert_eq!(inner.runner_host(&agent), Some(other.clone()));
            assert_eq!(inner.peers(), ["fiction-owner"]);
            assert!(!frames(&other_out).iter().any(|msg| matches!(msg,
                ServerMsg::Cancel { job_id } if job_id == &id)));
            inner.finish_inflight(&other, &id, Phase::Done, "fiction result".into());
            assert!(!inner.jobs.contains_key(&id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn runner_executor_disconnect_moves_same_job_to_standby() {
        for runner_first in [true, false] {
            let (hub, data, agent) = fixture().await;
            {
                let mut inner = hub.inner.lock().await;
                let out = Outbox::new();
                let msg = || ClientMsg::Join {
                    name: "fiction-owner".into(),
                    token: String::new(),
                    agent: true,
                    editor: true,
                    silent: false,
                    device: "fiction-device".into(),
                    client_kind: ClientKind::Desktop,
                    session: SESSION.into(),
                };
                let (runner, rgen, tui, tgen) = if runner_first {
                    let (key, gen) = inner.join(&out, msg()).unwrap();
                    let (tui, tgen, _) = join_tui(&mut inner, "fiction-device");
                    (key, gen, tui, tgen)
                } else {
                    let (tui, tgen, _) = join_tui(&mut inner, "fiction-device");
                    let (key, gen) = inner.join(&out, msg()).unwrap();
                    (key, gen, tui, tgen)
                };
                let id = inner
                    .assign(
                        &agent,
                        Scope::Room,
                        "fiction-requester",
                        None,
                        "fiction retry same job".into(),
                        AskFlags::task(None),
                    )
                    .unwrap();
                let (winner, gen, standby) = if runner_first {
                    (&runner, rgen, &tui)
                } else {
                    (&tui, tgen, &runner)
                };
                assert_eq!(&inner.jobs[&id].host, winner);
                inner.leave(winner, gen, None);
                assert!(inner.jobs[&id].life == Life::Inflight);
                assert_eq!(&inner.jobs[&id].host, standby);
                assert_eq!(inner.jobs.len(), 1);
            }
            hub.shutdown().await;
            std::fs::remove_dir_all(data).unwrap();
        }
    }
}

impl Inner {
    pub(super) fn execution_host(&self, host: String, editor: bool) -> String {
        if !self.has_runner_pair(&host) {
            return host;
        }
        let seat = &self.seats[&host];
        // Keep the first capable connection until it leaves; a second login
        // must not move running jobs or steal the next slot.
        self.seats
            .iter()
            .filter(|(key, other)| {
                other.person == seat.person
                    && other.device == seat.device
                    && (if editor { other.editor } else { other.agent })
                    && self.clients.contains_key(*key)
            })
            .min_by_key(|(_, other)| other.gen)
            .map(|(key, _)| key.clone())
            .unwrap_or(host)
    }

    pub(super) fn requeue_runner_host(&mut self, host: &str) {
        let mut jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.host == host && job.life == Life::Inflight)
            .cloned()
            .collect();
        jobs.sort_by_key(|job| job.seq);
        for mut job in jobs {
            self.send_to(
                host,
                &ServerMsg::Cancel {
                    job_id: job.id.clone(),
                },
            );
            job.life = Life::Queued;
            job.host.clear();
            job.execution_device.clear();
            job.answer.clear();
            job.execution = Default::default();
            job.status = "执行端断线，已回到任务池".into();
            self.jobs.insert(job.id.clone(), job.clone());
            self.archive(&job, "queued", &job.status);
        }
        if let Err(error) = self.save_queue() {
            crate::log_err(&self.data, &format!("runner 断线回池未持久化：{error}"));
            self.note(&error);
        }
    }
}
