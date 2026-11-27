//! Hub integration and behavior regression tests.

use super::*;
use rumi_core::wire::{read_msg, write_msg};
use std::path::PathBuf;
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

struct Conn {
    r: tokio::net::tcp::OwnedReadHalf,
    w: tokio::net::tcp::OwnedWriteHalf,
}

impl Conn {
    async fn join(addr: SocketAddr, name: &str) -> Self {
        Self::enter(addr, name, false, false).await
    }

    async fn edit(addr: SocketAddr, name: &str) -> Self {
        Self::enter(addr, name, true, true).await
    }

    async fn enter(addr: SocketAddr, name: &str, agent: bool, editor: bool) -> Self {
        let sock = TcpStream::connect(addr).await.unwrap();
        let _ = sock.set_nodelay(true);
        let (r, mut w) = sock.into_split();
        write_msg(
            &mut w,
            &ClientMsg::Join {
                name: name.into(),
                token: String::new(),
                agent,
                editor,
                silent: false,
                device: String::new(),
                client_kind: ClientKind::Unknown,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        Self { r, w }
    }

    async fn enter_device(
        addr: SocketAddr,
        name: &str,
        agent: bool,
        device: &str,
        kind: ClientKind,
    ) -> Self {
        let sock = TcpStream::connect(addr).await.unwrap();
        let _ = sock.set_nodelay(true);
        let (r, mut w) = sock.into_split();
        write_msg(
            &mut w,
            &ClientMsg::Join {
                name: name.into(),
                token: String::new(),
                agent,
                editor: false,
                silent: false,
                device: device.into(),
                client_kind: kind,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        Self { r, w }
    }

    async fn send(&mut self, msg: &ClientMsg) {
        write_msg(&mut self.w, msg).await.unwrap();
    }

    async fn ghost(addr: SocketAddr) -> Self {
        let sock = TcpStream::connect(addr).await.unwrap();
        let _ = sock.set_nodelay(true);
        let (r, mut w) = sock.into_split();
        write_msg(
            &mut w,
            &ClientMsg::Join {
                name: "send".into(),
                token: String::new(),
                agent: false,
                editor: false,
                silent: true,
                device: "Pixel".into(),
                client_kind: ClientKind::Phone,
                session: String::new(),
            },
        )
        .await
        .unwrap();
        Self { r, w }
    }

    async fn recv(&mut self) -> ServerMsg {
        timeout(Duration::from_secs(5), read_msg(&mut self.r))
            .await
            .expect("timeout")
            .expect("read")
    }
}

async fn until<F>(conn: &mut Conn, mut pred: F) -> ServerMsg
where
    F: FnMut(&ServerMsg) -> bool,
{
    for _ in 0..12 {
        let msg = conn.recv().await;
        if pred(&msg) {
            return msg;
        }
    }
    panic!("missing expected frame");
}

fn write_duty(dir: &Path, name: &str, body: &str) {
    let agents = dir.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join(format!("{name}.md")), body).unwrap();
}

fn scratch() -> PathBuf {
    crate::test_util::scratch()
}

async fn result(conn: &mut Conn, id: &str, text: &str) {
    conn.send(&ClientMsg::Prog {
        job_id: id.into(),
        scope: Scope::Room,
        asker: "ignored".into(),
        to: None,
        phase: Phase::Done,
        text: text.into(),
        gateway_diag: None,
    })
    .await;
}

#[tokio::test]
async fn aide_monitor_runs_without_blocking_hub_or_other_jobs() {
    use axum::{extract::OriginalUri, routing::post, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let data = scratch();
    let home = data.join("home");
    let config = home.join(".rumi");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("key.json"),
        r#"{"token":"fictional-token","app_key":"fictional-key"}"#,
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    std::fs::write(
        config.join("aide.json"),
        serde_json::json!({
            "url":format!("http://{}", listener.local_addr().unwrap()),
            "workspace":"fictional", "tenant":"fictional", "portfolio":"fictional",
            "key_file":"key.json"
        })
        .to_string(),
    )
    .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let router = Router::new().route(
        "/v3/max/orca/public/session/:method",
        post(move |uri: OriginalUri| {
            let count = count.clone();
            async move {
                let data = if uri.0.path().ends_with("/listWorkspaceSessions") {
                    let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                    match n {
                        1 => tokio::time::sleep(Duration::from_millis(300)).await,
                        2 => tokio::time::sleep(Duration::from_millis(800)).await,
                        _ => {}
                    }
                    let status = if n == 2 { "RUNNING" } else { "IDLE" };
                    serde_json::json!({"sessions":[{"sessionId":"fictional-session","status":status}],"total":1})
                } else {
                    assert!(uri.0.path().ends_with("/getChatMessageHistory"));
                    let running = count.load(Ordering::SeqCst) == 2;
                    let events = if running {
                        serde_json::json!([{"event":{"type":"state","state":"RUNNING","timestamp":2}}])
                    } else {
                        serde_json::json!([
                            {"event":{"type":"ai_message","message":"fictional result","timestamp":3}},
                            {"event":{"type":"state","state":"IDLE","timestamp":4}}
                        ])
                    };
                    serde_json::json!({"messages":[{"content":{"type":"chat:msg","payload":events}}],"total":1})
                };
                Json(serde_json::json!({"code":1,"data":data}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let output = tokio::time::timeout(
        Duration::from_secs(12),
        tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hub::tests::aide_monitor_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", &home)
            .env("RUMI_TEST_AIDE_MONITOR", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("AIDE monitor child timed out")
    .unwrap();
    server.abort();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(reads.load(Ordering::SeqCst), 3);
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
#[ignore = "isolated child of the AIDE monitor mock"]
async fn aide_monitor_child() {
    assert_eq!(std::env::var("RUMI_TEST_AIDE_MONITOR").unwrap(), "1");
    let read = tokio::spawn(async {
        crate::agent::tools::aide::call_async(&serde_json::json!({
            "action":"get","session_id":"fictional-session","since":0
        }))
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!read.is_finished(), "AIDE read blocked the runtime");
    let read = read.await.unwrap().unwrap();
    assert_eq!(read["last_ai_message"], "fictional result");

    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let id;
    {
        let mut inner = hub.inner.lock().await;
        inner
            .clients
            .insert("fiction-executor".into(), Outbox::new());
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        let root = inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "fiction monitor".into(),
                flags,
            )
            .unwrap();
        assert!(inner.jobs[&root].life == Life::Inflight);
        inner.on_job_prog(
            "fiction-executor",
            root,
            Phase::Done,
            "已交给 AIDE。\nRUMI_LOOP {\"kind\":\"task\",\"decision\":\"continue\",\"task\":\"等待结果返回\",\"aide_wait\":{\"session_id\":\"fictional-session\",\"since\":0,\"timeout_ms\":5000,\"intervals_ms\":[1400]}}".into(),
            None,
        );
        id = inner
            .jobs
            .values()
            .find(|job| job.aide_wait.is_some())
            .expect("explicit AIDE monitoring did not create a continuation")
            .id
            .clone();
        assert!(inner.aide_poll_tasks.contains_key(&id));
        assert!(inner.jobs[&id].life == Life::Queued);
        assert_eq!(inner.task_pool("fiction-owner").queued, 0);
        assert_eq!(inner.queue_order(&id), 0);
        let mut independent = AskFlags::task(None);
        independent.task = true;
        independent.managed = true;
        let other = inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "fiction independent".into(),
                independent,
            )
            .unwrap();
        assert!(inner.jobs[&other].life == Life::Inflight);
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let inner = tokio::time::timeout(Duration::from_millis(250), hub.inner.lock())
        .await
        .expect("AIDE network request blocked the hub");
    assert!(inner.aide_poll_tasks.contains_key(&id));
    drop(inner);
    let persisted = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let inner = hub.inner.lock().await;
            if inner.jobs[&id]
                .aide_wait
                .as_ref()
                .is_some_and(|wait| wait.polls == 1)
            {
                let saved = super::scheduler::load_queue(&data).unwrap();
                let wait = saved[&id].aide_wait.as_ref().unwrap();
                assert_eq!(wait.polls, 1);
                assert_eq!(wait.since, 2);
                break;
            }
            drop(inner);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if persisted.is_err() {
        let inner = hub.inner.lock().await;
        let job = inner.jobs.get(&id);
        panic!(
            "AIDE monitor did not persist its cursor: job={}, poll_task={}",
            job.map_or_else(
                || "missing".into(),
                |job| serde_json::to_string(job).unwrap()
            ),
            inner.aide_poll_tasks.contains_key(&id)
        );
    }
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let inner = hub.inner.lock().await;
            if inner
                .jobs
                .get(&id)
                .is_some_and(|job| job.aide_wait.is_none())
            {
                assert!(inner.jobs[&id].text.contains("fictional result"));
                let task_id = crate::jobs::task::owner(&data, &id).unwrap();
                let task = crate::jobs::task::load(&data, &task_id).unwrap();
                assert!(task.events.iter().any(|event| {
                    event.title == "等待 AIDE fictional-session"
                        && event.summary.contains("轮询 2 次")
                }));
                break;
            }
            drop(inner);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AIDE monitor did not resume the task");
    let timeout_id = {
        let mut inner = hub.inner.lock().await;
        let request = crate::agent::aide_poll::Request::parse(serde_json::json!({
            "session_id":"fictional-session","since":0,"timeout_ms":100,"intervals_ms":[1000]
        }))
        .unwrap();
        let mut wait = crate::agent::aide_poll::HubWait::new(request, serde_json::json!({}));
        wait.started_ms = now_ms().saturating_sub(1000);
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.aide_wait = Some(wait);
        inner
            .assign(
                "fiction-executor",
                Scope::Room,
                "fiction-owner",
                None,
                "fiction timeout".into(),
                flags,
            )
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let inner = hub.inner.lock().await;
            if !inner.jobs.contains_key(&timeout_id) {
                let task_id = crate::jobs::task::owner(&data, &timeout_id).unwrap();
                let task = crate::jobs::task::load(&data, &task_id).unwrap();
                assert_eq!(
                    task.status,
                    crate::jobs::task::TaskStatus::Paused,
                    "result={} events={:?}",
                    task.result,
                    crate::jobs::task::read_log(&data, &task_id)
                );
                assert!(task.result.contains("超"));
                assert!(!inner.jobs.values().any(|job| job.parent == timeout_id));
                break;
            }
            drop(inner);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("AIDE timeout did not stop the task");
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_result_returns_to_rumi_silently_and_can_dispatch_same_worker_again() {
    let data = scratch();
    write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "fiction-host").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut coder = Conn::enter(hub.addr, "fiction-coder", true, false).await;
    until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "fiction-asker").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Task {
            text: "fiction deliver and verify".into(),
            runner: RUMI.into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id: root, .. } =
        until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    result(
        &mut owner,
        &root,
        "delegate\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"fiction-coder\",\"task\":\"implement\"}",
    )
    .await;
    let ServerMsg::Job { job_id: worker, .. } =
        until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    result(
        &mut coder,
        &worker,
        "implemented\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
    )
    .await;
    let ServerMsg::Job {
        job_id: review_id,
        review,
        text,
        ..
    } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(review);
    let event: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(event["source_id"], worker);
    result(
        &mut owner,
        &review_id,
        "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}",
    )
    .await;
    owner
        .send(&ClientMsg::Say {
            text: "fiction review barrier".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Msg { text, .. } if text == "fiction review barrier"),
    )
    .await;
    assert!(!hub.inner.lock().await.jobs.contains_key(&review_id));
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(review_id),
            limit: 1,
        },
    );
    assert_eq!(rows[0].phase, "blocked");
    assert!(
        !saw_job(&mut owner).await,
        "review must wait for manual continue"
    );
    assert!(!saw_job(&mut coder).await);
    asker
        .send(&ClientMsg::Task {
            text: "fiction next request".into(),
            runner: "fiction-coder".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id, asker, .. } =
        until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_ne!(job_id, worker);
    assert_eq!(asker, "fiction-asker");
    hub.shutdown().await;
    drop((owner, coder));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn ordinary_room_ask_fans_out_message_without_job_dispatch() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let msg = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
    assert!(matches!(msg, ServerMsg::Msg { from, text, .. } if from == "alice" && text == "hi"));
    assert!(!saw_job(&mut a).await);
    assert!(!saw_job(&mut b).await);
    hub.shutdown().await;
}

#[tokio::test]
async fn ordinary_dm_ask_reaches_peer_without_job_dispatch() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Dm {
        to: "bob".into(),
        text: "看一下".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let msg = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
    match msg {
        ServerMsg::Msg {
            from, scope, text, ..
        } => {
            assert_eq!(from, "alice");
            assert_eq!(scope, Scope::Dm);
            assert_eq!(text, "看一下");
        }
        _ => unreachable!(),
    }
    assert!(!saw_job(&mut a).await);
    assert!(!saw_job(&mut b).await);
    hub.shutdown().await;
}

#[tokio::test]
async fn ordinary_message_runs_on_hub_without_remote_job_dispatch() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut remote = Conn::enter_device(
        hub.addr,
        "fictional-remote",
        true,
        "fictional-remote",
        ClientKind::Desktop,
    )
    .await;
    let mut asker = Conn::enter_device(
        hub.addr,
        "fictional-person",
        false,
        "fictional-person",
        ClientKind::Desktop,
    )
    .await;
    let _ = until(&mut remote, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let asked = "  fictional payload\nline two with spaces  ";
    asker
        .send(&ClientMsg::Say {
            runner: Some("fictional-remote".into()),
            text: asked.into(),
            ask: true,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut remote).await);
    let _ = timeout(Duration::from_millis(250), asker.recv()).await;
    assert!(crate::jobs::task::list(&data).is_empty());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn explicit_task_still_dispatches_to_remote_runner() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut remote = Conn::enter_device(
        hub.addr,
        "fictional-remote",
        true,
        "fictional-remote",
        ClientKind::Desktop,
    )
    .await;
    let mut asker = Conn::enter_device(
        hub.addr,
        "fictional-person",
        false,
        "fictional-person",
        ClientKind::Desktop,
    )
    .await;
    let _ = until(&mut remote, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Task {
            text: "fictional task".into(),
            runner: "fictional-remote".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id, text, .. } =
        until(&mut remote, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(text, "fictional task");
    result(&mut remote, &job_id, "fictional done").await;
    let _ = until(
        &mut asker,
        |m| matches!(m, ServerMsg::Prog { phase: Phase::Done, text, .. } if text == "fictional done"),
    )
    .await;
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn bad_token_rejected() {
    let hub = start_hub("127.0.0.1", 0, "secret".into(), scratch())
        .await
        .unwrap();
    let sock = TcpStream::connect(hub.addr).await.unwrap();
    let (mut r, mut w) = sock.into_split();
    write_msg(
        &mut w,
        &ClientMsg::Join {
            name: "alice".into(),
            token: "nope".into(),
            agent: false,
            editor: false,
            silent: false,
            device: String::new(),
            client_kind: ClientKind::Unknown,
            session: String::new(),
        },
    )
    .await
    .unwrap();
    let msg: ServerMsg = read_msg(&mut r).await.unwrap();
    assert!(matches!(msg, ServerMsg::Err { message } if message.contains("token")));
    hub.shutdown().await;
}

#[tokio::test]
async fn join_leave_updates_task_pool_online_state_without_presence_notices() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut watch = Conn::join(hub.addr, "watch").await;
    let _ = until(&mut watch, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut watch, |m| matches!(m, ServerMsg::Presence { .. })).await;
    watch.send(&ClientMsg::Tasks).await;
    let _ = until(&mut watch, |m| matches!(m, ServerMsg::Tasks { .. })).await;

    let mut mac =
        Conn::enter_device(hub.addr, "worker", true, "MacBook", ClientKind::Desktop).await;
    let _ = until(&mut mac, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut saw_notice = false;
    loop {
        match watch.recv().await {
            ServerMsg::Sys { text, .. } if text.contains("进入") || text.contains("离开") => {
                saw_notice = true;
            }
            ServerMsg::Tasks {
                pool: Some(pool), ..
            } if pool.devices.iter().any(|d| d.name == "MacBook" && d.online) => break,
            _ => {}
        }
    }
    assert!(!saw_notice, "presence should not emit room system notices");

    drop(mac);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut saw_leave_notice = false;
    loop {
        match watch.recv().await {
            ServerMsg::Sys { text, .. } if text.contains("进入") || text.contains("离开") => {
                saw_leave_notice = true;
            }
            ServerMsg::Tasks {
                pool: Some(pool), ..
            } if !pool.devices.iter().any(|d| d.name == "MacBook" && d.online) => break,
            _ => {}
        }
    }
    assert!(
        !saw_leave_notice,
        "disconnect should not emit room system notices"
    );
    hub.shutdown().await;
}

#[tokio::test]
async fn same_person_two_devices_and_stable_reconnect() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut mac = Conn::enter_device(hub.addr, "ada", true, "MacBook", ClientKind::Desktop).await;
    let ok = mac.recv().await;
    let ServerMsg::Ok { name, devices, .. } = ok else {
        panic!("{ok:?}");
    };
    assert_eq!(name, "ada");
    assert!(devices
        .iter()
        .any(|d| { d.name == "ada" && d.device == "MacBook" && d.kind == ClientKind::Desktop }));

    let mut phone = Conn::enter_device(hub.addr, "ada", false, "Pixel", ClientKind::Phone).await;
    let ok = phone.recv().await;
    let ServerMsg::Ok {
        name,
        peers,
        devices,
        ..
    } = ok
    else {
        panic!("{ok:?}");
    };
    assert_eq!(name, "ada");
    assert_eq!(peers, vec!["ada".to_string()]);
    assert!(devices.iter().any(|d| d.device == "MacBook"));
    assert!(devices
        .iter()
        .any(|d| d.device == "Pixel" && d.kind == ClientKind::Phone));

    phone
        .send(&ClientMsg::Say {
            text: "from the phone".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    let said = until(&mut mac, |m| matches!(m, ServerMsg::Msg { .. })).await;
    assert!(matches!(
        said,
        ServerMsg::Msg { from, text, .. } if from == "ada" && text == "from the phone"
    ));

    let sock = TcpStream::connect(hub.addr).await.unwrap();
    let (mut r, mut w) = sock.into_split();
    write_msg(
        &mut w,
        &ClientMsg::Join {
            name: "ada".into(),
            token: String::new(),
            agent: false,
            editor: false,
            silent: false,
            device: String::new(),
            client_kind: ClientKind::Unknown,
            session: String::new(),
        },
    )
    .await
    .unwrap();
    let denied: ServerMsg = read_msg(&mut r).await.unwrap();
    assert!(matches!(denied, ServerMsg::Err { message } if message.contains("占用")));
    drop(w);

    let mut again = Conn::enter_device(hub.addr, "ada", true, "MacBook", ClientKind::Desktop).await;
    let ok = again.recv().await;
    assert!(matches!(ok, ServerMsg::Ok { name, .. } if name == "ada"));

    let mut peek = Conn::join(hub.addr, "peek").await;
    let seen = peek.recv().await;
    let ServerMsg::Ok {
        room,
        peers,
        devices,
        ..
    } = seen
    else {
        panic!("{seen:?}");
    };
    assert_eq!(peers, vec!["ada".to_string(), "peek".to_string()]);
    assert_eq!(devices.iter().filter(|d| d.device == "MacBook").count(), 1);
    assert!(
        !room
            .iter()
            .any(|h| matches!(h, Hist::Sys { text, .. } if text.contains("进入") || text.contains("离开"))),
        "presence changes should not become room system messages: {room:?}"
    );

    let mut ghost = Conn::ghost(hub.addr).await;
    let _ = ghost.recv().await;
    ghost
        .send(&ClientMsg::Assign {
            text: "keep the name".into(),
            runner: Some("ada".into()),
            from: Some("Grok Bot".into()),
            priority: None,
            resources: Vec::new(),
            depends_on: Vec::new(),
            to: None,
            loop_on: None,
        })
        .await;
    let job = until(&mut again, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(
        job,
        ServerMsg::Job { text, .. } if text == "keep the name"
    ));
    hub.shutdown().await;
}

#[tokio::test]
async fn progress_updates_live_task_and_only_result_reaches_history() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::enter(hub.addr, "alice", true, false).await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Task {
        text: "hi".into(),
        runner: "alice".into(),
        to: None,
        priority: 0,
        resources: Vec::new(),
        depends_on: Vec::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    let opening = until(&mut b, |m| {
        matches!(m, ServerMsg::Prog { phase: Phase::Thinking, text, .. }
            if text.contains("准备处理 hi"))
    })
    .await;
    assert!(matches!(opening, ServerMsg::Prog { .. }));
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Thinking,
        text: "正在读文件中".into(),
        gateway_diag: None,
    })
    .await;
    let thinking = until(&mut b, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Thinking,
                ..
            }
        )
    })
    .await;
    assert!(matches!(thinking, ServerMsg::Prog { text, .. } if text == "正在读文件中"));
    let mut acc = crate::agent::llm::Acc::default();
    let mut events = Vec::new();
    for line in [
        r#"{"type":"assistant.message","data":{"content":"已定位输入框问题，保留现有协议"}}"#,
        r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
    ] {
        crate::agent::llm::feed(&mut acc, line, &mut events);
    }
    for event in events {
        if let crate::agent::llm::Ev::Milestone(text) = event {
            a.send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Note,
                text,
                gateway_diag: None,
            })
            .await;
        }
    }
    let milestone = until(&mut b, |m| {
        matches!(m, ServerMsg::Prog { phase: Phase::Note, text, .. }
            if text == "已定位输入框问题，保留现有协议")
    })
    .await;
    assert!(matches!(milestone, ServerMsg::Prog { .. }));
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Pulse,
        text: "5 分钟 · 仍在进行".into(),
        gateway_diag: None,
    })
    .await;
    let stray = timeout(Duration::from_millis(200), b.recv()).await;
    assert!(stray.is_err(), "pulse must not fan out: {stray:?}");
    let final_text = format!("改好了\n验证通过\n{}", "完整验收结果".repeat(100));
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: final_text.clone(),
        gateway_diag: None,
    })
    .await;
    let done = until(&mut b, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == final_text));
    let mut c = Conn::join(hub.addr, "cara").await;
    let ok = until(&mut c, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, .. } = ok else {
        unreachable!()
    };
    assert!(room.iter().all(|h| match h {
        Hist::Prog { phase, text, .. } => {
            !matches!(phase, Phase::Note | Phase::Pulse) && text != "先看输入框"
        }
        Hist::Msg { text, .. } | Hist::Sys { text, .. } | Hist::TaskMerged { text, .. } =>
            text != "先看输入框",
    }));
    assert!(room
        .iter()
        .any(|h| matches!(h, Hist::Prog { phase: Phase::Done, text, .. } if text == &final_text)));
    for expected in [
        "从 alice 收到：开始处理：hi",
        "从 alice 收到：已定位输入框问题，保留现有协议",
    ] {
        assert!(!room
            .iter()
            .any(|h| matches!(h, Hist::Sys { text, .. } if text == expected)));
    }
    hub.shutdown().await;
}

async fn saw_job(conn: &mut Conn) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        match timeout(left, conn.recv()).await {
            Ok(ServerMsg::Job { .. }) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

#[tokio::test]
async fn hist_survives_restart() {
    let dir = scratch();
    {
        let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
            .await
            .unwrap();
        let mut a = Conn::join(hub.addr, "alice").await;
        let mut b = Conn::join(hub.addr, "bob").await;
        let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
        a.send(&ClientMsg::Say {
            runner: None,
            text: "记住".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        let _ = until(
            &mut b,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "记住"),
        )
        .await;
        a.send(&ClientMsg::Dm {
            to: "bob".into(),
            text: "悄悄".into(),
            ask: false,
            id: String::new(),
        })
        .await;
        let _ = until(
            &mut b,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "悄悄"),
        )
        .await;
        hub.shutdown().await;
    }
    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut b = Conn::join(hub.addr, "bob").await;
    let ok = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, dm, .. } = ok else {
        unreachable!()
    };
    assert!(room
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text == "记住")));
    assert!(dm
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text == "悄悄")));
    hub.shutdown().await;
}

#[tokio::test]
async fn task_runner_disconnect_pauses_task_and_resume_continues() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "long job".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id: first, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    drop(worker);
    // 线上仍推「断线取消」给旧客户端；落盘为 paused，不是 error。
    until(
        &mut alice,
        |m| matches!(m, ServerMsg::Prog { job_id, phase: Phase::Error, text, .. } if job_id == &first && text == "断线取消"),
    )
    .await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|t| t.job_id == first && t.status == "paused" && t.result.starts_with(crate::jobs::task::DISCONNECT_NOTE) && t.result.contains("断线设备：") && t.result.contains("时间戳：")))
    })
    .await;
    let rec = crate::jobs::task::load(&data, &first).unwrap();
    assert_eq!(rec.status, crate::jobs::task::TaskStatus::Paused);
    let pause_note = crate::jobs::task::read_log(&data, &first)
        .iter()
        .find(|line| line["event"] == "phase:paused")
        .and_then(|line| line["note"].as_str())
        .unwrap_or_default()
        .to_string();
    assert!(pause_note.contains("断线设备："));
    assert!(pause_note.contains("时间戳："));
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(first.clone()),
            limit: 1,
        },
    );
    assert!(
        rows.iter()
            .all(|r| r.phase != "error" && r.result != "断线取消"),
        "{rows:?}"
    );
    // 执行者回来后可续跑，新 job 挂在原链上，不另起一条任务。
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Presence { agents, .. } if agents.iter().any(|agent| agent == "worker"))).await;
    alice
        .send(&ClientMsg::TaskControl {
            id: first.clone(),
            action: rumi_core::protocol::TaskAction::Resume,
            from: None,
        })
        .await;
    let ServerMsg::Job { job_id: second, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_ne!(second, first);
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.len() == 1 && tasks[0].id == first && tasks[0].job_id == second)
    })
    .await;
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}
