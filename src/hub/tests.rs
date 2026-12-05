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

    async fn enter_seat(
        addr: SocketAddr,
        name: &str,
        agent: bool,
        device: &str,
        session: &str,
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
                client_kind: ClientKind::Desktop,
                session: session.into(),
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

#[cfg(unix)]
#[tokio::test]
async fn missing_rumi_agent_is_restored_and_routes_to_editor() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let target = data.join("agents/rumi.md");
    assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
    let mut editor = Conn::edit(hub.addr, "fiction-editor").await;
    let _ = until(&mut editor, |m| matches!(m, ServerMsg::Ok { .. })).await;
    std::fs::remove_file(&target).unwrap();
    editor
        .send(&ClientMsg::Task {
            text: "fiction task".into(),
            runner: RUMI.into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let job = until(&mut editor, |m| {
        matches!(m, ServerMsg::Job { .. } | ServerMsg::Err { .. })
    })
    .await;
    assert!(
        matches!(&job, ServerMsg::Job { rumi: true, duty, .. }
        if duty == crate::agent::DEFAULT_AGENT.trim()),
        "{job:?}"
    );
    assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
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
async fn aide_async_get_runs_without_blocking_runtime() {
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
                "hub::tests::aide_async_get_child",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", &home)
            .env("RUMI_TEST_AIDE_GET", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("AIDE get child timed out")
    .unwrap();
    server.abort();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
#[ignore = "isolated child of the AIDE get mock"]
async fn aide_async_get_child() {
    assert_eq!(std::env::var("RUMI_TEST_AIDE_GET").unwrap(), "1");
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
    assert!(crate::dispatch_log::task::list(&data).is_empty());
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

/// 任务线追问要真投到承载该 job 的那条连接，并在任务线留下投递痕迹。
#[tokio::test]
async fn task_followup_reaches_the_running_worker() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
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
    let ServerMsg::Job { job_id, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    alice
        .send(&ClientMsg::TaskEvent {
            job_id: job_id.clone(),
            action: crate::task_ops::CONTINUE_ACTION.into(),
            target: String::new(),
            result: "mid-run question".into(),
        })
        .await;
    let ServerMsg::Followup {
        job_id: delivered_to,
        text,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Followup { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(delivered_to, job_id);
    assert_eq!(text, "mid-run question");
    // 回执只在真投到位时才说「下一次模型调用前插入」。
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Sys { text, .. } if text.contains("下一次模型调用前插入")),
    )
    .await;
    let route = crate::dispatch_log::task::read_log(&data, &job_id)
        .into_iter()
        .find(|line| line["event"] == "followup_route")
        .expect("任务线要留 followup_route 定位日志");
    let note = route["note"].as_str().unwrap_or_default();
    assert!(note.contains("host=worker"), "{note}");
    assert!(note.contains("delivered=true"), "{note}");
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
async fn extra_device_join_sees_person_dm_history_even_if_old_seat_key_exists() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        inner.dms.insert(
            pair("/ada/mac/s1", "bob"),
            std::collections::VecDeque::from([Hist::Msg {
                id: "m1".into(),
                scope: Scope::Dm,
                from: "ada".into(),
                to: Some("bob".into()),
                text: "legacy dm".into(),
                ts: now_ms(),
                tag: String::new(),
                task_id: String::new(),
            }]),
        );
    }
    let mut phone = Conn::enter_device(hub.addr, "ada", false, "Pixel", ClientKind::Phone).await;
    let ok = phone.recv().await;
    let ServerMsg::Ok { dm, .. } = ok else {
        panic!("{ok:?}");
    };
    assert!(dm
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text == "legacy dm")));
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
        matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|t| t.job_id == first && t.status == "paused" && t.result.starts_with(crate::dispatch_log::task::DISCONNECT_NOTE) && t.result.contains("断线设备：") && t.result.contains("时间戳：")))
    })
    .await;
    let rec = crate::dispatch_log::task::load(&data, &first).unwrap();
    assert_eq!(rec.status, crate::dispatch_log::task::TaskStatus::Paused);
    let pause_note = crate::dispatch_log::task::read_log(&data, &first)
        .iter()
        .find(|line| line["event"] == "phase:paused")
        .and_then(|line| line["note"].as_str())
        .unwrap_or_default()
        .to_string();
    assert!(pause_note.contains("断线设备："));
    assert!(pause_note.contains("时间戳："));
    let rows = crate::dispatch_log::query(
        &data,
        &crate::dispatch_log::JobQuery {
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
            text: None,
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

/// 客户端跳过 cron 卡时回的终态：卡落 paused，不记 error，下一轮 cron 自己再来。
#[tokio::test]
async fn skipped_cron_job_pauses_card_instead_of_error() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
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
    let ServerMsg::Job { job_id, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let text = format!("{}（队列等待 30s）", rumi_core::protocol::QUEUE_SKIPPED);
    worker
        .send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Error,
            text: text.clone(),
            gateway_diag: None,
        })
        .await;
    until(&mut alice, |m| {
        matches!(m, ServerMsg::Prog { job_id: id, phase: Phase::Error, text: t, .. }
            if id == &job_id && t == &text)
    })
    .await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
            if tasks.iter().any(|t| t.id == job_id && t.status == "paused"))
    })
    .await;
    let rec = crate::dispatch_log::task::load(&data, &job_id).unwrap();
    assert_eq!(rec.status, crate::dispatch_log::task::TaskStatus::Paused);
    let rows = crate::dispatch_log::query(
        &data,
        &crate::dispatch_log::JobQuery {
            id: Some(job_id.clone()),
            limit: 1,
        },
    );
    assert!(
        rows.iter().all(|r| r.phase != "error"),
        "跳过不该记 error：{rows:?}"
    );
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn room_message_with_alidocs_link_does_not_block_for_missing_mcp() {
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
    let mut alice = Conn::enter_device(
        hub.addr,
        "alice",
        false,
        "fictional-person",
        ClientKind::Desktop,
    )
    .await;
    let _ = until(&mut remote, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let _ = until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;

    let link = "https://alidocs.dingtalk.com/i/nodes/oP0MALyR8k7ADeBwtMjMlLoN83bzYmDO?cid=1";
    alice
        .send(&ClientMsg::Say {
            id: "say-alidocs-1".into(),
            text: format!("同步进展到 {link}"),
            ask: true,
            runner: None,
        })
        .await;
    let msg = until(&mut remote, |msg| matches!(msg, ServerMsg::Msg { .. })).await;
    assert!(
        matches!(msg, ServerMsg::Msg { ref text, .. } if text.contains(link)),
        "expected room message with link, got {msg:?}"
    );

    alice
        .send(&ClientMsg::Task {
            text: format!("记录链接 {link}"),
            runner: "fictional-remote".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { text, .. } =
        until(&mut remote, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(
        text.contains(link),
        "task job text should preserve url: {text}"
    );
    assert!(
        !text.contains("执行提示：检测到 alidocs.dingtalk.com"),
        "task should not inject mcp hint when device lacks capability: {text}"
    );

    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

/// SSH 接入复现：同一台机器上已有 TUI（name+device 相同、session 不同），
/// 第二个会话必须仍能拿到 Tasks / Crons，否则远程接入会看到空任务页与空定时页。
#[tokio::test]
async fn extra_seat_same_device_receives_tasks_and_crons() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut local = Conn::enter_seat(hub.addr, "mac", true, "Mac-Studio", "tui-16004-1").await;
    let first = local.recv().await;
    assert!(
        matches!(first, ServerMsg::Ok { ref name, .. } if name == "mac"),
        "{first:?}"
    );
    local.send(&ClientMsg::Tasks).await;
    let _ = until(&mut local, |m| matches!(m, ServerMsg::Tasks { .. })).await;

    let mut ssh = Conn::enter_seat(hub.addr, "mac", true, "Mac-Studio", "tui-70001-2").await;
    let hello = ssh.recv().await;
    let ServerMsg::Ok { ref name, .. } = hello else {
        panic!("extra seat refused: {hello:?}");
    };
    assert_eq!(name, "mac", "extra seat is greeted under the person name");

    ssh.send(&ClientMsg::Tasks).await;
    let tasks = until(&mut ssh, |m| matches!(m, ServerMsg::Tasks { .. })).await;
    assert!(matches!(tasks, ServerMsg::Tasks { .. }));

    ssh.send(&ClientMsg::Crons).await;
    let crons = until(&mut ssh, |m| matches!(m, ServerMsg::Crons { .. })).await;
    assert!(matches!(crons, ServerMsg::Crons { .. }));

    hub.shutdown().await;
    let _ = std::fs::remove_dir_all(data);
}

/// 派发落历史时写 `tag`／`task_id`：TUI 靠它把这一行默认收成一条系统提示。
#[tokio::test]
async fn dispatch_notice_carries_machine_tag() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut alice = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ada = Conn::enter(hub.addr, "ada", true, false).await;
    let _ = until(&mut ada, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Assign {
            text: "改文案".into(),
            runner: Some("ada".into()),
            from: Some("alice".into()),
            priority: None,
            resources: Vec::new(),
            depends_on: Vec::new(),
            to: None,
        })
        .await;
    let job = until(&mut ada, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    let mut cara = Conn::join(hub.addr, "cara").await;
    let ok = until(&mut cara, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, .. } = ok else {
        unreachable!()
    };
    let notice = room
        .iter()
        .find(|h| matches!(h, Hist::Sys { text, .. } if text.starts_with("从 alice 收到：")))
        .unwrap_or_else(|| panic!("房间历史里没有派发提示：{room:?}"));
    assert_eq!(notice.tag(), rumi_core::protocol::TAG_DISPATCH);
    assert_eq!(notice.task_id(), job_id);
    hub.shutdown().await;
}

/// 形成卡的人类发言：真建出卡之后才把原消息回写成 `assign` + 卡号，
/// 并向相关席位重投同一条 id；没建卡时不写任何标记（旧行为会把 job 号当卡号写进去）。
#[tokio::test]
async fn assign_tag_waits_for_real_card() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut alice = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ada = Conn::enter(hub.addr, "ada", true, false).await;
    let _ = until(&mut ada, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Say {
            text: "改文案".into(),
            ask: true,
            runner: Some("ada".into()),
            id: String::new(),
        })
        .await;
    // job_id 从席位收到的 `Prog` 帧取：该帧本就带 job_id，且 job 建出即发。
    // 不轮询内存 `jobs`——本机没有 `llm` 时本地对话几十毫秒就以 error 收口，
    // 内存里那行 job 只是瞬态窗口，轮询它等于赌调度时机。
    let opening = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Prog { phase: Phase::Thinking, .. }),
    )
    .await;
    let ServerMsg::Prog { job_id, .. } = opening else {
        unreachable!()
    };
    // 这一步只有执行链、没有卡：发言不带标记，也没有假卡号。
    let (card_id, msg_id) = {
        let mut inner = hub.inner.lock().await;
        let row = crate::dispatch_log::query(
            &inner.data,
            &crate::dispatch_log::JobQuery {
                id: Some(job_id.clone()),
                limit: 0,
            },
        )
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("派发记录里没有这条执行链：{job_id}"));
        assert_eq!(row.from, "alice", "执行链该是 alice 发起的");
        assert_ne!(row.phase, "planned", "该是真派发，不是计划占位");
        assert!(
            crate::dispatch_log::task::owner(&inner.data, &job_id).is_none(),
            "这一步还不该有卡"
        );
        let (msg_id, tag) = inner
            .room
            .iter()
            .find_map(|h| match h {
                Hist::Msg { id, from, tag, .. } if from == "alice" => {
                    Some((id.clone(), tag.clone()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("房间历史里没有 alice 的发言：{:?}", inner.room));
        assert_eq!(tag, "", "没建卡就不该给标记");
        // 执行链在本机没有 `llm` 时已经 error 收口，而回写标记只认内存里的 job：
        // 按这条链的真事实把它放回内存，再验「建出真卡后回写」。
        inner
            .jobs
            .insert(job_id.clone(), live_chat_job(&job_id, &msg_id));
        // 真建出卡之后：回写 `assign` + 卡号，并向相关席位重投同一条 id。
        let card = crate::dispatch_log::task::on_job(
            &inner.data,
            &crate::dispatch_log::task::JobEvent {
                id: &job_id,
                from: "alice",
                runner: "ada",
                phase: "queued",
                text: "改文案",
                kind: "task",
                scope: "room",
                submission_id: &msg_id,
                ts: 1,
                ..Default::default()
            },
        )
        .expect("应该建出卡");
        inner.tag_assign_for_job(&job_id);
        (card.id, msg_id)
    };
    let retag = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Msg { tag, .. } if tag == rumi_core::protocol::TAG_ASSIGN),
    )
    .await;
    let ServerMsg::Msg {
        id, tag, task_id, ..
    } = retag
    else {
        unreachable!()
    };
    assert_eq!(id, msg_id, "重投保留原消息 id");
    assert_eq!(tag, rumi_core::protocol::TAG_ASSIGN);
    assert_eq!(task_id, card_id, "挂的是卡号，不是 job 号");
    // 落库那条也带上了标记：重连照样折叠。
    let mut dora = Conn::join(hub.addr, "dora").await;
    let ok = until(&mut dora, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, .. } = ok else {
        unreachable!()
    };
    let original = room
        .iter()
        .find(|h| matches!(h, Hist::Msg { id: key, .. } if key == &msg_id))
        .unwrap_or_else(|| panic!("房间历史里没有这条发言：{room:?}"));
    assert_eq!(original.tag(), rumi_core::protocol::TAG_ASSIGN);
    assert_eq!(original.task_id(), card_id, "落库那条也带卡号");
    hub.shutdown().await;
}

/// 本机没有 `llm` 时本地对话几十毫秒就 error 收口，内存里那行 job 撑不到断言处；
/// 而回写标记只认内存里还在的 job。按真派发拿到的事实（id／发言 id／人）把它放回内存。
fn live_chat_job(job_id: &str, submission_id: &str) -> Job {
    serde_json::from_value(serde_json::json!({
        "id": job_id,
        "scope": "room",
        "asker": "alice",
        "runner": "ada",
        "host": "",
        "execution_device": "",
        "to": null,
        "text": "改文案",
        "goal": "",
        "images": [],
        "answer": "",
        "status": "",
        "life": "Queued",
        "seq": 1,
        "edit": false,
        "rumi": false,
        "watch": null,
        "relay_path": [],
        "parent": "",
        "task": false,
        "review_of": "",
        "chat": true,
        "isolated_stop": false,
        "managed": false,
        "submission_id": submission_id,
        "foreground": false,
        "priority": 0,
        "resources": [],
        "depends_on": [],
        "held": false
    }))
    .unwrap()
}

/// 落历史按来源定 tag：已配置的 bot 说的话算 bot 间通知，人说的话留空。
/// 判据是 bot 名册，不是 agent 席位：TUI 也是 agent 席位连上来的。
#[tokio::test]
async fn bot_speech_is_tagged_bot_and_human_speech_is_not() {
    let dir = scratch();
    let bot_dir = dir.join("log").join("bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    std::fs::write(bot_dir.join("bots.json"), r#"[{"bot":"ada"}]"#).unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut alice = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ada = Conn::enter(hub.addr, "ada", true, false).await;
    let _ = until(&mut ada, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Say {
            text: "人说的话".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    ada.send(&ClientMsg::Say {
        text: "bot 间通知".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    // TUI 自己也是以 agent 席位连上来的：不是注册 bot，发言就不能折成通知。
    let mut dora = Conn::enter(hub.addr, "dora", true, false).await;
    let _ = until(&mut dora, |m| matches!(m, ServerMsg::Ok { .. })).await;
    dora.send(&ClientMsg::Say {
        text: "人用 TUI 说的话".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    let mut cara = Conn::join(hub.addr, "cara").await;
    let ok = until(&mut cara, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, .. } = ok else {
        unreachable!()
    };
    let tag_of = |who: &str| {
        room.iter()
            .find(|h| matches!(h, Hist::Msg { from, .. } if from == who))
            .map(|h| h.tag().to_string())
            .unwrap_or_else(|| panic!("房间历史里没有 {who} 的话：{room:?}"))
    };
    assert_eq!(tag_of("ada"), rumi_core::protocol::TAG_BOT);
    assert_eq!(tag_of("alice"), "", "人类发言不带标记");
    assert_eq!(tag_of("dora"), "", "agent 席位不等于 bot：人的话不折成通知");
    hub.shutdown().await;
}
