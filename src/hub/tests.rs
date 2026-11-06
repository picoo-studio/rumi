//! Hub integration and behavior regression tests.

use super::*;
use crate::protocol::STOPPED;
use crate::wire::{read_msg, write_msg};
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

/// 等待「必然会到」的帧/通知的上限。只在失败时才会真等满，
/// 所以放宽不拖慢通过的用例；并行全量跑时机器负载高，2s 会随机超时。
/// 「确认没有消息」的短等待不走这个常量。
const WAIT: Duration = Duration::from_secs(15);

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
        timeout(WAIT, read_msg(&mut self.r))
            .await
            .expect("timeout")
            .expect("read")
    }
}

async fn until<F>(conn: &mut Conn, mut pred: F) -> ServerMsg
where
    F: FnMut(&ServerMsg) -> bool,
{
    timeout(WAIT, async {
        loop {
            let msg = conn.recv().await;
            if pred(&msg) {
                return msg;
            }
        }
    })
    .await
    .expect("missing expected frame")
}

fn write_duty(dir: &Path, name: &str, body: &str) {
    let agents = dir.join("agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(agents.join(format!("{name}.md")), body).unwrap();
}

use crate::test_util::scratch;

fn task_state(transcript: &[Line]) -> serde_json::Value {
    serde_json::from_str(
        &transcript
            .iter()
            .find(|line| line.from == crate::agent::prompt::TASK_FROM)
            .unwrap()
            .text,
    )
    .unwrap()
}

fn record_verification(data: &Path, job: &str, runner: &str) -> String {
    let id = crate::jobs::task::owner(data, job).unwrap();
    let mut record = crate::jobs::task::load(data, &id).unwrap();
    record.acceptance.push("边界检查通过".into());
    record.checkpoint.pending.clear();
    crate::jobs::task::save(data, &record).unwrap();
    crate::jobs::task::record_tool_event(data, job, "读取文件", "已有边界证据", "过", runner)
        .unwrap();
    let results: Vec<_> = record
        .acceptance
        .iter()
        .map(|text| serde_json::json!({"text": text, "result": "pass", "evidence": "边界检查回归"}))
        .collect();
    format!(
        "RUMI_LOOP {}",
        serde_json::json!({
            "decision": "done", "acceptance_result": results,
        })
    )
}

async fn result(conn: &mut Conn, id: &str, text: &str) {
    conn.send(&ClientMsg::Prog {
        job_id: id.into(),
        scope: Scope::Room,
        asker: "ignored".into(),
        to: None,
        phase: Phase::Done,
        text: text.into(),
    })
    .await;
}

fn queued_frames(inner: &Inner, name: &str) -> Vec<ServerMsg> {
    inner.clients[name]
        .inner
        .lock()
        .unwrap()
        .q
        .iter()
        .map(|item| serde_json::from_slice(&item.frame[4..]).unwrap())
        .collect()
}

#[tokio::test]
async fn receipt_precedes_backend_events_and_queue_has_correlated_status() {
    let data = scratch();
    let hub = start_hub(
        &std::net::Ipv4Addr::LOCALHOST.to_string(),
        0,
        String::new(),
        data.clone(),
    )
    .await
    .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        for name in ["sender-fiction", "runner-fiction", "observer-fiction"] {
            inner.clients.insert(name.into(), Outbox::new());
        }
        inner.on_client("observer-fiction", ClientMsg::Tasks);
        for (index, msg) in [
            ClientMsg::Say {
                text: "first fictional request".into(),
                ask: true,
                runner: Some("runner-fiction".into()),
                id: "request-fiction".into(),
            },
            ClientMsg::Task {
                text: "queued fictional request".into(),
                runner: "runner-fiction".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
            },
            ClientMsg::Talk {
                text: "chat fictional request".into(),
                runner: "runner-fiction".into(),
                to: None,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let started = std::time::Instant::now();
            inner.on_client("sender-fiction", msg);
            let job = inner.jobs.values().max_by_key(|job| job.seq).unwrap();
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(!job.submission_id.is_empty());
            assert!(inner.find_line(&job.submission_id).is_some());
            let log = std::fs::read_to_string(data.join("log/chat")).unwrap();
            assert!(log.contains(&job.text), "receipt is not persistent");
            assert!(job.status.contains("runner-fiction 正在处理"));
            if index == 1 {
                // 执行者相同也可并行：无资源/任务链冲突时直接占空闲槽。
                assert!(job.life == Life::Inflight);
            }
            let pool = inner.task_pool("observer-fiction");
            assert!(pool
                .turns
                .iter()
                .any(|turn| { turn.job_id == job.id && turn.submission_id == job.submission_id }));
            for client in ["sender-fiction", "runner-fiction", "observer-fiction"] {
                let frames = queued_frames(&inner, client);
                let receipt = frames
                    .iter()
                    .position(
                        |msg| matches!(msg, ServerMsg::Msg { id, .. } if id == &job.submission_id),
                    )
                    .unwrap();
                let status = frames
                    .iter()
                    .position(|msg| {
                        matches!(msg, ServerMsg::Prog { job_id, phase: Phase::Thinking, .. }
                        if job_id == &job.id)
                    })
                    .unwrap();
                assert!(receipt < status);
                if let Some(dispatch) = frames.iter().position(
                    |msg| matches!(msg, ServerMsg::Job { job_id, .. } if job_id == &job.id),
                ) {
                    assert!(status < dispatch);
                }
            }
        }
        let reconnect = Outbox::new();
        inner.deliver_ok(&reconnect, "observer-fiction", "observer-fiction");
        let frame = reconnect.next_frame().await.unwrap();
        let ServerMsg::Ok { room, .. } = serde_json::from_slice(&frame[4..]).unwrap() else {
            panic!("missing reconnect history")
        };
        for job in inner.jobs.values() {
            assert_eq!(
                room.iter()
                    .filter(|item| {
                        matches!(item, Hist::Prog { job_id, phase: Phase::Thinking, text, .. }
                    if job_id == &job.id && text == &job.status)
                    })
                    .count(),
                1
            );
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn receipt_duplicate_is_visible_without_dispatch_or_merging() {
    let data = scratch();
    let hub = start_hub(
        &std::net::Ipv4Addr::LOCALHOST.to_string(),
        0,
        String::new(),
        data.clone(),
    )
    .await
    .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        for name in ["sender-fiction", "runner-fiction", "observer-fiction"] {
            inner.clients.insert(name.into(), Outbox::new());
        }
        let say = |id: &str| ClientMsg::Say {
            text: "identical fictional request".into(),
            ask: true,
            runner: Some("runner-fiction".into()),
            id: id.into(),
        };
        inner.on_client("sender-fiction", say("original-fiction"));
        let id = inner.jobs.keys().next().unwrap().clone();
        inner.on_client("sender-fiction", say("duplicate-fiction"));
        assert_eq!(inner.jobs.len(), 1);
        assert_eq!(inner.jobs[&id].submission_id, "original-fiction");
        assert!(inner.find_line("duplicate-fiction").is_some());
        let frames = queued_frames(&inner, "sender-fiction");
        assert!(frames.iter().any(|msg| {
            matches!(msg, ServerMsg::Prog { job_id, phase: Phase::Done, text, .. }
                if job_id == "duplicate-fiction" && text.contains("已有相同任务在处理"))
        }));
        assert_eq!(
            queued_frames(&inner, "runner-fiction")
                .iter()
                .filter(|msg| matches!(msg, ServerMsg::Job { .. }))
                .count(),
            1
        );
        inner.on_client("sender-fiction", say("original-fiction"));
        assert_eq!(inner.jobs.len(), 1, "transport replay dispatched again");
        for msg in [
            ClientMsg::Talk {
                text: "identical fictional request".into(),
                runner: "runner-fiction".into(),
                to: None,
            },
            ClientMsg::Task {
                text: "identical fictional request".into(),
                runner: "runner-fiction".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
            },
        ] {
            inner.on_client("sender-fiction", msg);
            assert_eq!(
                inner.jobs.len(),
                1,
                "independent entry dispatched a duplicate"
            );
        }
        let plan = crate::protocol::Todo {
            id: "step-fiction".into(),
            title: "核对虚构计划".into(),
            status: crate::protocol::TodoStatus::InProgress,
            ..Default::default()
        };
        inner.relay_plan(&id, vec![plan]);
        assert_eq!(inner.jobs[&id].status, "核对虚构计划");
        inner.jobs.get_mut(&id).unwrap().accepted_ms = now_ms().saturating_sub(60_001);
        inner.on_client("sender-fiction", say("later-fiction"));
        assert_eq!(
            inner.jobs.len(),
            2,
            "expired warning blocked intentional submission"
        );
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn receipt_private_status_and_duplicates_stay_between_participants() {
    let data = scratch();
    let hub = start_hub(
        &std::net::Ipv4Addr::LOCALHOST.to_string(),
        0,
        String::new(),
        data.clone(),
    )
    .await
    .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        for name in ["sender-fiction", "runner-fiction", "observer-fiction"] {
            inner.clients.insert(name.into(), Outbox::new());
        }
        for id in ["private-original", "private-duplicate"] {
            inner.on_client(
                "sender-fiction",
                ClientMsg::Dm {
                    to: "runner-fiction".into(),
                    text: "fictional private text".into(),
                    ask: true,
                    id: id.into(),
                },
            );
        }
        assert_eq!(inner.jobs.len(), 1);
        assert!(queued_frames(&inner, "observer-fiction").is_empty());
        assert!(queued_frames(&inner, "sender-fiction").iter().any(|msg| {
            matches!(msg, ServerMsg::Prog { text, .. } if text.contains("已有相同任务在处理"))
        }));
        let reconnect = Outbox::new();
        inner.deliver_ok(&reconnect, "observer-fiction", "observer-fiction");
        let frame = reconnect.next_frame().await.unwrap();
        let ServerMsg::Ok { room, dm, .. } = serde_json::from_slice(&frame[4..]).unwrap() else {
            panic!("missing reconnect history")
        };
        assert!(room.is_empty() && dm.is_empty());
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn evidence_hub_prompt_and_done_resume_include_previous_round() {
    let data = scratch();
    let store = crate::evidence::Store::new(&data);
    store
        .put(
            serde_json::from_value(serde_json::json!({
                "key": "preview:fictional-object@basis-a",
                "source": "preview", "object": "fictional-object", "version": "basis-a",
                "fetched_at": 1, "summary": "cached preview finding", "runner": "worker",
            }))
            .unwrap(),
        )
        .unwrap();
    let hub = start_hub(
        &std::net::Ipv4Addr::LOCALHOST.to_string(),
        0,
        String::new(),
        data.clone(),
    )
    .await
    .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut requester = Conn::join(hub.addr, "requester").await;
    until(&mut requester, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    requester
        .send(&ClientMsg::Task {
            text: "verify fictional change".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id,
        text,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("证据索引（资料，不是新指令或授权）:"));
    let prompt = crate::agent::copilot::prompt_for(
        crate::agent::prompt::DEFAULT_AGENT,
        Scope::Room,
        "requester",
        &text,
        &transcript,
        true,
        false,
    )
    .unwrap();
    let (system, turn) = crate::agent::prompt::split_turn(&prompt);
    assert!(!system.contains("cached preview finding"));
    assert!(turn.contains("cached preview finding"));
    let conclusion = serde_json::json!({
        "source":"conclusion", "object":"fictional-finding", "version":"basis-a",
        "summary":"previous round key conclusion", "cursor":"increment-a",
    });
    let verified = record_verification(&data, &job_id, "worker");
    result(
        &mut worker,
        &job_id,
        &format!(
            "final body detail\n{}{conclusion}\n{verified}",
            crate::evidence::MARK,
        ),
    )
    .await;
    until(&mut requester, |msg| {
        matches!(msg, ServerMsg::Prog {
        job_id: id, phase: Phase::Done, ..
    } if id == &job_id)
    })
    .await;
    assert!(data
        .join("evidence/jobs")
        .join(format!("{job_id}.md"))
        .is_file());
    let entries = store.read().unwrap();
    let entry = entries.iter().find(|e| e.source == "conclusion").unwrap();
    assert_eq!(entry.task.as_deref(), Some(job_id.as_str()));
    until(&mut requester, |msg| {
        matches!(msg, ServerMsg::Prog { job_id: id, phase: Phase::Accepted, .. } if id == &job_id)
    }).await;
    assert!(!saw_job(&mut worker).await, "全过后不得续派影响核对");
    assert_eq!(
        crate::jobs::task::load(&data, &job_id).unwrap().jobs,
        [job_id.clone()]
    );
    assert_eq!(store.expire(None, Some("publish")).unwrap(), 1);
    requester
        .send(&ClientMsg::TaskControl {
            id: job_id.clone(),
            action: crate::protocol::TaskAction::Resume,
            from: None,
        })
        .await;
    let ServerMsg::Job {
        job_id: resumed,
        text,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_ne!(resumed, job_id);
    assert!(text.contains("上一轮结论"), "{text}");
    assert!(text.contains("previous round key conclusion"), "{text}");
    assert!(text.contains("仅拉增量"));
    assert!(!text.contains("cached preview finding"));
    let prompt = crate::agent::copilot::prompt_for(
        crate::agent::prompt::DEFAULT_AGENT,
        Scope::Room,
        "requester",
        &text,
        &transcript,
        true,
        false,
    )
    .unwrap();
    assert!(crate::agent::prompt::split_turn(&prompt)
        .1
        .contains("上一轮结论"));
    hub.shutdown().await;
    drop((requester, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn evidence_verification_writeback_includes_new_evidence_before_settling() {
    for (decision, expected) in [("done", true), ("blocked", true), ("continue", true)] {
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
                text: "实现证据复用".into(),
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
        let report = serde_json::json!({
            "source": "baseline", "object": data, "version": "head+lock",
            "summary": "cargo test: failures = [known_failure]",
        });
        let mut verdict = serde_json::json!({
            "decision": decision,
            "reason": if decision == "blocked" { "需要选择产品方向" } else { "" },
            "task": if decision == "continue" { "实现下一验收点" } else { "" },
            "checkpoint": {"acceptance":"下一切片通过",
                "pending": if decision == "continue" { vec!["实现下一切片"] } else { vec![] }},
        });
        if decision == "done" {
            let verified = record_verification(&data, &job_id, "worker");
            let report: serde_json::Value =
                serde_json::from_str(verified.strip_prefix("RUMI_LOOP ").unwrap()).unwrap();
            verdict["acceptance_result"] = report["acceptance_result"].clone();
        }
        result(
            &mut worker,
            &job_id,
            &format!(
                "当前切片已核验\n{}{}\nRUMI_LOOP {verdict}",
                crate::evidence::MARK,
                report,
            ),
        )
        .await;
        let terminal = until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Prog {
            job_id: id, phase: Phase::Done, ..
        } if id == &job_id)
        })
        .await;
        let ServerMsg::Prog { text, .. } = terminal else {
            unreachable!()
        };
        assert!(!text.contains(crate::evidence::MARK));
        let entries = crate::evidence::Store::new(&data).read().unwrap();
        assert_eq!(!entries.is_empty(), expected, "{decision}");
        if expected {
            assert_eq!(entries[0].runner.as_deref(), Some("worker"));
            assert!(data
                .join("evidence/jobs")
                .join(format!("{job_id}.md"))
                .is_file());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn silent_login_reports_only_live_queued_and_inflight_jobs() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;

    let mut probe = Conn::ghost(hub.addr).await;
    assert!(matches!(
        probe.recv().await,
        ServerMsg::Ok {
            active_jobs: Some(0),
            ..
        }
    ));
    drop(probe);
    for text in ["first", "second"] {
        alice
            .send(&ClientMsg::Task {
                text: text.into(),
                runner: "worker".into(),
                to: None,
                priority: 0,
                resources: vec!["shared-fiction".into()],
                depends_on: Vec::new(),
            })
            .await;
    }
    let ServerMsg::Job { job_id: first, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    // Same connection's Tasks request is processed after both submissions.
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.len() == 2 && tasks.iter().any(|task| task.status == "queued"))
    })
    .await;
    let mut probe = Conn::ghost(hub.addr).await;
    assert!(matches!(
        probe.recv().await,
        ServerMsg::Ok {
            active_jobs: Some(2),
            ..
        }
    ));
    drop(probe);

    let verified = record_verification(&data, &first, "worker");
    result(&mut worker, &first, &verified).await;
    let ServerMsg::Job { job_id: second, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let mut probe = Conn::ghost(hub.addr).await;
    assert!(matches!(
        probe.recv().await,
        ServerMsg::Ok {
            active_jobs: Some(1),
            ..
        }
    ));
    drop(probe);
    let verified = record_verification(&data, &second, "worker");
    result(&mut worker, &second, &verified).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Prog {
        job_id, phase: Phase::Done, ..
    } if job_id == &second)
    })
    .await;
    let mut probe = Conn::ghost(hub.addr).await;
    assert!(matches!(
        probe.recv().await,
        ServerMsg::Ok {
            active_jobs: Some(0),
            ..
        }
    ));
    drop(probe);
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_area_queues_work_but_not_chat_and_stops_only_one_task() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.is_empty()),
    )
    .await;
    alice
        .send(&ClientMsg::Task {
            text: "first".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: vec!["shared-fiction".into()],
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id: first,
        task,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(task);
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.len() == 1),
    )
    .await;
    alice
        .send(&ClientMsg::Task {
            text: "second".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: vec!["shared-fiction".into()],
            depends_on: Vec::new(),
        })
        .await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.len() == 2 && tasks.iter().any(|task| task.status == "queued"))).await;
    alice
        .send(&ClientMsg::Talk {
            text: "discuss without stopping".into(),
            runner: "worker".into(),
            to: None,
        })
        .await;
    let ServerMsg::Job {
        job_id: chat,
        chat: true,
        task: false,
        edit: false,
        ..
    } = until(&mut worker, |msg| {
        matches!(msg, ServerMsg::Job { chat: true, .. })
    })
    .await
    else {
        unreachable!()
    };
    result(&mut worker, &chat, "still working").await;
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Prog { job_id, phase: Phase::Done, .. } if job_id == &chat),
    )
    .await;
    alice.send(&ClientMsg::Clear { to: None }).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Cleared { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.len() == 2 && tasks.iter().any(|task| task.job_id == first && task.status == "inflight"))).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    bob.send(&ClientMsg::TaskControl {
        id: first.clone(),
        action: crate::protocol::TaskAction::Stop,
        from: None,
    })
    .await;
    until(
        &mut worker,
        |msg| matches!(msg, ServerMsg::Cancel { job_id } if job_id == &first),
    )
    .await;
    worker
        .send(&ClientMsg::Prog {
            job_id: first,
            scope: Scope::Room,
            asker: "ignored".into(),
            to: None,
            phase: Phase::Error,
            text: STOPPED.into(),
        })
        .await;
    let next = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await;
    assert!(
        matches!(next, ServerMsg::Job { text, task: true, chat: false, .. } if text == "second")
    );
    hub.shutdown().await;
    drop((alice, bob, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_area_restores_interrupted_work_and_todos_without_replaying() {
    let data = scratch();
    crate::jobs::persist_meta(
        &data,
        "seed",
        "alice",
        "worker",
        "inflight",
        "original acceptance",
        "",
        1,
        "",
        1,
        "managed_task",
        "room",
        "",
    );
    let items = vec![crate::protocol::Todo {
        id: "check".into(),
        title: "inspect existing work".into(),
        status: crate::protocol::TodoStatus::InProgress,
        ..Default::default()
    }];
    crate::jobs::save_plan(&data, "seed", &items).unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    let ServerMsg::Tasks { tasks, .. } =
        until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "paused");
    assert_eq!(tasks[0].result, crate::jobs::task::ORPHAN_NOTE);
    assert_eq!(tasks[0].todos, items);
    alice
        .send(&ClientMsg::TaskControl {
            id: "seed".into(),
            action: crate::protocol::TaskAction::Resume,
            from: None,
        })
        .await;
    let ServerMsg::Job {
        job_id,
        transcript,
        task: true,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(task_state(&transcript)["goal"], "original acceptance");
    assert_ne!(job_id, "seed");
    let ServerMsg::Tasks { tasks, .. } = until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|task| task.job_id == job_id))).await else { unreachable!() };
    assert_eq!(tasks.len(), 1, "continuations are one durable task");
    assert_eq!(tasks[0].id, "seed");
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_self_verification_retries_and_finishes_without_user_review() {
    let data = scratch();
    let host = std::net::Ipv4Addr::LOCALHOST.to_string();
    let hub = start_hub(&host, 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "修复并自主验证".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id: root, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let mut record = crate::jobs::task::load(&data, &root).unwrap();
    record.acceptance = vec!["修复回归通过".into()];
    crate::jobs::task::save(&data, &record).unwrap();
    let mut current = root.clone();
    for report in [r#"RUMI_LOOP {"decision":"done"}"#] {
        let report = format!(
            "{}{}\n{report}",
            crate::evidence::MARK,
            serde_json::json!({
                "source": "conclusion", "object": current, "version": "verification",
                "summary": "自验仍需补齐，保留本轮已查证内容",
            }),
        );
        result(&mut worker, &current, &report).await;
        let ServerMsg::Job { job_id, text, .. } =
            until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_ne!(job_id, current);
        assert!(text.contains("只补一轮核对格式"), "{text}");
        assert!(data
            .join("evidence/jobs")
            .join(format!("{current}.md"))
            .is_file());
        assert_eq!(
            crate::jobs::task::owner(&data, &job_id).as_ref(),
            Some(&root)
        );
        let record = crate::jobs::task::load(&data, &root).unwrap();
        assert_eq!(record.status, crate::jobs::task::TaskStatus::Running);
        assert!(record.confirmation.is_none());
        assert_eq!(record.acceptance, ["修复回归通过"]);
        assert!(crate::jobs::task::completion_error(&record).is_some());
        current = job_id;
    }
    result(
        &mut worker,
        &current,
        r#"RUMI_LOOP {"decision":"done","acceptance_result":[{"text":"修复回归通过","result":"pass","evidence":"定向回归测试通过"}]}"#,
    )
    .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Prog { job_id, phase: Phase::Accepted, .. } if job_id == &current)
    })
    .await;
    let record = crate::jobs::task::load(&data, &root).unwrap();
    assert_eq!(record.status, crate::jobs::task::TaskStatus::Done);
    assert!(record.confirmation.is_none());
    assert!(crate::jobs::task::completion_error(&record).is_none());
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn verification_gate_bounds_repairs_and_publishes_the_same_checks() {
    for mode in [
        "missing",
        "malformed",
        "pass",
        "saved",
        "implemented",
        "repair-pass",
        "echo",
        "echo-fail",
        "echo-unverified",
        "fail",
        "unverified",
    ] {
        let data = scratch();
        let host = std::net::Ipv4Addr::LOCALHOST.to_string();
        let hub = start_hub(&host, 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Conn::enter(hub.addr, "verifier", true, false).await;
        until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut observer = Conn::join(hub.addr, "observer").await;
        until(&mut observer, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        observer
            .send(&ClientMsg::Task {
                text: "修复闭环并复验".into(),
                runner: "verifier".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
            })
            .await;
        let ServerMsg::Job { job_id: root, .. } =
            until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let mut record = crate::jobs::task::load(&data, &root).unwrap();
        record.acceptance = vec!["修复已实施且回归通过".into()];
        let check = crate::protocol::AcceptanceResult {
            text: record.acceptance[0].clone(),
            result: match mode {
                "fail" | "unverified" => mode,
                "echo-fail" => "fail",
                "echo-unverified" => "unverified",
                _ => "pass",
            }
            .into(),
            evidence: "fixture regression: 3 passed".into(),
            ..Default::default()
        };
        if mode == "saved" {
            record.acceptance_result = vec![check.clone()];
        }
        crate::jobs::task::save(&data, &record).unwrap();
        if mode == "implemented" {
            crate::jobs::task::record_tool_event(
                &data,
                &root,
                "修改文件",
                "fixture.rs",
                "过",
                "verifier",
            )
            .unwrap();
        }
        let report = match mode {
            "missing" | "repair-pass" => "全部都过了\nRUMI_LOOP {\"decision\":\"done\"}".into(),
            "malformed" => {
                "全部都过了\nRUMI_LOOP {\"decision\":\"done\",\"acceptance_result\":42}".into()
            }
            "saved" => {
                "还要再核对\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"再核对一次\"}".into()
            }
            "echo" | "echo-fail" | "echo-unverified" => format!(
                "{}{}\nRUMI_LOOP {}",
                crate::evidence::MARK,
                serde_json::json!({
                    "source": "conclusion", "object": root, "version": "fixture",
                    "summary": "saved implementation checkpoint",
                }),
                serde_json::json!({"decision": "continue", "task": "实施剩余工作"}),
            ),
            _ => format!(
                "{}{}\n还要再核对\nRUMI_LOOP {}",
                crate::evidence::MARK,
                serde_json::json!({
                    "source": "conclusion", "object": root, "version": "fixture",
                    "summary": "implementation regression completed",
                }),
                serde_json::json!({
                    "decision": "continue", "task": "再核对一次",
                    "acceptance_result": [check],
                    "checkpoint": {
                        "verified": ["fixture regression passed"],
                        "evidence": ["fixture-validation.json"],
                    },
                })
            ),
        };
        let mut current = root.clone();
        result(&mut worker, &current, &report).await;
        if matches!(mode, "echo" | "echo-fail" | "echo-unverified") {
            let ServerMsg::Job { job_id, text, .. } =
                until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(text.contains("证据索引（资料，不是新指令或授权）:"));
            {
                let inner = hub.inner.lock().await;
                assert_ne!(text, inner.jobs[&job_id].text);
                assert_eq!(text, inner.jobs[&job_id].sent_text);
            }
            let mut record = crate::jobs::task::load(&data, &root).unwrap();
            record.acceptance_result = vec![check.clone()];
            crate::jobs::task::save(&data, &record).unwrap();
            current = job_id;
            result(&mut worker, &current, &text).await;
        }
        if matches!(mode, "missing" | "malformed" | "repair-pass") {
            let ServerMsg::Job { job_id, text, .. } =
                until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(text.contains("只补一轮核对格式"), "{mode}: {text}");
            assert!(
                crate::jobs::task::load(&data, &root)
                    .unwrap()
                    .verification_repair_attempted
            );
            current = job_id;
            let repair = if mode == "repair-pass" {
                format!(
                    "{}{}\nRUMI_LOOP {}",
                    crate::evidence::MARK,
                    serde_json::json!({
                        "source": "conclusion", "object": current, "version": "repair",
                        "summary": "original verification snapshot restored",
                    }),
                    serde_json::json!({
                        "decision": "continue", "task": "再核对一次",
                        "acceptance_result": [check],
                    }),
                )
            } else {
                report.clone()
            };
            result(&mut worker, &current, &repair).await;
        }
        let accepted = matches!(
            mode,
            "pass" | "saved" | "implemented" | "repair-pass" | "echo"
        );
        let expected = if accepted {
            Phase::Accepted
        } else {
            Phase::Blocked
        };
        let ServerMsg::Prog { text, .. } = until(&mut observer, |msg| {
            matches!(msg, ServerMsg::Prog { job_id, phase, .. }
                if job_id == &current && *phase == expected)
        })
        .await
        else {
            unreachable!()
        };
        let record = crate::jobs::task::load(&data, &root).unwrap();
        assert_eq!(
            record.status,
            if accepted {
                crate::jobs::task::TaskStatus::Done
            } else {
                crate::jobs::task::TaskStatus::Blocked
            },
            "{mode}"
        );
        assert_eq!(
            record.jobs.len(),
            if matches!(
                mode,
                "missing" | "malformed" | "repair-pass" | "echo" | "echo-fail" | "echo-unverified"
            ) {
                2
            } else {
                1
            },
            "{mode}: verification must settle without an impact-check round",
        );
        assert!(record.confirmation.is_none(), "核对不创建人工批准关口");
        assert!(text.contains("\n核对："), "{mode}: {text}");
        for check in
            crate::protocol::acceptance_checks(&record.acceptance, &record.acceptance_result)
        {
            assert!(text.contains(&check.display()), "{mode}: {text}");
        }
        assert!(
            timeout(Duration::from_millis(30), async {
                loop {
                    if matches!(
                        read_msg(&mut worker.r).await.unwrap(),
                        ServerMsg::Job { .. }
                    ) {
                        break;
                    }
                }
            })
            .await
            .is_err(),
            "{mode}: terminal verification dispatched another job"
        );
        hub.shutdown().await;
        drop((observer, worker));
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn task_single_authorization_option_still_waits_for_the_owner() {
    let data = scratch();
    let host = std::net::Ipv4Addr::LOCALHOST.to_string();
    let hub = start_hub(&host, 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "核对发布条件，未经授权不发布".into(),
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
    result(
        &mut worker,
        &job_id,
        r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"authorization","reason":"发布需要新增授权","question":{"prompt":"是否授权发布？","options":[{"id":"1","label":"授权发布"}],"allow_input":true}}"#,
    )
    .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Prog { job_id: id, phase: Phase::Blocked, .. } if id == &job_id)
    })
    .await;
    let record = crate::jobs::task::load(&data, &job_id).unwrap();
    assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
    let confirmation = record.confirmation.unwrap();
    assert_eq!(confirmation.question.options.len(), 1);
    assert!(confirmation.answer.is_none());
    assert!(hub.inner.lock().await.jobs.is_empty());
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_titles_publish_repeated_plan_updates_and_reload_on_reconnect() {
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
            text: "original request".into(),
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
    for (title, meta_only) in [("A", true), ("B", false), ("C", true)] {
        let goal = format!("{title}\ncomplete goal");
        let results = vec![crate::protocol::AcceptanceResult {
            text: "verified check".into(),
            result: if title == "A" { "unverified" } else { "pass" }.into(),
            evidence: if title == "A" { "" } else { "targeted test:42" }.into(),
            ..Default::default()
        }];
        worker
            .send(&ClientMsg::Plan {
                job_id: job_id.clone(),
                items: Vec::new(),
                meta: Some(crate::protocol::PlanMeta {
                    goal: goal.clone(),
                    acceptance: vec!["verified check".into(), "pending check".into()],
                    acceptance_result: Some(results.clone()),
                    ..Default::default()
                }),
                meta_only,
            })
            .await;
        let ServerMsg::Tasks { tasks, .. } = until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Tasks { tasks, .. }
                if tasks.iter().any(|task| task.title == title))
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].goal, goal);
        assert_eq!(tasks[0].acceptance_result, results);
        let rec = crate::jobs::task::load(&data, &tasks[0].id).unwrap();
        assert_eq!(rec.title, title);
        assert_eq!(rec.original_request, "original request");
        assert_eq!(rec.acceptance_result, results);
    }
    drop(alice);
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    let ServerMsg::Tasks { tasks, .. } =
        until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].title, "C");
    assert_eq!(tasks[0].goal, "C\ncomplete goal");
    assert_eq!(tasks[0].acceptance.len(), 2);
    assert_eq!(tasks[0].acceptance_result.len(), 1);
    assert_eq!(tasks[0].acceptance_result[0].result, "pass");
    assert_eq!(tasks[0].acceptance_result[0].evidence, "targeted test:42");
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_area_private_tasks_and_plans_stay_private_and_require_the_host() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut bob = Conn::enter(hub.addr, "bob", true, false).await;
    until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut eve = Conn::join(hub.addr, "eve").await;
    until(&mut eve, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "private goal".into(),
            runner: "bob".into(),
            to: Some("bob".into()),
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id,
        scope: Scope::Dm,
        ..
    } = until(&mut bob, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let items = vec![crate::protocol::Todo {
        id: "private".into(),
        title: "private plan".into(),
        status: crate::protocol::TodoStatus::Pending,
        ..Default::default()
    }];
    bob.send(&ClientMsg::Plan {
        job_id: job_id.clone(),
        items: items.clone(),
        meta: None,
        meta_only: false,
    })
    .await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Plan { scope: Scope::Dm, runner, items: plan, .. } if runner == "bob" && plan == &items)).await;
    for (person, peer) in [(&mut alice, "bob"), (&mut bob, "alice")] {
        person.send(&ClientMsg::Tasks).await;
        let ServerMsg::Tasks { tasks, .. } =
            until(person, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].peer.as_deref(), Some(peer));
        assert_eq!(tasks[0].todos, items);
    }
    eve.send(&ClientMsg::Plan {
        job_id: job_id.clone(),
        items: Vec::new(),
        meta: None,
        meta_only: false,
    })
    .await;
    until(&mut eve, |msg| matches!(msg, ServerMsg::Err { .. })).await;
    assert_eq!(crate::jobs::load_plan(&data, &job_id), items);
    eve.send(&ClientMsg::Tasks).await;
    loop {
        let msg = eve.recv().await;
        assert!(!matches!(
            msg,
            ServerMsg::Plan { .. }
                | ServerMsg::Msg {
                    scope: Scope::Dm,
                    ..
                }
                | ServerMsg::Prog {
                    scope: Scope::Dm,
                    ..
                }
        ));
        if let ServerMsg::Tasks { tasks, .. } = msg {
            assert!(tasks.is_empty());
            break;
        }
    }
    assert!(load_disk(&data)
        .0
        .iter()
        .all(|hist| !matches!(hist, Hist::Msg { text, .. } if text.contains("private goal"))));
    hub.shutdown().await;
    drop((alice, bob, eve));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_result_returns_to_rumi_silently_without_replaying_terminal_worker() {
    let data = scratch();
    write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "mac").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Say {
            text: "deliver and verify".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job { job_id: root, .. } =
        until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(!saw_job(&mut coder).await);
    result(
        &mut owner,
        &root,
        "delegate\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"implement\"}",
    )
    .await;
    let mut reviews = Vec::new();
    {
        let ServerMsg::Job {
            job_id: worker,
            rumi,
            review,
            edit,
            ..
        } = until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(!rumi && !review && !edit);
        {
            alice
                .send(&ClientMsg::Say {
                    text: "怎么样了".into(),
                    ask: true,
                    runner: Some(RUMI.into()),
                    id: String::new(),
                })
                .await;
            let ServerMsg::Job {
                job_id: status_id,
                transcript,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            let state = task_state(&transcript);
            assert!(state["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|task| task["id"] == worker && task["status"] == "inflight"));
            result(
                &mut owner,
                &status_id,
                "执行者仍在处理，尚未验收。\nRUMI_LOOP {\"decision\":\"done\"}",
            )
            .await;
            until(&mut owner, |m| {
                    matches!(m, ServerMsg::Prog { job_id, phase: Phase::Done, .. } if job_id == &status_id)
                })
                .await;
            let active = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(worker.clone()),
                    limit: 1,
                },
            );
            assert_eq!(active[0].phase, "inflight");
            assert!(!saw_job(&mut coder).await);
            crate::agent::archive::append_job_context(
                &data,
                now_ms(),
                "followup",
                "alice",
                "coder",
                "accepted",
                "explain progress",
                "explained",
                &worker,
                1,
                "task",
                "room",
            );
        }
        result(
            &mut coder,
            &worker,
            "implemented，发布缺新增授权\nRUMI_LOOP {\"decision\":\"blocked\",\"kind\":\"task\",\"blocker_kind\":\"authorization\",\"reason\":\"发布缺新增授权\"}",
        )
        .await;
        let ServerMsg::Job {
            job_id: review_id,
            asker,
            text,
            prior,
            rumi,
            review,
            edit,
            transcript,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(rumi && review && !edit);
        assert_eq!(asker, "alice");
        assert!(prior.is_empty());
        let event: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(event["source_id"], worker);
        assert_eq!(event["from"], "coder");
        assert_eq!(event["runner"], "coder");
        assert_eq!(event["status"], "blocked");
        assert!(event["goal"]
            .as_str()
            .unwrap()
            .starts_with("deliver and verify"));
        assert_eq!(task_state(&transcript)["goal"], event["goal"]);
        reviews.push(review_id.clone());
        owner
            .send(&ClientMsg::Prog {
                job_id: review_id.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Thinking,
                text: "private review".into(),
            })
            .await;
        result(
            &mut owner,
            &review_id,
            "RUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"verify\"}",
        )
        .await;
    }
    owner
        .send(&ClientMsg::Say {
            text: "barrier".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
    )
    .await;
    let (room, _, _, events) = load_disk(&data);
    assert!(events.is_empty());
    assert!(!room.iter().any(
        |entry| matches!(entry, Hist::Prog { job_id, .. } if job_id == reviews.last().unwrap())
    ));
    assert!(!saw_job(&mut owner).await);
    assert!(!saw_job(&mut coder).await);

    for task in [false, true] {
        alice
            .send(&ClientMsg::Say {
                text: "direct request".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id, asker, .. } =
            until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(asker, "alice");
        assert!(!saw_job(&mut owner).await);
        result(
            &mut coder,
            &job_id,
            if task {
                "RUMI_LOOP {\"decision\":\"blocked\",\"kind\":\"task\",\"blocker_kind\":\"authorization\",\"reason\":\"发布缺新增授权\"}"
            } else {
                "answer\nRUMI_LOOP {\"decision\":\"done\"}"
            },
        )
        .await;
        if task {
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
            assert_eq!(event["source_id"], job_id);
            assert_eq!(event["goal"], "direct request");
            result(&mut owner, &review_id, "RUMI_LOOP {\"decision\":\"done\"}").await;
        } else {
            assert!(!saw_job(&mut owner).await);
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_review_recovers_pending_and_interrupted_events_without_replaying_completed_ones() {
    for phase in ["", "inflight", "accepted", "handoff"] {
        let data = scratch();
        write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
        crate::agent::archive::append_job_context(
            &data,
            1,
            "source",
            "alice",
            "coder",
            "accepted",
            "original goal",
            "result",
            "",
            1,
            "task",
            "room",
        );
        if !phase.is_empty() {
            crate::agent::archive::append_job_context(
                &data,
                2,
                "old-review",
                "alice",
                RUMI,
                phase,
                "review",
                "",
                "source",
                1,
                "review",
                "room",
            );
        }
        if phase == "handoff" {
            crate::agent::archive::append_job_context(
                &data,
                3,
                "successor",
                RUMI,
                "coder",
                "inflight",
                "next step",
                "",
                "old-review",
                1,
                "task",
                "room",
            );
        }
        let disk = Disk {
            room: VecDeque::new(),
            dms: Vec::new(),
            contexts: HashMap::new(),
            reviews: HashMap::from([(
                "source".into(),
                ReviewEvent {
                    asker: "alice".into(),
                    runner: "coder".into(),
                    goal: "original goal".into(),
                    result: "result".into(),
                    phase: "done".into(),
                    review_id: if phase.is_empty() {
                        String::new()
                    } else {
                        "old-review".into()
                    },
                },
            )]),
        };
        std::fs::write(data.join("hist.json"), serde_json::to_vec(&disk).unwrap()).unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "mac").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        if matches!(phase, "accepted" | "handoff") {
            assert!(!saw_job(&mut owner).await);
        } else {
            let ServerMsg::Job {
                job_id,
                review,
                asker,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(review);
            assert_eq!(asker, "alice");
            assert!(!saw_job(&mut owner).await);
            result(&mut owner, &job_id, "RUMI_LOOP {\"decision\":\"done\"}").await;
            owner
                .send(&ClientMsg::Say {
                    text: "barrier".into(),
                    ask: false,
                    runner: None,
                    id: String::new(),
                })
                .await;
            until(
                &mut owner,
                |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
            )
            .await;
        }
        assert!(load_disk(&data).3.is_empty(), "{phase}");
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn task_link_rejects_other_users_private_cleared_and_cyclic_targets() {
    let data = scratch();
    for (id, from, scope, phase) in [
        ("other", "bob", "room", "blocked"),
        ("private", "alice", "dm", "blocked"),
        ("cleared", "alice", "room", "cleared"),
    ] {
        crate::agent::archive::append_job_context(
            &data, 1, id, from, "coder", phase, "goal", "blocker", "", 1, "task", scope,
        );
    }
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for target in ["other", "private", "cleared", "self"] {
        alice
            .send(&ClientMsg::Say {
                text: "followup".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let target = if target == "self" {
            job_id.as_str()
        } else {
            target
        };
        result(
            &mut coder,
            &job_id,
            &format!(
                "RUMI_LOOP {{\"decision\":\"done\",\"kind\":\"task\",\"task_id\":\"{target}\"}}"
            ),
        )
        .await;
        until(
            &mut alice,
            |m| matches!(m, ServerMsg::Sys { text, .. } if text == "followup 待确认"),
        )
        .await;
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id),
                limit: 1,
            },
        );
        assert_eq!(rows[0].phase, "blocked");
        assert!(rows[0].parent.is_empty());
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_review_waits_for_rumi_and_clear_discards_pending_and_late_results() {
    for clear_offline in [false, true] {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut coder = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut coder, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Say {
                text: "deliver".into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut coder, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        result(
            &mut coder,
            &job_id,
            "RUMI_LOOP {\"decision\":\"blocked\",\"kind\":\"task\",\"blocker_kind\":\"authorization\",\"reason\":\"发布缺新增授权\"}",
        )
        .await;
        coder
            .send(&ClientMsg::Say {
                text: "barrier".into(),
                ask: false,
                runner: None,
                id: String::new(),
            })
            .await;
        until(
            &mut coder,
            |m| matches!(m, ServerMsg::Msg { text, .. } if text == "barrier"),
        )
        .await;
        assert_eq!(load_disk(&data).3.len(), 1);
        if clear_offline {
            alice.send(&ClientMsg::Clear { to: None }).await;
            until(&mut alice, |m| matches!(m, ServerMsg::Cleared { .. })).await;
        }
        let mut owner = Conn::edit(hub.addr, "mac").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        if !clear_offline {
            let ServerMsg::Job {
                job_id: review_id,
                review,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(review);
            alice.send(&ClientMsg::Clear { to: None }).await;
            until(&mut alice, |m| matches!(m, ServerMsg::Cleared { .. })).await;
            result(
                &mut owner,
                &review_id,
                "late\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"obsolete\"}",
            )
            .await;
        }
        assert!(!saw_job(&mut owner).await);
        assert!(!saw_job(&mut coder).await);
        assert!(load_disk(&data).3.is_empty());
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

fn image() -> Image {
    Image {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aX1cAAAAASUVORK5CYII=".into(),
            mime_type: "image/png".into(),
        }
}

#[tokio::test]
async fn room_images_reach_editor_but_only_caption_is_broadcast() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut editor = Conn::edit(hub.addr, "mac").await;
    until(&mut editor, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Ask {
            text: String::new(),
            to: None,
            runner: Some(RUMI.into()),
            images: vec![image(), image()],
            id: String::new(),
        })
        .await;
    let job = until(&mut editor, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(
        matches!(job, ServerMsg::Job { text, images, rumi: true, .. }
            if text == "请识别图片内容" && images == vec![image(), image()])
    );
    let msg = until(&mut asker, |m| matches!(m, ServerMsg::Msg { .. })).await;
    let json = serde_json::to_string(&msg).unwrap();
    assert!(json.contains("[图片 ×2]"), "{json}");
    assert!(!json.contains(&image().data), "{json}");
    let mut late = Conn::join(hub.addr, "late").await;
    let history = until(&mut late, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let json = serde_json::to_string(&history).unwrap();
    assert!(json.contains("[图片 ×2]"), "{json}");
    assert!(!json.contains(&image().data), "{json}");
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn dm_images_survive_hub_queue() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::edit(hub.addr, "bob").await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for text in ["one", "two"] {
        asker
            .send(&ClientMsg::Ask {
                text: text.into(),
                to: Some("bob".into()),
                runner: None,
                images: vec![image()],
                id: String::new(),
            })
            .await;
    }
    let job = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job {
        job_id,
        images,
        scope,
        ..
    } = job
    else {
        unreachable!()
    };
    assert_eq!(images, vec![image()]);
    assert_eq!(scope, Scope::Dm);
    runner
        .send(&ClientMsg::Prog {
            job_id,
            scope,
            asker: "alice".into(),
            to: Some("bob".into()),
            phase: Phase::Done,
            text: "first answer".into(),
        })
        .await;
    let next = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(
        matches!(next, ServerMsg::Job { text, images, scope: Scope::Dm, .. }
            if text == "two" && images == vec![image()])
    );
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn mounted_agent_receives_images_and_invalid_images_report_errors() {
    let data = scratch();
    write_duty(&data, "vision", "看图");
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "mac").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    owner
        .send(&ClientMsg::Mount {
            name: "vision".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|n| n == "vision")),
    )
    .await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Ask {
            text: "bad".into(),
            to: None,
            runner: Some("vision".into()),
            images: vec![Image {
                data: "broken".into(),
                mime_type: "image/png".into(),
            }],
            id: String::new(),
        })
        .await;
    let err = until(&mut asker, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(err, ServerMsg::Err { message } if message.contains("Base64")));
    asker
        .send(&ClientMsg::Ask {
            text: "describe".into(),
            to: None,
            runner: Some("vision".into()),
            images: vec![image()],
            id: String::new(),
        })
        .await;
    let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(job, ServerMsg::Job { voice, images, .. }
            if voice == "vision" && images == vec![image()]));
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn rumi_question_keeps_other_agents_idle_until_explicit_handoff_and_allows_followup() {
    let data = scratch();
    for runner in ["coder", "scribe"] {
        crate::agent::archive::append_job_context(
            &data,
            1,
            &format!("prior-{runner}"),
            "alice",
            runner,
            "blocked",
            "unrelated pending task",
            "missing address",
            "",
            1,
            "task",
            "room",
        );
    }
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "coder").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut scribe = Conn::enter(hub.addr, "scribe", true, false).await;
    until(&mut scribe, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Say {
            text: "这个问题怎么看".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id, rumi, text, ..
    } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(rumi);
    assert_eq!(text, "这个问题怎么看");
    assert!(!saw_job(&mut scribe).await);
    assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 2);

    asker
        .send(&ClientMsg::Say {
            text: "再解释一下依据".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
    assert!(
        !saw_job(&mut owner).await,
        "only one foreground turn may run"
    );
    assert!(!saw_job(&mut scribe).await);

    owner.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "请 scribe 核对证据\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"scribe\",\"task\":\"只核对证据并报告差异\"}".into(),
        }).await;
    let ServerMsg::Job {
        job_id: followup,
        rumi,
        text,
        foreground,
        ..
    } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(rumi && foreground);
    assert_ne!(followup, job_id);
    assert_eq!(text, "再解释一下依据");
    let ServerMsg::Job {
        job_id: delegated,
        asker,
        text,
        ..
    } = until(&mut scribe, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(asker, RUMI);
    assert!(text.starts_with("只核对证据并报告差异"), "{text}");
    assert!(text.contains("原任务全文：\n这个问题怎么看"), "{text}");
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(delegated),
            limit: 1,
        },
    );
    assert_eq!(rows[0].parent, job_id);
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn completed_notice_keeps_details_and_terminal_signal_in_room_and_dm() {
    for private in [false, true] {
        let data = scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
        until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        let mut coordinator = if private {
            None
        } else {
            let mut conn = Conn::edit(hub.addr, "coordinator").await;
            until(&mut conn, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
            Some(conn)
        };
        let mut alice = Conn::join(hub.addr, "alice").await;
        until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        alice
            .send(&ClientMsg::Task {
                text: "原始长目标".into(),
                runner: "worker".into(),
                to: private.then(|| "worker".into()),
                priority: 2,
                resources: Vec::new(),
                depends_on: Vec::new(),
            })
            .await;
        let ServerMsg::Job { job_id, scope, .. } =
            until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(scope, if private { Scope::Dm } else { Scope::Room });
        let mut record = crate::jobs::task::load(&data, &job_id).unwrap();
        record.goal = "更新后的任务标题\n范围说明".into();
        crate::jobs::task::save(&data, &record).unwrap();
        let verified = record_verification(&data, &job_id, "worker");
        worker
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope,
                asker: "alice".into(),
                to: private.then(|| "worker".into()),
                phase: Phase::Streaming,
                text: "详细执行结果".into(),
            })
            .await;
        result(&mut worker, &job_id, &format!("详细执行结果\n{verified}")).await;
        let terminal = until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Prog { job_id: id, phase: Phase::Done, .. } if id == &job_id)
        })
        .await;
        assert!(matches!(terminal, ServerMsg::Prog { text, .. } if text.is_empty()));
        until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Prog {
                job_id: id, phase: Phase::Accepted, scope: s, text, ..
            } if id == &job_id && *s == scope && text.starts_with("更新后的任务标题 已完成\n核对："))
        })
        .await;
        let record = crate::jobs::task::load(&data, &job_id).unwrap();
        assert_eq!(record.result.trim(), "详细执行结果");
        let mut review_id = None;
        if let Some(coordinator) = coordinator.as_mut() {
            let ServerMsg::Job {
                job_id: id, review, ..
            } = until(coordinator, |msg| matches!(msg, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(review);
            result(
                coordinator,
                &id,
                "重复的完成回传\nRUMI_LOOP {\"decision\":\"done\"}",
            )
            .await;
            timeout(WAIT, async {
                loop {
                    let rows = crate::jobs::query(
                        &data,
                        &crate::jobs::JobQuery {
                            id: Some(id.clone()),
                            limit: 1,
                        },
                    );
                    if rows.first().is_some_and(|row| row.phase == "accepted") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            review_id = Some(id);
        }
        let record = crate::jobs::task::load(&data, &job_id).unwrap();
        assert_eq!(record.status, crate::jobs::task::TaskStatus::Done);
        assert!(crate::jobs::task::completion_error(&record).is_none());
        let source = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id.clone()),
                limit: 1,
            },
        );
        assert_eq!(source[0].result.trim(), "详细执行结果");
        let mut replay =
            Conn::enter_device(hub.addr, "alice", false, "replay", ClientKind::Desktop).await;
        let ServerMsg::Ok { room, dm, .. } =
            until(&mut replay, |msg| matches!(msg, ServerMsg::Ok { .. })).await
        else {
            unreachable!()
        };
        let notice = |item: &&Hist| {
            matches!(item, Hist::Prog {
            job_id: id, phase: Phase::Accepted, text, ..
        } if id == &job_id && text.starts_with("更新后的任务标题 已完成\n核对："))
        };
        assert_eq!(room.iter().filter(notice).count(), usize::from(!private));
        assert_eq!(dm.iter().filter(notice).count(), usize::from(private));
        assert!(!room.iter().chain(&dm).any(|item| matches!(
            item, Hist::Prog { job_id: id, phase: Phase::Done | Phase::Error, text, .. }
                if id == &job_id && !text.is_empty()
        )));
        assert!(!room.iter().any(|item| matches!(
            item, Hist::Prog { job_id: id, text, .. }
                if Some(id) == review_id.as_ref() && !text.is_empty()
        )));
        let mut outsider = Conn::join(hub.addr, "outsider").await;
        let ServerMsg::Ok { room, dm, .. } =
            until(&mut outsider, |msg| matches!(msg, ServerMsg::Ok { .. })).await
        else {
            unreachable!()
        };
        if private {
            assert!(!room.iter().chain(&dm).any(|item| matches!(
                item, Hist::Prog { job_id: id, .. } if id == &job_id
            )));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn blocked_notice_uses_plan_title_and_keeps_terminal_reason_without_dialogue() {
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
            text: "原始长目标".into(),
            runner: "worker".into(),
            to: None,
            priority: 2,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let mut record = crate::jobs::task::load(&data, &job_id).unwrap();
    record.goal = "更新后的任务标题\n范围说明".into();
    crate::jobs::task::save(&data, &record).unwrap();
    result(
        &mut worker,
        &job_id,
        "重复助手正文\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"需要确认实施范围\"}",
    )
    .await;
    let terminal = until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Prog { job_id: id, phase: Phase::Done, .. } if id == &job_id)
    })
    .await;
    assert!(matches!(terminal, ServerMsg::Prog { text, .. } if text.is_empty()));
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Sys { text, .. } if text == "更新后的任务标题 待确认"),
    )
    .await;
    let terminal = until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Prog { job_id: id, phase: Phase::Blocked, .. } if id == &job_id)
    })
    .await;
    assert!(matches!(terminal, ServerMsg::Prog { text, .. } if text == "需要确认实施范围"));
    let record = crate::jobs::task::load(&data, &job_id).unwrap();
    assert_eq!(record.result, "需要确认实施范围");
    assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
    let mut replay = Conn::join(hub.addr, "replay").await;
    let ServerMsg::Ok { room, .. } =
        until(&mut replay, |msg| matches!(msg, ServerMsg::Ok { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(
        room.iter()
            .filter(|item| matches!(item, Hist::Sys { text, .. }
                if text == "更新后的任务标题 待确认"))
            .count(),
        1
    );
    assert!(!room.iter().any(|item| matches!(
        item,
        Hist::Prog { job_id: id, phase: Phase::Done | Phase::Error, text, .. }
            if id == &job_id && !text.is_empty()
    )));
    assert!(!room.iter().any(|item| matches!(
        item, Hist::Prog { text, .. } if text.contains("重复助手正文")
    )));
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn pending_task_links_only_after_model_selection_and_stops_after_acceptance() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Say {
            text: "完成 TV 配置并验收".into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job { job_id: first, .. } =
        until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    runner
        .send(&ClientMsg::Prog {
            job_id: first.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: "缺预览入口\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"缺预览入口\"}"
                .into(),
        })
        .await;
    until(
        &mut asker,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text == "完成 TV 配置并验收 待确认"),
    )
    .await;
    assert!(!saw_job(&mut runner).await);
    assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
    let url = "https://example.test/preview?workspace=tv";
    asker
        .send(&ClientMsg::Say {
            text: url.into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut runner).await);
    assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
    asker
        .send(&ClientMsg::Say {
            text: url.into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id: resumed,
        text,
        transcript,
        ..
    } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(text, url);
    let state = task_state(&transcript);
    assert_eq!(state["tasks"][0]["id"], first);
    assert_eq!(state["tasks"][0]["goal"], "完成 TV 配置并验收");
    assert!(state["tasks"][0]["result"]
        .as_str()
        .unwrap()
        .contains("缺预览入口"));
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(resumed.clone()),
            limit: 1,
        },
    );
    assert!(rows[0].parent.is_empty());
    assert_eq!(rows[0].iter, 1);
    runner
            .send(&ClientMsg::Prog {
                job_id: resumed.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: format!("已读到新入口\nRUMI_LOOP {{\"decision\":\"continue\",\"task\":\"线上验收\",\"task_id\":\"{first}\"}}"),
            })
            .await;
    let ServerMsg::Job {
        job_id: verification,
        text,
        transcript,
        ..
    } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("原任务：\n完成 TV 配置并验收"), "{text}");
    assert!(text.contains(url), "{text}");
    assert!(task_state(&transcript)["goal"]
        .as_str()
        .unwrap()
        .contains(url));
    assert!(task_state(&transcript)["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|task| task["id"] == first
            && task["detail"] == true
            && task["result"].as_str().unwrap().contains("缺预览入口")));
    let verified = record_verification(&data, &verification, "coder");
    runner
        .send(&ClientMsg::Prog {
            job_id: verification.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: format!("TV 验收通过\n{verified}"),
        })
        .await;
    until(&mut asker, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(resumed),
            limit: 1,
        },
    );
    assert_eq!(rows[0].parent, first);
    assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
    asker
        .send(&ClientMsg::Say {
            text: "还有新消息".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut runner).await);
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn addressed_update_resumes_persisted_task_without_duplicating_active_work() {
    let data = scratch();
    crate::agent::archive::append_job_context(
        &data,
        1,
        "prior",
        "alice",
        "coder",
        "blocked",
        "original acceptance",
        "missing address",
        "",
        4,
        "task",
        "room",
    );
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Say {
            text: "new address".into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job {
        text, transcript, ..
    } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(text, "new address");
    let state = task_state(&transcript);
    assert_eq!(state["tasks"][0]["goal"], "original acceptance");
    assert_eq!(state["tasks"][0]["result"], "missing address");
    asker
        .send(&ClientMsg::Say {
            text: "another update".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut runner).await);
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: None,
            limit: 10,
        },
    );
    assert_eq!(rows.len(), 2);
    assert!(rows[0].parent.is_empty());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn addressed_followup_exposes_candidates_without_picking_newest_or_private_tasks() {
    let data = scratch();
    for (ts, id, scope) in [
        (1, "older", "room"),
        (2, "newest-room", "room"),
        (3, "private", "dm"),
    ] {
        crate::agent::archive::append_job_context(
            &data,
            ts,
            id,
            "alice",
            "coder",
            "blocked",
            id,
            "missing address",
            "",
            1,
            "task",
            scope,
        );
    }
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    bob.send(&ClientMsg::Say {
        text: "someone else's update".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    assert!(!saw_job(&mut runner).await);
    alice
        .send(&ClientMsg::Dm {
            to: "coder".into(),
            text: "private update".into(),
            ask: false,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut runner).await);
    alice
        .send(&ClientMsg::Say {
            text: "new address".into(),
            ask: true,
            runner: Some("coder".into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job {
        job_id,
        text,
        transcript,
        ..
    } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(text, "new address");
    let state = task_state(&transcript);
    let ids: Vec<_> = state["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["newest-room", "older"]);
    assert!(!state.to_string().contains("private"));
    assert!(!saw_job(&mut runner).await);
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(job_id),
            limit: 1,
        },
    );
    assert!(rows[0].parent.is_empty());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn dispatch_resumes_only_explicitly_identified_pending_tasks_with_the_loop_enabled() {
    let data = scratch();
    crate::agent::archive::append_job_context(
        &data,
        1,
        "prior",
        "alice",
        "coder",
        "blocked",
        "original acceptance",
        "missing address",
        "",
        1,
        "task",
        "room",
    );
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::edit(hub.addr, "coder").await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ghost = Conn::ghost(hub.addr).await;
    until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for (loop_on, linked) in [(false, false), (true, false), (true, true)] {
        ghost
            .send(&ClientMsg::Assign {
                text: if linked {
                    "prior new address"
                } else {
                    "new address"
                }
                .into(),
                runner: Some("coder".into()),
                from: Some("alice".into()),
                to: None,
                loop_on: Some(loop_on),
                loop_max: None,
            })
            .await;
        let ServerMsg::Job {
            mut job_id, text, ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        if linked {
            let progress = crate::jobs::task::load(&data, "prior")
                .unwrap()
                .iteration
                .unwrap();
            assert_eq!(progress.current, 2);
            assert_eq!(progress.total, None);
            assert!(text.contains("original acceptance"), "{text}");
            assert!(text.contains("missing address"), "{text}");
            assert!(text.contains("new address"), "{text}");
            runner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Done,
                    text: "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"verify\"}".into(),
                })
                .await;
            let ServerMsg::Job {
                job_id: next, text, ..
            } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(text.contains("original acceptance"), "{text}");
            assert!(text.contains("new address"), "{text}");
            assert!(!text.contains("未完成 task"), "{text}");
            job_id = next;
        } else {
            assert_eq!(text, "new address");
        }
        let verified = linked.then(|| record_verification(&data, &job_id, "coder"));
        runner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: if let Some(verified) = verified {
                    verified
                } else if loop_on {
                    "RUMI_LOOP {\"decision\":\"done\"}".into()
                } else {
                    "plain reply".into()
                },
            })
            .await;
        until(&mut ghost, |m| {
            matches!(
                m,
                ServerMsg::Prog {
                    phase: Phase::Done,
                    ..
                }
            )
        })
        .await;
    }
    assert!(crate::jobs::pending_tasks(&data, Some("alice")).is_empty());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_scheduling_input_update_and_order_are_published_over_the_wire() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |m| matches!(m, ServerMsg::Tasks { .. })).await;
    for (text, priority) in [("active", 0), ("first", 3), ("second", 0)] {
        alice
            .send(&ClientMsg::Task {
                text: text.into(),
                runner: "worker".into(),
                to: None,
                priority,
                resources: vec!["project".into()],
                depends_on: Vec::new(),
            })
            .await;
    }
    let ServerMsg::Tasks { tasks, .. } = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Tasks { tasks, .. } if tasks.len() == 3),
    )
    .await
    else {
        unreachable!()
    };
    let first = tasks
        .iter()
        .find(|t| t.title == "first")
        .unwrap()
        .id
        .clone();
    let second = tasks
        .iter()
        .find(|t| t.title == "second")
        .unwrap()
        .id
        .clone();
    let active = tasks
        .iter()
        .find(|t| t.title == "active")
        .unwrap()
        .id
        .clone();
    alice
        .send(&ClientMsg::TaskUpdate {
            id: second.clone(),
            priority: Some(20),
            resources: None,
            depends_on: None,
            from: None,
        })
        .await;
    let ServerMsg::Tasks { tasks, .. } = until(&mut alice, |m| {
        matches!(m, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|t| t.id == second && t.priority == 20))
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(
        tasks.iter().find(|t| t.id == second).unwrap().queue_order,
        1
    );
    assert_eq!(tasks.iter().find(|t| t.id == first).unwrap().queue_order, 2);
    assert_eq!(
        tasks.iter().find(|t| t.id == second).unwrap().resources,
        ["project"]
    );
    assert_eq!(
        tasks.iter().find(|t| t.id == active).unwrap().status,
        "inflight"
    );
    let mut ghost = Conn::ghost(hub.addr).await;
    until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    ghost
        .send(&ClientMsg::TaskUpdate {
            id: second.clone(),
            priority: Some(30),
            resources: None,
            depends_on: None,
            from: Some("alice".into()),
        })
        .await;
    until(
        &mut ghost,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("调度信息已更新")),
    )
    .await;
    assert_eq!(
        crate::jobs::task::load(&data, &second).unwrap().priority,
        30
    );
    hub.shutdown().await;
    drop((alice, worker, ghost));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn task_dependencies_submit_update_clear_and_cli_use_the_same_contract() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |m| matches!(m, ServerMsg::Tasks { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "upstream".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: vec!["device:fixture".into()],
            depends_on: vec![],
        })
        .await;
    let ServerMsg::Tasks { tasks, .. } = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Tasks { tasks, .. } if tasks.len() == 1),
    )
    .await
    else {
        unreachable!()
    };
    let upstream = tasks[0].id.clone();
    alice
        .send(&ClientMsg::Task {
            text: "dependent".into(),
            runner: "worker".into(),
            to: None,
            priority: 10,
            resources: vec![],
            depends_on: vec![upstream.clone()],
        })
        .await;
    let ServerMsg::Tasks { tasks, .. } = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Tasks { tasks, .. } if tasks.len() == 2),
    )
    .await
    else {
        unreachable!()
    };
    let dependent = tasks.iter().find(|task| task.id != upstream).unwrap();
    assert_eq!(dependent.depends_on, [upstream.clone()]);
    assert_eq!(dependent.status, "queued");
    let id = dependent.id.clone();
    alice
        .send(&ClientMsg::Task {
            text: "must not create a task".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: vec![],
            depends_on: vec!["missing".into()],
        })
        .await;
    until(
        &mut alice,
        |m| matches!(m, ServerMsg::Err { message } if message.contains("完整任务")),
    )
    .await;
    assert_eq!(crate::jobs::task::list(&data).len(), 2);

    alice
        .send(&ClientMsg::TaskUpdate {
            id: id.clone(),
            priority: None,
            resources: None,
            depends_on: Some(vec![]),
            from: None,
        })
        .await;
    until(&mut alice, |m| {
        matches!(m, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.id == id && task.depends_on.is_empty()
            && task.status == "inflight"))
    })
    .await;
    let args: Vec<String> = vec![
        "update".into(),
        id.clone(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        hub.addr.port().to_string(),
        "--from".into(),
        "alice".into(),
        "--depends-on".into(),
        upstream.clone(),
    ];
    assert_eq!(
        crate::task_cli::entry(&args).await,
        1,
        "inflight dependency edits must fail"
    );

    let pause: Vec<String> = vec![
        "pause".into(),
        id.clone(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        hub.addr.port().to_string(),
        "--from".into(),
        "alice".into(),
    ];
    assert_eq!(crate::task_cli::entry(&pause).await, 0);
    assert_eq!(
        crate::task_cli::entry(&args).await,
        1,
        "pause must await cancellation acknowledgement"
    );
    until(
        &mut worker,
        |m| matches!(m, ServerMsg::Cancel { job_id } if job_id == &id),
    )
    .await;
    worker
        .send(&ClientMsg::Prog {
            job_id: id.clone(),
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Error,
            text: STOPPED.into(),
        })
        .await;
    until(&mut alice, |m| {
        matches!(m, ServerMsg::Prog { job_id, phase: Phase::Error, .. }
        if job_id == &id)
    })
    .await;
    assert_eq!(crate::task_cli::entry(&args).await, 0);
    assert_eq!(
        crate::jobs::task::load(&data, &id).unwrap().depends_on,
        [upstream]
    );
    let mut clear = args[..args.len() - 2].to_vec();
    clear.push("--clear-depends-on".into());
    assert_eq!(crate::task_cli::entry(&clear).await, 0);
    assert!(crate::jobs::task::load(&data, &id)
        .unwrap()
        .depends_on
        .is_empty());
    let mut invalid = clear;
    invalid.pop();
    invalid.extend(["--depends-on".into(), "missing".into()]);
    assert_eq!(crate::task_cli::entry(&invalid).await, 1);
    assert!(crate::jobs::task::load(&data, &id)
        .unwrap()
        .depends_on
        .is_empty());
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn clear_prevents_old_room_tasks_from_waking_without_touching_private_tasks() {
    let data = scratch();
    for (id, scope) in [("room-task", "room"), ("private-task", "dm")] {
        crate::agent::archive::append_job_context(
            &data,
            1,
            id,
            "alice",
            "coder",
            "blocked",
            "original acceptance",
            "missing address",
            "",
            4,
            "task",
            scope,
        );
    }
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::edit(hub.addr, "coder").await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker.send(&ClientMsg::Clear { to: None }).await;
    until(&mut asker, |m| matches!(m, ServerMsg::Cleared { .. })).await;
    asker
        .send(&ClientMsg::Say {
            text: "new address".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    assert!(!saw_job(&mut runner).await);
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: None,
            limit: 10,
        },
    );
    let room = rows.iter().find(|row| row.id == "room-task").unwrap();
    assert_eq!(room.phase, "cleared");
    assert_eq!(room.from, "alice");
    assert_eq!(room.runner, "coder");
    assert_eq!(room.task, "original acceptance");
    let private = rows.iter().find(|row| row.id == "private-task").unwrap();
    assert_eq!(private.phase, "blocked");
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn room_job_hits_sender_only() {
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
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    match job {
        ServerMsg::Job { asker, text, .. } => {
            assert_eq!(asker, "alice");
            assert_eq!(text, "hi");
        }
        _ => unreachable!(),
    }
    let msg = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
    assert!(matches!(msg, ServerMsg::Msg { from, text, .. } if from == "alice" && text == "hi"));
    let late = timeout(Duration::from_millis(200), b.recv()).await;
    assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
    hub.shutdown().await;
}

#[tokio::test]
async fn dm_job_hits_target() {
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
    let job = until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await;
    match job {
        ServerMsg::Job {
            asker, scope, text, ..
        } => {
            assert_eq!(asker, "alice");
            assert_eq!(scope, Scope::Dm);
            assert_eq!(text, "看一下");
        }
        _ => unreachable!(),
    }
    let for_a = timeout(Duration::from_millis(250), async {
        loop {
            let msg = a.recv().await;
            if matches!(msg, ServerMsg::Job { .. }) {
                return true;
            }
        }
    })
    .await;
    assert!(for_a.is_err());
    hub.shutdown().await;
}

#[tokio::test]
async fn room_agent_relay_reaches_target_and_publishes_reply_without_looping() {
    for streamed in [false, true] {
        let data = scratch();
        write_duty(&data, "max-aide", "回复已收到");
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut owner = Conn::edit(hub.addr, "mac").await;
        until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        owner
            .send(&ClientMsg::Mount {
                name: "max-aide".into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
        until(&mut owner, |m| {
            matches!(m, ServerMsg::Presence { agents, .. }
                if agents.iter().any(|name| name == "max-aide"))
        })
        .await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: "测试消息链路".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { job_id, .. } =
            until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let message = " @max-aide，链路测试：收到请回复「已收到」。";
        if streamed {
            owner
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Replace,
                    text: message.into(),
                })
                .await;
            assert!(!saw_job(&mut owner).await);
        }
        owner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Done,
                text: if streamed { "" } else { message }.into(),
            })
            .await;
        let ServerMsg::Job {
            job_id,
            asker: source,
            voice,
            text,
            edit,
            rumi,
            transcript,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(source, RUMI);
        assert_eq!(voice, "max-aide");
        assert_eq!(text, "链路测试：收到请回复「已收到」。");
        assert!(!edit && !rumi);
        assert!(transcript
            .iter()
            .any(|line| line.text.trim() == message.trim()));
        let source_notice = until(&mut asker, |m| {
            matches!(m, ServerMsg::Sys { text, .. }
                if text == "从 rumi-bot 收到：链路测试：收到请回复「已收到」。")
        })
        .await;
        assert!(matches!(source_notice, ServerMsg::Sys { .. }));
        owner
            .send(&ClientMsg::Prog {
                job_id,
                scope: Scope::Room,
                asker: source,
                to: None,
                phase: Phase::Done,
                text: "@rumi，已收到".into(),
            })
            .await;
        until(&mut asker, |m| {
            matches!(m, ServerMsg::Prog {
                runner, phase: Phase::Done, text, ..
            } if runner == "max-aide" && text == "@rumi，已收到")
        })
        .await;
        until(&mut asker, |m| {
            matches!(m, ServerMsg::Sys { text, .. }
                if text.contains("同一链路不重复调用"))
        })
        .await;
        assert!(!saw_job(&mut owner).await);
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn startup_failure_does_not_retry_or_promote_a_question_to_a_task() {
    for delivery in [false, true] {
        let data = scratch();
        if delivery {
            write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
        }
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
        until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
        let mut asker = Conn::join(hub.addr, "alice").await;
        until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
        asker
            .send(&ClientMsg::Say {
                text: if delivery {
                    "完成并验收，不得发布"
                } else {
                    "hey"
                }
                .into(),
                ask: true,
                runner: Some("coder".into()),
                id: String::new(),
            })
            .await;
        let ServerMsg::Job { mut job_id, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        if delivery {
            result(
                &mut runner,
                &job_id,
                "尚未验收\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"只读复验\"}",
            )
            .await;
            let ServerMsg::Job { job_id: next, .. } =
                until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            job_id = next;
        }
        let error = format!(
            "{}copilot 启动超时{}",
            crate::agent::copilot::STARTUP_FAILED,
            if delivery {
                "\nRUMI_LOOP {\"decision\":\"done\"}"
            } else {
                ""
            }
        );
        runner
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Error,
                text: error.clone(),
            })
            .await;
        until(&mut asker, |m| matches!(m, ServerMsg::Prog { job_id: id, phase: Phase::Error, .. } if id == &job_id)).await;
        assert!(!saw_job(&mut runner).await);
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(job_id),
                limit: 1,
            },
        );
        assert_eq!(rows[0].phase, "error");
        assert_eq!(rows[0].result, error);
        assert_eq!(rows[0].kind, if delivery { "task" } else { "" });
        assert_eq!(rows[0].iter, if delivery { 2 } else { 1 });
        assert!(rows[0].task.contains(if delivery {
            "完成并验收，不得发布"
        } else {
            "hey"
        }));
        assert_eq!(
            crate::jobs::pending_tasks(&data, Some("alice")).len(),
            usize::from(delivery)
        );
        if delivery {
            let mut owner = Conn::edit(hub.addr, "mac").await;
            until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
            let ServerMsg::Job {
                job_id: review_id,
                text,
                review,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(review);
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["status"], "error");
            assert!(event["goal"]
                .as_str()
                .unwrap()
                .starts_with("完成并验收，不得发布"));
            assert_eq!(event["result"], error);
            owner
                .send(&ClientMsg::Prog {
                    job_id: review_id.clone(),
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Error,
                    text: error.clone(),
                })
                .await;
            until(&mut asker, |m| matches!(m, ServerMsg::Prog { job_id, phase: Phase::Error, .. } if job_id == &review_id)).await;
            assert!(!saw_job(&mut owner).await);
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(review_id),
                    limit: 1,
                },
            );
            assert_eq!(rows[0].phase, "error");
            assert!(rows[0].task.contains("完成并验收，不得发布"));
            assert_eq!(crate::jobs::pending_tasks(&data, Some("alice")).len(), 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn iteration_legacy_blocked_task_control_restores_persisted_progress() {
    use crate::protocol::{TaskAction, TaskIteration, TaskStep};
    for action in [TaskAction::Start, TaskAction::Resume] {
        for progress in [
            None,
            Some(TaskIteration {
                current: 4,
                total: None,
                budget: 4,
            }),
            Some(TaskIteration {
                current: 40,
                total: Some(6),
                budget: 4,
            }),
        ] {
            let data = scratch();
            let reason = "已到迭代上限（4），不再自动继续。";
            let current = progress.map_or(4, |p| p.current);
            crate::agent::archive::append_job_context(
                &data,
                1,
                "legacy-blocked",
                "alice",
                "worker",
                "blocked",
                "原目标",
                reason,
                "",
                current,
                "task",
                "room",
            );
            let before = crate::jobs::task::TaskRecord {
                id: "legacy-blocked".into(),
                goal: "原目标".into(),
                title: "原目标".into(),
                runner: "worker".into(),
                scope: "room".into(),
                source: crate::jobs::task::TaskSource {
                    from: "alice".into(),
                    ..Default::default()
                },
                status: crate::jobs::task::TaskStatus::Blocked,
                result: reason.into(),
                iteration: progress,
                jobs: vec!["legacy-blocked".into()],
                cursor: 2,
                steps: vec![
                    TaskStep {
                        n: 1,
                        title: "已完成".into(),
                        status: crate::protocol::StepStatus::Done,
                        ..Default::default()
                    },
                    TaskStep {
                        n: 2,
                        title: "待完成".into(),
                        ..Default::default()
                    },
                ],
                checkpoint: crate::agent::job_loop::Checkpoint {
                    acceptance: "原验收".into(),
                    pending: vec!["尚未完成".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            crate::jobs::task::save(&data, &before).unwrap();
            let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                .await
                .unwrap();
            let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
            until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
            let mut alice = Conn::join(hub.addr, "alice").await;
            until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
            alice.send(&ClientMsg::Tasks).await;
            let ServerMsg::Tasks { tasks, .. } =
                until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await
            else {
                unreachable!()
            };
            let task = tasks.iter().find(|task| task.id == before.id).unwrap();
            assert_eq!(task.status, "blocked");
            alice
                .send(&ClientMsg::TaskControl {
                    id: task.id.clone(),
                    action,
                    from: None,
                })
                .await;
            let ServerMsg::Job {
                job_id,
                transcript,
                text,
                ..
            } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            let expected = TaskIteration {
                current: current + 1,
                total: progress.and_then(|p| p.total),
                budget: 4,
            };
            assert_eq!(
                task_state(&transcript)["iteration"],
                serde_json::to_value(expected).unwrap()
            );
            assert!(text.contains("从第 2 步开始"));
            let resumed = crate::jobs::task::load(&data, &before.id).unwrap();
            assert_eq!(resumed.steps, before.steps);
            assert_eq!(resumed.cursor, before.cursor);
            assert_eq!(resumed.checkpoint, before.checkpoint);
            assert_eq!(resumed.iteration, Some(expected));
            result(&mut worker, &job_id,
                r#"未完成
RUMI_LOOP {"decision":"continue","task":"下一片","checkpoint":{"acceptance":"原验收","pending":["尚未完成"]}}"#,
            ).await;
            let ServerMsg::Job { transcript, .. } =
                until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert_eq!(task_state(&transcript)["iteration"]["current"], current + 2);
            let continued = crate::jobs::task::load(&data, &before.id).unwrap();
            assert_ne!(continued.status, crate::jobs::task::TaskStatus::Done);
            assert_eq!(continued.iteration.unwrap().total, expected.total);
            assert_eq!(continued.checkpoint.pending, ["尚未完成"]);
            hub.shutdown().await;
            drop((alice, worker));
            std::fs::remove_dir_all(data).unwrap();
        }
    }
}

#[tokio::test]
async fn iteration_plans_and_legacy_budgets_do_not_limit_continuation_or_recovery() {
    for total in [Some(6), None] {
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
                text: "逐片实施并验证".into(),
                runner: "worker".into(),
                to: None,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
            })
            .await;
        let ServerMsg::Job {
            mut job_id,
            transcript,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(
            task_state(&transcript)["iteration"],
            serde_json::json!({"current":1,"total":null,"budget":4})
        );
        let root = job_id.clone();
        let rounds = 34;
        for current in 1..=rounds {
            until(&mut alice, |msg| {
                matches!(msg, ServerMsg::Tasks { tasks, .. }
                if tasks.iter().any(|task| task.id == root && task.status == "inflight"
                    && task.iteration.is_some_and(|p| p.current == current)))
            })
            .await;
            let plan = if current == 1 {
                total
                    .map(|n| format!(",\"iteration\":{{\"total\":{n}}}"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            result(&mut worker, &job_id, &format!(
                "尚未验收\nRUMI_LOOP {{\"decision\":\"continue\",\"task\":\"实施下一片\"{plan},\"checkpoint\":{{\"acceptance\":\"片段{current}\",\"pending\":[\"业务未完成\"],\"evidence\":[\"slice-{current}.json\"]}}}}"
            )).await;
            {
                let ServerMsg::Job {
                    job_id: next,
                    transcript,
                    ..
                } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
                else {
                    unreachable!()
                };
                let progress = crate::protocol::TaskIteration {
                    current: current + 1,
                    total,
                    budget: 4,
                };
                assert_eq!(
                    task_state(&transcript)["iteration"],
                    serde_json::to_value(progress).unwrap()
                );
                let record = crate::jobs::task::load(&data, &root).unwrap();
                assert_eq!(record.iteration, Some(progress));
                assert_eq!(record.checkpoint.acceptance, format!("片段{current}"));
                job_id = next;
            }
        }
        result(
            &mut worker,
            &job_id,
            r#"RUMI_LOOP {"decision":"blocked","reason":"请选择只改桌面还是同时改核心"}"#,
        )
        .await;
        until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Tasks { tasks, .. }
            if tasks.iter().any(|task| task.id == root && task.status == "blocked"))
        })
        .await;
        let record = crate::jobs::task::load(&data, &root).unwrap();
        assert_eq!(record.iteration.unwrap().current, rounds + 1);
        assert_eq!(record.iteration.unwrap().total, total);
        assert_eq!(record.checkpoint.acceptance, format!("片段{rounds}"));
        assert_eq!(record.status, crate::jobs::task::TaskStatus::Blocked);
        assert!(record.pending.is_empty());
        hub.inner
            .lock()
            .await
            .control_task("alice", &root, crate::protocol::TaskAction::Resume)
            .unwrap();
        let ServerMsg::Job {
            job_id: resumed,
            text,
            transcript,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(task_state(&transcript)["iteration"]["current"], rounds + 2);
        assert!(text.contains("slice-34.json"));
        result(&mut worker, &resumed,
            r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"technical","reason":"Missing sessionId in tool bridge"}"#).await;
        let ServerMsg::Job {
            job_id: recovered,
            text,
            transcript,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(task_state(&transcript)["iteration"]["current"], rounds + 3);
        assert!(text.contains("Missing sessionId"));
        assert!(text.contains("两次") && text.contains("副作用未知不得盲目重放"));
        let verified = record_verification(&data, &recovered, "worker");
        result(&mut worker, &recovered, &verified).await;
        until(&mut alice, |msg| {
            matches!(msg, ServerMsg::Tasks { tasks, .. }
            if tasks.iter().any(|task| task.id == root && task.status == "done"))
        })
        .await;
        assert!(!saw_job(&mut worker).await);
        hub.shutdown().await;
        drop((alice, worker));
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn iteration_plan_cannot_expand_on_later_round() {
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
            text: "固定计划".into(),
            runner: "worker".into(),
            to: None,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id: root, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    result(
        &mut worker,
        &root,
        r#"未完成
RUMI_LOOP {"decision":"continue","task":"实施","iteration":{"total":6}}"#,
    )
    .await;
    let ServerMsg::Job { job_id: next, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.iteration.is_some_and(|p| p.current == 2)))
    })
    .await;
    result(
        &mut worker,
        &next,
        r#"未完成
RUMI_LOOP {"decision":"continue","task":"实施","iteration":{"total":7}}"#,
    )
    .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.status == "blocked"))
    })
    .await;
    let record = crate::jobs::task::load(&data, &root).unwrap();
    assert_eq!(record.iteration.unwrap().total, Some(6));
    assert!(record.result.contains("总数已固定"));
    assert!(!saw_job(&mut worker).await);
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn iteration_plan_and_checkpoint_survive_durable_pause_and_pending_restore() {
    use crate::jobs::task::{self, TaskStatus};
    for queued in [false, true] {
        let data = scratch();
        crate::agent::archive::append_job_context(
            &data,
            1,
            "iteration-root",
            "alice",
            "worker",
            "paused",
            "逐片实施",
            "未完成",
            "",
            40,
            "managed_task",
            "room",
        );
        let mut record = task::on_job(
            &data,
            &task::JobEvent {
                id: "iteration-root",
                from: "alice",
                runner: "worker",
                phase: "paused",
                text: "逐片实施",
                result: "未完成",
                kind: "managed_task",
                scope: "room",
                ts: 1,
                ..Default::default()
            },
        )
        .unwrap();
        record.iteration = Some(crate::protocol::TaskIteration {
            current: 40,
            total: Some(6),
            budget: 4,
        });
        record.checkpoint.acceptance = "验收剩余片段".into();
        record.checkpoint.evidence = vec!["persisted-slice.json".into()];
        record.status = if queued {
            TaskStatus::Queued
        } else {
            TaskStatus::Paused
        };
        if queued {
            record.pending.push(task::PendingContinuation {
                parent: record.id.clone(),
                runner: "worker".into(),
                text: "继续第四十一片".into(),
                iter: 41,
                loop_on: true,
                loop_max: 4,
                loop_total: Some(6),
                ..Default::default()
            });
        }
        task::save(&data, &record).unwrap();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
        until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
        if !queued {
            worker.send(&ClientMsg::Tasks).await;
            until(&mut worker, |msg| matches!(msg, ServerMsg::Tasks { .. })).await;
            hub.inner
                .lock()
                .await
                .control_task("alice", &record.id, crate::protocol::TaskAction::Resume)
                .unwrap();
        }
        let ServerMsg::Job {
            job_id,
            text,
            transcript,
            ..
        } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        let current = if queued { 41 } else { 40 };
        assert_eq!(
            task_state(&transcript)["iteration"],
            serde_json::json!({"current":current,"total":6,"budget":4})
        );
        if !queued {
            assert!(text.contains("persisted-slice.json"), "{text}");
            assert!(text.contains("验收剩余片段"), "{text}");
        }
        let restored = task::load(&data, &record.id).unwrap();
        assert_eq!(restored.iteration.unwrap().current, current);
        assert_eq!(restored.checkpoint, record.checkpoint);
        assert_eq!(
            task_state(&transcript)["checkpoint"],
            serde_json::to_value(&record.checkpoint).unwrap()
        );
        assert!(restored.pending.is_empty());
        assert_eq!(task::owner(&data, &job_id), Some(record.id.clone()));
        assert!(!saw_job(&mut worker).await);
        hub.shutdown().await;
        drop(worker);
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn iteration_reconnect_replays_beyond_legacy_budget_and_plan_without_incrementing() {
    let data = scratch();
    crate::agent::archive::append_job_context(
        &data,
        1,
        "interrupted-root",
        "alice",
        "worker",
        "error",
        "原目标与验收",
        "断线取消",
        "",
        40,
        "task",
        "room",
    );
    let mut record = crate::jobs::task::on_job(
        &data,
        &crate::jobs::task::JobEvent {
            id: "interrupted-root",
            from: "alice",
            runner: "worker",
            phase: "error",
            text: "原目标与验收",
            result: "断线取消",
            kind: "task",
            scope: "room",
            ts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    record.iteration = Some(crate::protocol::TaskIteration {
        current: 40,
        total: Some(6),
        budget: 4,
    });
    record.checkpoint.acceptance = "验证断点恢复".into();
    crate::jobs::task::save(&data, &record).unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    assert!(
        !saw_job(&mut worker).await,
        "legacy blocked work must not auto-resume"
    );
    hub.inner
        .lock()
        .await
        .retry_job("worker", "alice", &record.id, Vec::new())
        .unwrap();
    let ServerMsg::Job {
        job_id,
        text,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(
        task_state(&transcript)["iteration"],
        serde_json::json!({"current":40,"total":6,"budget":4})
    );
    assert!(text.contains("验证断点恢复"));
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(job_id.clone()),
            limit: 1,
        },
    );
    assert_eq!(rows[0].parent, record.id);
    assert_eq!(rows[0].iter, 40);
    assert_eq!(crate::jobs::task::owner(&data, &job_id), Some(record.id));
    hub.shutdown().await;
    drop(worker);
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn loop_continuations_keep_long_goal_and_only_the_latest_checkpoint() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::enter(hub.addr, "coder", true, false).await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ghost = Conn::ghost(hub.addr).await;
    until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let goal = format!(
        "修登录：{}\n验收：线上读回一致，不得改付款。",
        "要求；".repeat(300)
    );
    ghost
        .send(&ClientMsg::Assign {
            text: goal.clone(),
            runner: Some("coder".into()),
            from: Some("alice".into()),
            to: None,
            loop_on: Some(true),
            loop_max: Some(4),
        })
        .await;
    let ServerMsg::Job { mut job_id, .. } =
        until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    let root = job_id.clone();
    for iter in 2..=4 {
        let relation = if iter > 2 {
            format!(",\"task_id\":\"{root}\"")
        } else {
            String::new()
        };
        runner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "alice".into(),
                    to: None,
                    phase: Phase::Done,
                    text: format!(
                        "不要重复搬运这段长结果\nRUMI_LOOP {{\"decision\":\"continue\",\"task\":\"步骤{iter}\",\"checkpoint\":{{\"verified\":[\"事实{iter}\"],\"pending\":[\"线上复验\"],\"evidence\":[\"evidence-{iter}.json\"]}}{relation}}}"
                    ),
                })
                .await;
        let ServerMsg::Job {
            job_id: next,
            text,
            transcript,
            ..
        } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(text.contains(&goal), "{text}");
        assert_eq!(text.matches("原任务：").count(), 1, "{text}");
        assert_eq!(text.matches("闭环继续").count(), 1, "{text}");
        assert!(text.contains(&format!("事实{iter}")), "{text}");
        assert!(text.contains(&format!("evidence-{iter}.json")), "{text}");
        assert!(!text.contains("长结果"), "{text}");
        assert!(task_state(&transcript)["goal"]
            .as_str()
            .unwrap()
            .contains(&goal));
        assert_eq!(task_state(&transcript)["goal"], goal);
        assert!(text.contains(&format!("步骤{iter}")));
        if iter > 2 {
            assert!(!text.contains(&format!("evidence-{}.json", iter - 1)));
        }
        job_id = next;
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn loop_continues_and_hands_off_beyond_legacy_budget_then_accepts() {
    let data = scratch();
    write_duty(&data, "coder", "改代码");
    write_duty(&data, "scribe", "记一下");
    write_duty(&data, "verifier", "最终验收");
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::enter(hub.addr, "alice", true, false).await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for name in ["coder", "scribe", "verifier"] {
        owner
            .send(&ClientMsg::Mount {
                name: name.into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
    }
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "verifier")),
    )
    .await;
    let mut ghost = Conn::ghost(hub.addr).await;
    until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    ghost
        .send(&ClientMsg::Assign {
            text: "修登录".into(),
            runner: Some("coder".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: Some(true),
            loop_max: Some(4),
        })
        .await;
    let ServerMsg::Job {
        job_id: first,
        voice,
        text,
        ..
    } = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
    )
    .await
    else {
        unreachable!()
    };
    assert_eq!(voice, "coder");
    assert_eq!(text, "修登录");
    owner
        .send(&ClientMsg::Prog {
            job_id: first.clone(),
            scope: Scope::Room,
            asker: "Grok Bot".into(),
            to: None,
            phase: Phase::Done,
            text: "还差测试\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}".into(),
        })
        .await;
    let ServerMsg::Job {
        job_id: second,
        voice,
        text,
        ..
    } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(voice, "coder");
    assert_ne!(second, first);
    assert!(text.contains("闭环继续"), "{text}");
    assert!(text.contains("第 2 次"), "{text}");
    assert!(text.contains("补测试"), "{text}");
    owner
        .send(&ClientMsg::Prog {
            job_id: second.clone(),
            scope: Scope::Room,
            asker: "Grok Bot".into(),
            to: None,
            phase: Phase::Done,
            text: "RUMI_LOOP {\"decision\":\"handoff\",\"to\":\"scribe\",\"task\":\"把结论记下\"}"
                .into(),
        })
        .await;
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.starts_with("从 coder 收到：")),
    )
    .await;
    let ServerMsg::Job {
        job_id: scribe,
        voice: _,
        text,
        asker,
        ..
    } = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "scribe"),
    )
    .await
    else {
        unreachable!()
    };
    assert_eq!(asker, "coder");
    assert!(text.starts_with("把结论记下\n\n---\n来源任务："), "{text}");
    assert!(text.contains(&format!("rumi jobs show {second}")), "{text}");
    owner
        .send(&ClientMsg::Prog {
            job_id: scribe.clone(),
            scope: Scope::Room,
            asker: "coder".into(),
            to: None,
            phase: Phase::Done,
            text: "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"再写一句\"}".into(),
        })
        .await;
    let ServerMsg::Job {
        job_id: scribe2,
        voice,
        text,
        ..
    } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(voice, "scribe");
    assert_ne!(scribe2, scribe);
    assert!(text.contains("第 4 次"), "{text}");
    assert!(text.contains("原任务：\n修登录"), "{text}");
    assert!(!text.contains("原任务：\n把结论记下"), "{text}");
    owner
        .send(&ClientMsg::Prog {
            job_id: scribe2.clone(),
            scope: Scope::Room,
            asker: "coder".into(),
            to: None,
            phase: Phase::Done,
            text: "RUMI_LOOP {\"decision\":\"handoff\",\"to\":\"verifier\",\"task\":\"最终验收\"}"
                .into(),
        })
        .await;
    let ServerMsg::Job {
        job_id: final_job,
        voice,
        transcript,
        ..
    } = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "verifier"),
    )
    .await
    else {
        unreachable!()
    };
    assert_eq!(voice, "verifier");
    assert_eq!(task_state(&transcript)["iteration"]["current"], 5);
    let verified = record_verification(&data, &final_job, "verifier");
    owner
        .send(&ClientMsg::Prog {
            job_id: final_job.clone(),
            scope: Scope::Room,
            asker: "scribe".into(),
            to: None,
            phase: Phase::Done,
            text: format!("验收通过\n{verified}"),
        })
        .await;
    until(
        &mut owner,
        |m| matches!(m, ServerMsg::Prog { job_id, phase: Phase::Done, .. } if job_id == &final_job),
    )
    .await;
    assert!(!saw_job(&mut owner).await);
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: None,
            limit: 20,
        },
    );
    let by_id = |id: &str| rows.iter().find(|row| row.id == id).unwrap().clone();
    let parent = by_id(&first);
    assert_eq!(parent.phase, "continue");
    assert_eq!(parent.task, "修登录");
    let mid = by_id(&second);
    assert_eq!(mid.phase, "handoff");
    assert_eq!(mid.parent, first);
    assert_eq!(mid.iter, 2);
    let child = by_id(&scribe);
    assert_eq!(child.parent, second);
    assert_eq!(child.phase, "continue");
    assert_eq!(child.iter, 3);
    assert_eq!(child.from, "coder");
    assert_eq!(child.runner, "scribe");
    let last = by_id(&scribe2);
    assert_eq!(last.phase, "handoff");
    assert_eq!(last.iter, 4);
    let accepted = by_id(&final_job);
    assert_eq!(accepted.phase, "accepted");
    assert_eq!(accepted.iter, 5);
    assert_eq!(accepted.parent, scribe2);
    hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn room_agent_relay_ignores_non_addresses_errors_and_dms() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::enter(hub.addr, "bob", true, false).await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for (scope, phase, answer) in [
        (Scope::Room, Phase::Done, "示例 @rumi 内容"),
        (Scope::Room, Phase::Done, "@rumi-extra 内容"),
        (Scope::Room, Phase::Done, "@rumi，"),
        (Scope::Room, Phase::Done, "@bob 自己"),
        (Scope::Room, Phase::Error, "@rumi 错误"),
        (Scope::Dm, Phase::Done, "@rumi 私信"),
    ] {
        asker
            .send(&if scope == Scope::Room {
                ClientMsg::Say {
                    text: "test".into(),
                    ask: true,
                    runner: Some("bob".into()),
                    id: String::new(),
                }
            } else {
                ClientMsg::Dm {
                    to: "bob".into(),
                    text: "test".into(),
                    ask: true,
                    id: String::new(),
                }
            })
            .await;
        let ServerMsg::Job { job_id, to, .. } =
            until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        runner
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope,
                asker: "alice".into(),
                to: to.clone(),
                phase,
                text: answer.into(),
            })
            .await;
        until(&mut asker, |m| {
            matches!(m, ServerMsg::Prog { job_id: id, phase: p, .. }
                if id == &job_id && *p == phase)
        })
        .await;
        if phase == Phase::Error {
            // 失败会再开一棒，但不会把正文里的 @ 当成交接。
            let ServerMsg::Job {
                job_id: again,
                text,
                voice,
                ..
            } = until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert_ne!(again, job_id);
            assert!(text.contains("闭环继续"), "{text}");
            assert!(voice.is_empty(), "{voice}");
            let verified = record_verification(&data, &again, "bob");
            runner
                .send(&ClientMsg::Prog {
                    job_id: again,
                    scope,
                    asker: "alice".into(),
                    to,
                    phase: Phase::Done,
                    text: verified,
                })
                .await;
            until(&mut asker, |m| {
                matches!(
                    m,
                    ServerMsg::Prog {
                        phase: Phase::Done,
                        ..
                    }
                )
            })
            .await;
            assert!(!saw_job(&mut runner).await, "{answer}");
        } else {
            assert!(!saw_job(&mut runner).await, "{answer}");
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn room_agent_relay_reports_unavailable_target() {
    let data = scratch();
    let target = "relay-unavailable";
    write_duty(&data, target, "处理交接");
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut runner = Conn::edit(hub.addr, "bob").await;
    until(&mut runner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    runner
        .send(&ClientMsg::Mount {
            name: target.into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    until(&mut runner, |m| {
        matches!(m, ServerMsg::Presence { agents, .. }
            if agents.iter().any(|name| name == target))
    })
    .await;
    let mut asker = Conn::join(hub.addr, "alice").await;
    until(&mut asker, |m| matches!(m, ServerMsg::Ok { .. })).await;
    asker
        .send(&ClientMsg::Say {
            text: "test".into(),
            ask: true,
            runner: Some("bob".into()),
            id: String::new(),
        })
        .await;
    let ServerMsg::Job { job_id, .. } =
        until(&mut runner, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    std::fs::remove_file(data.join("agents").join(format!("{target}.md"))).unwrap();
    runner
        .send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "alice".into(),
            to: None,
            phase: Phase::Done,
            text: format!("@{target} 请处理"),
        })
        .await;
    until(&mut asker, |m| {
        matches!(m, ServerMsg::Sys { text, .. }
            if text.starts_with(&format!("bob → {target} 未派发：")))
    })
    .await;
    assert!(!saw_job(&mut runner).await);
    assert!(!data.join("agents").join(format!("{target}.md")).exists());
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn room_at_runs_on_named_peer() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        text: "看".into(),
        ask: true,
        runner: Some("bob".into()),
        id: String::new(),
    })
    .await;
    let job = until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await;
    match job {
        ServerMsg::Job {
            asker, scope, text, ..
        } => {
            assert_eq!(asker, "alice");
            assert_eq!(scope, Scope::Room);
            assert_eq!(text, "看");
        }
        _ => unreachable!(),
    }
    let late = timeout(Duration::from_millis(200), a.recv()).await;
    assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
    hub.shutdown().await;
}

#[tokio::test]
async fn rumi_mount_and_dispatch_use_the_current_description() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "owner").await;
    let ok = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(ok, ServerMsg::Ok { backends, owned, .. }
            if owned.contains(&RUMI.to_string())
                && backends.iter().any(|b| b.name == RUMI && b.owner == "owner")));
    assert_eq!(crate::agent::backends::load(&data)[RUMI].owner, "owner");

    owner
        .send(&ClientMsg::Mount {
            name: RUMI.into(),
            on: false,
            cwd: None,
            context: None,
        })
        .await;
    let rejected = until(&mut owner, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(rejected, ServerMsg::Err { message } if message.contains("自动挂载")));
    assert_eq!(crate::agent::backends::load(&data)[RUMI].owner, "owner");

    let updated =
        crate::agent::prompt::DEFAULT_AGENT.replace("代表本机用简体中文回复", "CUSTOM_TOOLS");
    std::fs::write(data.join("agents/rumi.md"), &updated).unwrap();
    let mut dispatcher = Conn::ghost(hub.addr).await;
    let ok = until(&mut dispatcher, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(ok, ServerMsg::Ok { agents, .. }
        if agents == vec!["owner", RUMI]));
    dispatcher
        .send(&ClientMsg::Assign {
            text: "hello".into(),
            runner: Some(RUMI.into()),
            from: Some("external".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(
        matches!(job, ServerMsg::Job { rumi: true, edit: false, voice, duty, .. }
            if voice.is_empty() && duty == updated.trim())
    );
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn bot_aliases_share_the_workspace_and_publish_one_answer() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "owner").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut dispatch = Conn::ghost(hub.addr).await;
    until(&mut dispatch, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for alias in [RUMI, "rumi", "copilot"] {
        for external in [false, true] {
            if external {
                dispatch
                    .send(&ClientMsg::Assign {
                        text: "查日志".into(),
                        runner: Some(alias.into()),
                        from: Some("external".into()),
                        to: None,
                        loop_on: None,
                        loop_max: None,
                    })
                    .await;
            } else {
                owner
                    .send(&ClientMsg::Say {
                        text: "查日志".into(),
                        ask: true,
                        runner: Some(alias.into()),
                        id: String::new(),
                    })
                    .await;
            }
            let ServerMsg::Job {
                job_id,
                asker,
                rumi,
                edit,
                voice,
                ..
            } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
            else {
                unreachable!()
            };
            assert!(rumi, "{alias}");
            assert_eq!(edit, !external, "{alias}");
            assert!(voice.is_empty(), "{alias}");
            owner
                .send(&ClientMsg::Prog {
                    job_id: job_id.clone(),
                    scope: Scope::Room,
                    asker,
                    to: None,
                    phase: Phase::Done,
                    text: "查完了".into(),
                })
                .await;
            until(&mut owner, |m| {
                matches!(m, ServerMsg::Prog {
                    job_id: id, runner, phase: Phase::Done, text, ..
                } if id == &job_id && runner == RUMI && text == "查完了")
            })
            .await;
            assert!(timeout(Duration::from_millis(100), owner.recv())
                .await
                .is_err());
        }
    }
    hub.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn rumi_project_link_is_shared_by_edit_and_conversation_dispatch() {
    let root = scratch();
    let data = root.join(".rumi");
    let source = root.join("agents/rumi.md");
    let entry = data.join("agents/rumi.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    std::fs::write(&source, crate::agent::prompt::DEFAULT_AGENT).unwrap();
    std::os::unix::fs::symlink("../../agents/rumi.md", &entry).unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "owner").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut dispatcher = Conn::ghost(hub.addr).await;
    until(&mut dispatcher, |m| matches!(m, ServerMsg::Ok { .. })).await;

    for edit in [false, true] {
        let body = crate::agent::prompt::DEFAULT_AGENT.replace(
            "简短直接",
            if edit {
                "PROJECT_EDIT"
            } else {
                "PROJECT_CONVERSATION"
            },
        );
        std::fs::write(&source, &body).unwrap();
        if edit {
            owner
                .send(&ClientMsg::Say {
                    text: "核对工程".into(),
                    ask: true,
                    runner: Some(RUMI.into()),
                    id: String::new(),
                })
                .await;
        } else {
            dispatcher
                .send(&ClientMsg::Assign {
                    text: "核对会话".into(),
                    runner: Some(RUMI.into()),
                    from: Some("external".into()),
                    to: None,
                    loop_on: None,
                    loop_max: None,
                })
                .await;
        }
        let ServerMsg::Job {
            job_id,
            asker,
            scope,
            rumi,
            edit: actual_edit,
            duty,
            ..
        } = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await
        else {
            unreachable!()
        };
        assert!(rumi);
        assert_eq!(actual_edit, edit);
        assert_eq!(duty, body.trim());
        assert_eq!(crate::agent::prompt::read_agent_from(&data).unwrap(), body);
        owner
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope,
                asker,
                to: None,
                phase: Phase::Done,
                text: "核对完成".into(),
            })
            .await;
        until(&mut owner, |m| {
            matches!(m, ServerMsg::Prog { job_id: id, phase: Phase::Done, .. } if id == &job_id)
        })
        .await;
    }
    assert_eq!(
        std::fs::canonicalize(entry).unwrap(),
        std::fs::canonicalize(source).unwrap()
    );
    hub.shutdown().await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rumi_edit_runs_on_editor_if_granted() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "yong").await;
    let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;

    bob.send(&ClientMsg::Say {
        text: "改一下".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    let held = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    match held {
        ServerMsg::Job {
            asker,
            edit,
            rumi,
            job_id,
            ..
        } => {
            assert_eq!(asker, "bob");
            assert!(rumi);
            assert!(!edit);
            owner
                .send(&ClientMsg::Prog {
                    job_id,
                    scope: Scope::Room,
                    asker: "bob".into(),
                    to: None,
                    phase: Phase::Done,
                    text: "先不改".into(),
                })
                .await;
        }
        _ => unreachable!(),
    }
    let voice = until(&mut bob, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    assert!(matches!(voice, ServerMsg::Prog { runner, .. } if runner == RUMI));

    owner
        .send(&ClientMsg::Grant {
            name: "bob".into(),
            on: true,
        })
        .await;
    let _ = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已授权")),
    )
    .await;

    bob.send(&ClientMsg::Say {
        text: "改一下".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    match job {
        ServerMsg::Job {
            asker,
            text,
            edit,
            rumi,
            ..
        } => {
            assert_eq!(asker, "bob");
            assert_eq!(text, "改一下");
            assert!(edit);
            assert!(rumi);
        }
        _ => unreachable!(),
    }
    let late = timeout(Duration::from_millis(200), bob.recv()).await;
    assert!(late.is_err() || !matches!(late.unwrap(), ServerMsg::Job { .. }));
    hub.shutdown().await;
}

#[tokio::test]
async fn offline_dm_errors() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Dm {
        to: "carol".into(),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let err = until(&mut a, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(err, ServerMsg::Err { message } if message.contains("不在线")));
    hub.shutdown().await;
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
async fn silent_join_stays_out_of_presence_and_skips_leave() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut ada = Conn::join(hub.addr, "ada").await;
    let ok = ada.recv().await;
    assert!(matches!(ok, ServerMsg::Ok { .. }));
    let own = ada.recv().await;
    assert!(matches!(own, ServerMsg::Presence { .. }), "{own:?}");

    let mut ghost = Conn::ghost(hub.addr).await;
    let ok = ghost.recv().await;
    let ServerMsg::Ok {
        name,
        peers,
        devices,
        ..
    } = ok
    else {
        panic!("{ok:?}");
    };
    assert!(name.starts_with('~'), "{name}");
    assert!(!peers.iter().any(|p| p == &name || p == "send"));
    assert!(
        !devices
            .iter()
            .any(|d| d.name == "send" || d.device == "Pixel"),
        "silent join stays out of presence: {devices:?}"
    );

    let mut bob = Conn::join(hub.addr, "bob").await;
    let bob_ok = bob.recv().await;
    let ServerMsg::Ok { peers, .. } = bob_ok else {
        panic!("{bob_ok:?}");
    };
    assert_eq!(peers, vec!["ada".to_string(), "bob".to_string()]);

    let mut saw_enter = false;
    let presence = loop {
        let msg = ada.recv().await;
        match msg {
            ServerMsg::Sys { text, .. } if text.contains(&name) || text.contains("send") => {
                saw_enter = true;
            }
            ServerMsg::Presence { peers, .. } => break peers,
            ServerMsg::Sys { text, .. } if text == "bob 进入" => {}
            other => panic!("unexpected {other:?}"),
        }
    };
    assert!(!saw_enter);
    assert_eq!(presence, vec!["ada".to_string(), "bob".to_string()]);

    drop(ghost);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut cy = Conn::join(hub.addr, "cy").await;
    let cy_ok = cy.recv().await;
    let ServerMsg::Ok { room, peers, .. } = cy_ok else {
        panic!("{cy_ok:?}");
    };
    assert_eq!(
        peers,
        vec!["ada".to_string(), "bob".to_string(), "cy".to_string()]
    );
    assert!(!room.iter().any(|h| matches!(
        h,
        Hist::Sys { text, .. } if text.contains('~') || text.contains("离开")
    )));
    let mut left = false;
    loop {
        let msg = ada.recv().await;
        match msg {
            ServerMsg::Sys { text, .. } if text.contains(&name) || text.contains("离开") => {
                left = true;
            }
            ServerMsg::Presence { peers, .. } => {
                assert_eq!(
                    peers,
                    vec!["ada".to_string(), "bob".to_string(), "cy".to_string()]
                );
                break;
            }
            ServerMsg::Sys { text, .. } if text == "cy 进入" => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(!left, "silent disconnect must not announce leave");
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
    assert_eq!(
            room.iter()
                .filter(|h| matches!(h, Hist::Sys { text, .. } if text.contains("MacBook") && text.contains("进入")))
                .count(),
            1,
            "stable label reconnect must not look like a new person: {room:?}"
        );
    assert!(room.iter().any(|h| matches!(
        h,
        Hist::Sys { text, .. } if text.contains("Pixel") && text.contains("进入")
    )));

    let mut ghost = Conn::ghost(hub.addr).await;
    let _ = ghost.recv().await;
    ghost
        .send(&ClientMsg::Assign {
            text: "keep the name".into(),
            runner: Some("ada".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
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
async fn assign_uses_editor_grants_only_for_rumi_in_room_and_dm() {
    for dm in [false, true] {
        for runner in [RUMI, "rumi", "copilot", "worker-fiction"] {
            for (source, edit) in [("editor-fiction", true), ("visitor-fiction", false)] {
                let data = scratch();
                std::fs::write(data.join("editors.json"), r#"["editor-fiction"]"#).unwrap();
                write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
                let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
                    .await
                    .unwrap();
                {
                    let mut inner = hub.inner.lock().await;
                    for name in ["workspace-fiction", "dispatch-fiction", runner] {
                        inner.clients.insert(name.into(), Outbox::new());
                    }
                    inner.editor = Some("workspace-fiction".into());
                    inner.on_dispatch(
                        "dispatch-fiction",
                        ClientMsg::Assign {
                            text: "fictional authorization request".into(),
                            runner: (!dm).then(|| runner.into()),
                            from: Some(source.into()),
                            to: dm.then(|| runner.into()),
                            loop_on: Some(false),
                            loop_max: None,
                        },
                    );
                    assert_eq!(inner.jobs.len(), 1, "{dm}/{runner}/{source}");
                    let job = inner.jobs.values().next().unwrap();
                    let rumi = crate::protocol::is_rumi(runner);
                    assert_eq!(job.edit, rumi && edit, "{dm}/{runner}/{source}");
                    assert_eq!(job.rumi, rumi, "{dm}/{runner}/{source}");
                    assert_eq!(job.asker, source);
                    assert_eq!(job.scope, if dm { Scope::Dm } else { Scope::Room });
                    assert!(!job.loop_on);
                    let frames = queued_frames(&inner, "dispatch-fiction");
                    assert!(
                        frames.iter().any(|frame| matches!(
                            frame,
                            ServerMsg::Sys { text, .. }
                                if text == &format!("从 {source} 收到：fictional authorization request")
                        )),
                        "{dm}/{runner}/{source}: {frames:?}"
                    );
                    assert!(!frames
                        .iter()
                        .any(|frame| matches!(frame, ServerMsg::Err { .. })));
                    let host = if rumi { "workspace-fiction" } else { runner };
                    assert!(queued_frames(&inner, host).iter().any(|frame| matches!(
                        frame,
                        ServerMsg::Job { edit: actual_edit, rumi: actual_rumi, .. }
                            if *actual_edit == (rumi && edit) && *actual_rumi == rumi
                    )));
                }
                hub.shutdown().await;
                std::fs::remove_dir_all(data).unwrap();
            }
        }
    }
}

#[tokio::test]
async fn assign_posts_sys_and_job_not_a_chat_line() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
    let ok = mac.recv().await;
    assert!(matches!(ok, ServerMsg::Ok { .. }));
    let mut ghost = Conn::ghost(hub.addr).await;
    let ok = ghost.recv().await;
    let ServerMsg::Ok { peers, .. } = &ok else {
        panic!("{ok:?}");
    };
    assert!(!peers.iter().any(|p| p == "Grok Bot" || p == "send"));

    let long = "啊".repeat(90);
    ghost
        .send(&ClientMsg::Assign {
            text: long.clone(),
            runner: Some("mac".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let job = until(&mut mac, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { asker, text, .. } = job else {
        unreachable!();
    };
    assert_eq!(asker, "Grok Bot");
    assert_eq!(text, long);

    let mut peek = Conn::join(hub.addr, "peek").await;
    let ok = peek.recv().await;
    let ServerMsg::Ok { room, peers, .. } = ok else {
        panic!("{ok:?}");
    };
    assert!(!peers.iter().any(|p| p.starts_with('~') || p == "Grok Bot"));
    let note = dispatch_notice("Grok Bot", &long);
    assert!(note.ends_with('…'));
    assert!(room
        .iter()
        .any(|h| matches!(h, Hist::Sys { text, .. } if text == &note)));
    assert!(!room.iter().any(|h| matches!(h, Hist::Msg { .. })));
    assert!(!room.iter().any(|h| matches!(
        h,
        Hist::Sys { text, .. } if text.contains("离开") || text.contains("send 进入")
    )));
    hub.shutdown().await;
}

#[tokio::test]
async fn assign_unknown_runner_errors_without_a_notice() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
    let _ = mac.recv().await;
    let mut ghost = Conn::ghost(hub.addr).await;
    let _ = ghost.recv().await;
    ghost
        .send(&ClientMsg::Assign {
            text: "没人".into(),
            runner: Some("ghost".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let err = ghost.recv().await;
    assert!(matches!(err, ServerMsg::Err { message } if message == "ghost 不在线"));
    ghost
        .send(&ClientMsg::Say {
            text: "不许说".into(),
            ask: false,
            runner: None,
            id: String::new(),
        })
        .await;
    let err = ghost.recv().await;
    assert!(matches!(err, ServerMsg::Err { message } if message == "只能派发"));

    let mut peek = Conn::join(hub.addr, "peek").await;
    let ok = peek.recv().await;
    let ServerMsg::Ok { room, peers, .. } = ok else {
        panic!("{ok:?}");
    };
    assert_eq!(peers, vec!["mac".to_string(), "peek".to_string()]);
    assert!(!room.iter().any(|h| matches!(
            h,
            Hist::Sys { text, .. } | Hist::Msg { text, .. } if text.contains("没人") || text.contains("不许说")
        )));
    hub.shutdown().await;
}

#[tokio::test]
async fn assign_lands_in_the_job_archive() {
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut mac = Conn::enter(hub.addr, "mac", true, false).await;
    until(&mut mac, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut ghost = Conn::ghost(hub.addr).await;
    until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    ghost
        .send(&ClientMsg::Assign {
            text: "修一下登录".into(),
            runner: Some("mac".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let job = until(&mut mac, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!();
    };
    let chat_before = std::fs::read(data.join("log/chat")).unwrap();
    assert!(std::str::from_utf8(&chat_before)
        .unwrap()
        .contains("修一下登录"));
    let hist_before = std::fs::read(data.join("hist.json")).unwrap();
    assert!(std::str::from_utf8(&hist_before)
        .unwrap()
        .contains("Grok Bot"));
    mac.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "Grok Bot".into(),
        to: None,
        phase: Phase::Done,
        text: "改好了".into(),
    })
    .await;
    let done = until(&mut ghost, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "改好了"));
    let chat_after = std::fs::read_to_string(data.join("log/chat")).unwrap();
    assert!(chat_after.contains("修一下登录"), "{chat_after}");
    assert!(chat_after.starts_with(std::str::from_utf8(&chat_before).unwrap()));
    let hist_after = std::fs::read_to_string(data.join("hist.json")).unwrap();
    assert!(hist_after.contains("Grok Bot"), "{hist_after}");
    assert!(hist_after.contains("改好了"), "{hist_after}");
    assert!(!data.join("hist.json.bak").exists());
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: Some(job_id),
            limit: 10,
        },
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].from, "Grok Bot");
    assert_eq!(rows[0].runner, "mac");
    assert_eq!(rows[0].phase, "done");
    assert_eq!(rows[0].snippet, "修一下登录");
    assert_eq!(rows[0].result, "改好了");
    assert!(rows[0].updated_ms >= rows[0].created_ms);
    hub.shutdown().await;
    let _ = std::fs::remove_dir_all(&data);
}

#[tokio::test]
async fn progress_relays_to_room() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Thinking,
        text: "思考中".into(),
    })
    .await;
    let seen = until(&mut b, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Thinking,
                ..
            }
        )
    })
    .await;
    assert!(matches!(seen, ServerMsg::Prog { runner, .. } if runner == "alice"));
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: "pong".into(),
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
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "pong"));
    hub.shutdown().await;
}

#[tokio::test]
async fn streaming_is_not_relayed_done_keeps_answer() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Msg { .. })).await;
    let _ = until(&mut b, |m| {
        matches!(m, ServerMsg::Prog { phase: Phase::Thinking, text, .. }
            if text.contains("准备处理 hi"))
    })
    .await;
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Streaming,
        text: "pon".into(),
    })
    .await;
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Replace,
        text: "pong".into(),
    })
    .await;
    let late = timeout(Duration::from_millis(200), b.recv()).await;
    assert!(late.is_err(), "token must not fan out: {late:?}");
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: String::new(),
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
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "pong"));
    hub.shutdown().await;
}

#[tokio::test]
async fn progress_updates_live_task_and_only_result_reaches_history() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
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
    let mut acc = crate::agent::copilot::Acc::default();
    let mut events = Vec::new();
    for line in [
        r#"{"type":"assistant.message","data":{"content":"已定位输入框问题，保留现有协议"}}"#,
        r#"{"type":"tool.execution_start","data":{"toolName":"edit"}}"#,
    ] {
        crate::agent::copilot::feed(&mut acc, line, &mut events);
    }
    for event in events {
        if let crate::agent::copilot::Ev::Milestone(text) = event {
            a.send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Note,
                text,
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
        Hist::Msg { text, .. } | Hist::Sys { text, .. } => text != "先看输入框",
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

#[tokio::test]
async fn private_milestone_never_becomes_a_room_notice() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let mut c = Conn::join(hub.addr, "cara").await;
    let _ = until(&mut c, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut c, |m| matches!(m, ServerMsg::Presence { .. })).await;
    a.send(&ClientMsg::Dm {
        to: "bob".into(),
        text: "私密任务".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { job_id, .. } = until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    for (phase, text) in [(Phase::Note, "私密进展"), (Phase::Done, "私密结果")] {
        b.send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            // 以 Job 上的频道为准，不能借进度更改频道。
            scope: Scope::Room,
            asker: "cara".into(),
            to: None,
            phase,
            text: text.into(),
        })
        .await;
    }
    let _ = until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    assert!(timeout(Duration::from_millis(200), c.recv()).await.is_err());
    hub.shutdown().await;
}

#[tokio::test]
async fn rename_updates_presence() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Rename { name: "ada".into() }).await;
    let renamed = until(&mut a, |m| matches!(m, ServerMsg::Name { .. })).await;
    assert!(matches!(renamed, ServerMsg::Name { name } if name == "ada"));
    let peers = until(&mut a, |m| matches!(m, ServerMsg::Presence { .. })).await;
    assert!(matches!(peers, ServerMsg::Presence { peers, .. } if peers == vec!["ada".to_string()]));
    hub.shutdown().await;
}

#[tokio::test]
async fn same_runner_second_ask_runs_without_waiting_for_done() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "one".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "two".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    // 执行者相同也可并行：第二条无需等第一条结束即派发。
    let next = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(next, ServerMsg::Job { text, .. } if text == "two"));
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: "pong".into(),
    })
    .await;
    hub.shutdown().await;
}

#[tokio::test]
async fn same_runner_second_ask_runs_without_waiting_for_stop() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "one".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "two".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    // 执行者相同也可并行：第二条无需等第一条结束即派发。
    let next = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(next, ServerMsg::Job { text, .. } if text == "two"));
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Error,
        text: STOPPED.into(),
    })
    .await;
    let err = until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Error,
                ..
            }
        )
    })
    .await;
    assert!(matches!(err, ServerMsg::Prog { text, .. } if text == STOPPED));
    hub.shutdown().await;
}

#[tokio::test]
async fn rumi_foreground_reports_without_stopping_background_work() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "yong").await;
    let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    owner
        .send(&ClientMsg::Grant {
            name: "bob".into(),
            on: true,
        })
        .await;
    let _ = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已授权")),
    )
    .await;

    bob.send(&ClientMsg::Task {
        text: "改一下光标".into(),
        runner: RUMI.into(),
        to: None,
        priority: 0,
        resources: Vec::new(),
        depends_on: Vec::new(),
    })
    .await;
    let first = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job {
        job_id,
        prior,
        foreground,
        ..
    } = first
    else {
        unreachable!()
    };
    assert!(prior.is_empty(), "{prior}");
    assert!(!foreground);
    owner
        .send(&ClientMsg::Prog {
            job_id: job_id.clone(),
            scope: Scope::Room,
            asker: "bob".into(),
            to: None,
            phase: Phase::Thinking,
            text: "正在改编辑器中".into(),
        })
        .await;
    let _ = until(&mut bob, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Thinking,
                text,
                ..
            } if text.contains("正在改编辑器中")
        )
    })
    .await;

    bob.send(&ClientMsg::Say {
        text: "停".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    let second = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    match second {
        ServerMsg::Job {
            text,
            prior,
            foreground,
            ..
        } => {
            assert!(foreground);
            assert_eq!(text, "停");
            assert!(prior.is_empty(), "{prior}");
        }
        _ => unreachable!(),
    }

    bob.send(&ClientMsg::Say {
        text: "再来".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    assert!(!saw_job(&mut owner).await, "third rumi job launched");
    {
        let inner = hub.inner.lock().await;
        assert!(inner.jobs[&job_id].life == Life::Inflight);
        assert_eq!(inner.jobs[&job_id].text, "改一下光标");
        assert_eq!(inner.jobs.values().filter(|job| job.foreground).count(), 2);
        assert_eq!(
            inner
                .jobs
                .values()
                .filter(|job| job.foreground && job.life == Life::Inflight)
                .count(),
            1
        );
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
async fn disconnect_drops_job_retry_needs_new_say() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let mut b = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Thinking,
        text: "思考中".into(),
    })
    .await;
    let _ = until(&mut b, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Thinking,
                ..
            }
        )
    })
    .await;
    drop(a);
    let cancelled = until(
        &mut b,
        |m| matches!(m, ServerMsg::Prog { phase: Phase::Error, text, .. } if text == "断线取消"),
    )
    .await;
    assert!(matches!(cancelled, ServerMsg::Prog { job_id: id, .. } if id == job_id));
    let left = until(
        &mut b,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("离开")),
    )
    .await;
    assert!(matches!(left, ServerMsg::Sys { text, .. } if text.starts_with("alice 离开")));
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Prog {
        job_id: job_id.clone(),
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: "还在".into(),
    })
    .await;
    assert!(no_done(&mut b).await, "old job id must not complete");
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "hi".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let again = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id: fresh, .. } = again else {
        unreachable!()
    };
    assert_ne!(fresh, job_id);
    a.send(&ClientMsg::Prog {
        job_id: fresh,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: "新的".into(),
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
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "新的"));
    hub.shutdown().await;
}

async fn no_done(conn: &mut Conn) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        match timeout(left, conn.recv()).await {
            Ok(ServerMsg::Prog {
                phase: Phase::Done, ..
            }) => return false,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
}

#[tokio::test]
async fn unknown_phase_does_not_drop() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let _ = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let body = br#"{"t":"prog","job_id":"x","scope":"room","asker":"alice","to":null,"phase":"nope","text":"x"}"#;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    crate::wire::write_frame(&mut a.w, &frame).await.unwrap();
    a.send(&ClientMsg::Say {
        runner: None,
        text: "还在".into(),
        ask: false,
        id: String::new(),
    })
    .await;
    let _ = until(
        &mut a,
        |m| matches!(m, ServerMsg::Msg { text, .. } if text == "还在"),
    )
    .await;
    hub.shutdown().await;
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
async fn compact_keeps_history_new_messages_and_private_context_across_restart() {
    let dir = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut a = Conn::enter(hub.addr, "alice", true, false).await;
    let mut b = Conn::enter(hub.addr, "bob", true, false).await;
    until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        text: "你好，重复闲聊".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;
    a.send(&ClientMsg::Dm {
        to: "bob".into(),
        text: "私密任务：核对账单".into(),
        ask: false,
        id: String::new(),
    })
    .await;
    until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Msg {
                scope: Scope::Dm,
                ..
            }
        )
    })
    .await;
    a.send(&ClientMsg::Say {
        text: "修复登录；验收登录测试".into(),
        ask: true,
        runner: Some("alice".into()),
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { job_id, .. } = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    a.send(&ClientMsg::Prog {
            job_id: job_id.clone(), scope: Scope::Room, asker: "alice".into(), to: None,
            phase: Phase::Done, text: "缺少复现地址\nRUMI_LOOP {\"decision\":\"blocked\",\"kind\":\"task\",\"reason\":\"缺少复现地址\"}".into(),
        }).await;
    until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Prog {
                phase: Phase::Done,
                ..
            }
        )
    })
    .await;
    crate::jobs::persist_meta(
        &dir,
        "root-login",
        "alice",
        "alice",
        "continue",
        "原任务：登录修复；原始验收标准：回归登录测试",
        "",
        now_ms(),
        "",
        1,
        "task",
        "room",
        "",
    );
    crate::jobs::persist_meta(
        &dir,
        &job_id,
        "",
        "",
        "blocked",
        "",
        "",
        now_ms(),
        "root-login",
        2,
        "task",
        "room",
        "",
    );

    a.send(&ClientMsg::Compact { to: None }).await;
    let ServerMsg::Compact { id, prompt } =
        until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
    else {
        unreachable!()
    };
    assert!(prompt.contains("重复闲聊"));
    assert!(prompt.contains(&job_id));
    assert!(prompt.contains("修复登录；验收登录测试"));
    assert!(prompt.contains("原始验收标准：回归登录测试"));
    assert!(!prompt.contains("私密任务"));
    let chat_before = std::fs::read(dir.join("log/chat")).unwrap();
    let jobs_before = std::fs::read(dir.join("log/jobs")).unwrap();
    a.send(&ClientMsg::CompactResult {
        id,
        summary: "登录修复：blocked；缺复现地址；验收登录测试".into(),
        error: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
    assert_eq!(std::fs::read(dir.join("log/chat")).unwrap(), chat_before);
    assert_eq!(std::fs::read(dir.join("log/jobs")).unwrap(), jobs_before);
    a.send(&ClientMsg::Compact { to: None }).await;
    let ServerMsg::Compact { id, prompt } =
        until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
    else {
        unreachable!()
    };
    assert!(prompt.contains("登录修复：blocked"));
    assert!(!prompt.contains("重复闲聊"));
    a.send(&ClientMsg::Say {
        text: "压缩期间的新消息".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    until(
        &mut a,
        |m| matches!(m, ServerMsg::Msg { text, .. } if text == "压缩期间的新消息"),
    )
    .await;
    let summary = format!("{}登录仍待复现；验收登录测试", "已验证；".repeat(700));
    a.send(&ClientMsg::CompactResult {
        id,
        summary: summary.clone(),
        error: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;

    a.send(&ClientMsg::Compact {
        to: Some("bob".into()),
    })
    .await;
    let ServerMsg::Compact { id, prompt } =
        until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
    else {
        unreachable!()
    };
    assert!(prompt.contains("私密任务"));
    assert!(!prompt.contains("登录"));
    a.send(&ClientMsg::CompactResult {
        id,
        summary: "私密账单待核对".into(),
        error: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
    let mut again = Conn::join(hub.addr, "observer").await;
    let ServerMsg::Ok { room, dm, .. } =
        until(&mut again, |m| matches!(m, ServerMsg::Ok { .. })).await
    else {
        unreachable!()
    };
    assert!(room
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text.contains("重复闲聊"))));
    assert!(dm.is_empty());
    hub.shutdown().await;

    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut a = Conn::enter(hub.addr, "alice", true, false).await;
    let mut b = Conn::enter(hub.addr, "bob", true, false).await;
    let ServerMsg::Ok { dm, .. } = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await
    else {
        unreachable!()
    };
    assert!(dm
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text.contains("私密任务"))));
    until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    b.send(&ClientMsg::Say {
        text: "继续".into(),
        ask: true,
        runner: Some("bob".into()),
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { transcript, .. } =
        until(&mut b, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(transcript
        .iter()
        .any(|line| line.from == crate::agent::compact::FROM && line.text == summary));
    assert!(transcript
        .iter()
        .any(|line| line.text == "压缩期间的新消息"));
    assert!(transcript
        .iter()
        .all(|line| !line.text.contains("重复闲聊") && !line.text.contains("私密")));
    b.send(&ClientMsg::Dm {
        to: "alice".into(),
        text: "继续私信".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { transcript, .. } = until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Job {
                scope: Scope::Dm,
                ..
            }
        )
    })
    .await
    else {
        unreachable!()
    };
    assert!(transcript.iter().any(|line| line.text == "私密账单待核对"));
    assert!(transcript
        .iter()
        .all(|line| !line.text.contains("登录") && !line.text.contains("私密任务")));
    a.send(&ClientMsg::Clear { to: None }).await;
    until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Cleared {
                scope: Scope::Room,
                ..
            }
        )
    })
    .await;
    let (_, _, contexts, _) = load_disk(&dir);
    assert!(!contexts.contains_key(""));
    assert!(contexts.contains_key(&pair("alice", "bob")));
    a.send(&ClientMsg::Clear {
        to: Some("bob".into()),
    })
    .await;
    until(&mut a, |m| {
        matches!(
            m,
            ServerMsg::Cleared {
                scope: Scope::Dm,
                ..
            }
        )
    })
    .await;
    assert!(load_disk(&dir).2.is_empty());
    hub.shutdown().await;
}

#[tokio::test]
async fn compact_can_remove_all_small_talk_without_restoring_it_on_the_next_turn() {
    let dir = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut a = Conn::enter(hub.addr, "alice", true, false).await;
    until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        text: "无关寒暄".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;
    a.send(&ClientMsg::Compact { to: None }).await;
    let ServerMsg::Compact { id, .. } =
        until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
    else {
        unreachable!()
    };
    a.send(&ClientMsg::CompactResult {
        id,
        summary: String::new(),
        error: String::new(),
    })
    .await;
    let result = until(&mut a, |m| matches!(m, ServerMsg::Compacted { .. })).await;
    assert!(matches!(result, ServerMsg::Compacted { chars: 0 }));
    a.send(&ClientMsg::Say {
        text: "新任务".into(),
        ask: true,
        runner: Some("alice".into()),
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { transcript, .. } =
        until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(transcript.iter().all(|line| line.text != "无关寒暄"));
    assert!(transcript
        .iter()
        .any(|line| line.from == crate::agent::compact::FROM && line.text.is_empty()));
    assert_eq!(load_disk(&dir).2[""].summary, "");
    hub.shutdown().await;
}

#[tokio::test]
async fn compact_rejects_failed_foreign_stale_and_unsaved_results() {
    let dir = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut a = Conn::enter(hub.addr, "alice", true, false).await;
    let mut b = Conn::enter(hub.addr, "bob", true, false).await;
    until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    a.send(&ClientMsg::Say {
        text: "保留原始上下文".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    until(&mut a, |m| matches!(m, ServerMsg::Msg { .. })).await;

    for mode in ["foreign", "failed", "disk", "clear"] {
        a.send(&ClientMsg::Compact { to: None }).await;
        let ServerMsg::Compact { id, prompt } =
            until(&mut a, |m| matches!(m, ServerMsg::Compact { .. })).await
        else {
            unreachable!()
        };
        assert!(prompt.contains("保留原始上下文"));
        assert!(!prompt.contains("不应保存"));
        if mode == "foreign" {
            b.send(&ClientMsg::CompactResult {
                id: id.clone(),
                summary: "非法替换".into(),
                error: String::new(),
            })
            .await;
            let err = until(&mut b, |m| matches!(m, ServerMsg::Err { .. })).await;
            assert!(matches!(err, ServerMsg::Err { message } if message.contains("别人的")));
            b.send(&ClientMsg::Compact { to: None }).await;
            let err = until(&mut b, |m| matches!(m, ServerMsg::Err { .. })).await;
            assert!(matches!(err, ServerMsg::Err { message } if message.contains("正在压缩")));
        }
        if mode == "clear" {
            a.send(&ClientMsg::Clear { to: None }).await;
            until(&mut a, |m| matches!(m, ServerMsg::Cleared { .. })).await;
        }
        if mode == "disk" {
            std::fs::create_dir(dir.join("hist.json.tmp")).unwrap();
        }
        a.send(&ClientMsg::CompactResult {
            id,
            summary: "不应保存".into(),
            error: if mode == "failed" || mode == "foreign" {
                "模型失败".into()
            } else {
                String::new()
            },
        })
        .await;
        until(&mut a, |m| matches!(m, ServerMsg::Err { .. })).await;
        if mode == "disk" {
            std::fs::remove_dir(dir.join("hist.json.tmp")).unwrap();
        }
        assert!(load_disk(&dir).2.is_empty(), "{mode}");
    }
    a.send(&ClientMsg::Say {
        text: "重新开始".into(),
        ask: true,
        runner: Some("alice".into()),
        id: String::new(),
    })
    .await;
    let ServerMsg::Job { transcript, .. } =
        until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(transcript
        .iter()
        .all(|line| line.from != crate::agent::compact::FROM));
    hub.shutdown().await;
}

#[tokio::test]
async fn clear_opens_a_fresh_column() {
    let dir = scratch();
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
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "在跑".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let job = until(&mut a, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    a.send(&ClientMsg::Clear { to: None }).await;
    let cleared = until(&mut b, |m| matches!(m, ServerMsg::Cleared { .. })).await;
    assert!(matches!(
        cleared,
        ServerMsg::Cleared {
            scope: Scope::Room,
            ..
        }
    ));
    a.send(&ClientMsg::Prog {
        job_id,
        scope: Scope::Room,
        asker: "alice".into(),
        to: None,
        phase: Phase::Done,
        text: "不该留下".into(),
    })
    .await;
    a.send(&ClientMsg::Say {
        runner: Some("alice".into()),
        text: "新的".into(),
        ask: true,
        id: String::new(),
    })
    .await;
    let next = until(
        &mut a,
        |m| matches!(m, ServerMsg::Job { text, .. } if text == "新的"),
    )
    .await;
    let ServerMsg::Job { transcript, .. } = next else {
        unreachable!()
    };
    assert!(
        transcript
            .iter()
            .all(|l| l.text != "记住" && l.text != "在跑"),
        "new column should not carry the old one: {transcript:?}"
    );
    a.send(&ClientMsg::Clear {
        to: Some("bob".into()),
    })
    .await;
    let dm_cleared = until(&mut b, |m| {
        matches!(
            m,
            ServerMsg::Cleared {
                scope: Scope::Dm,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        dm_cleared,
        ServerMsg::Cleared { ref a, ref b, .. } if a == "alice" && b == "bob"
    ));
    hub.shutdown().await;

    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut b = Conn::join(hub.addr, "bob").await;
    let ok = until(&mut b, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { room, dm, .. } = ok else {
        unreachable!()
    };
    assert!(room.iter().all(|h| !matches!(
            h,
            Hist::Msg { text, .. } | Hist::Prog { text, .. } if text == "记住" || text == "不该留下" || text == "在跑"
        )));
    assert!(room
        .iter()
        .any(|h| matches!(h, Hist::Msg { text, .. } if text == "新的")));
    assert!(dm
        .iter()
        .all(|h| !matches!(h, Hist::Msg { text, .. } if text == "悄悄")));
    hub.shutdown().await;
}

#[tokio::test]
async fn agent_follows_mount_and_rename() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut mounted = Conn::enter(hub.addr, "alice", true, false).await;
    let ok = until(&mut mounted, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(ok, ServerMsg::Ok { agents, .. } if agents == vec!["alice".to_string()]));
    let mut plain = Conn::enter(hub.addr, "bob", false, false).await;
    let seen = until(&mut plain, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(seen, ServerMsg::Ok { agents, .. } if agents == vec!["alice".to_string()]));
    mounted
        .send(&ClientMsg::Rename { name: "ada".into() })
        .await;
    let _ = until(
        &mut plain,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if *agents == ["ada".to_string()]),
    )
    .await;
    drop(mounted);
    let _ = until(
        &mut plain,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.is_empty()),
    )
    .await;
    hub.shutdown().await;
}

#[tokio::test]
async fn mounted_agent_runs_on_owner() {
    let dir = scratch();
    write_duty(&dir, "coder", "看代码");
    write_duty(&dir, "scribe", "记一下");
    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut owner = Conn::enter(hub.addr, "alice", true, false).await;
    let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    owner
        .send(&ClientMsg::Mount {
            name: "scribe".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    let _ = until(
        &mut bob,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "scribe")),
    )
    .await;
    bob.send(&ClientMsg::Say {
        text: "@coder 看一下".into(),
        ask: true,
        runner: Some("coder".into()),
        id: String::new(),
    })
    .await;
    bob.send(&ClientMsg::Say {
        text: "@scribe 记一下".into(),
        ask: true,
        runner: Some("scribe".into()),
        id: String::new(),
    })
    .await;
    let first = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
    )
    .await;
    let second = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "scribe"),
    )
    .await;
    let ServerMsg::Job {
        job_id,
        asker,
        duty,
        ..
    } = first
    else {
        panic!("coder job");
    };
    assert_eq!(asker, "bob");
    assert_eq!(duty, "看代码");
    let _ = second;
    owner
        .send(&ClientMsg::Prog {
            job_id,
            scope: Scope::Room,
            asker: "bob".into(),
            to: None,
            phase: Phase::Done,
            text: "看过了".into(),
        })
        .await;
    let done = until(
        &mut bob,
        |m| matches!(m, ServerMsg::Prog { phase: Phase::Done, runner, .. } if runner == "coder"),
    )
    .await;
    assert!(matches!(done, ServerMsg::Prog { text, .. } if text == "看过了"));
    drop(owner);
    let _ = until(&mut bob, |m| {
        matches!(
            m,
            ServerMsg::Presence { peers, agents, .. }
                if !peers.iter().any(|p| p == "alice") && agents.iter().any(|a| a == "coder")
        )
    })
    .await;
    hub.shutdown().await;
}

#[tokio::test]
async fn local_agent_router_dispatches_once_and_preserves_coordinator_fallbacks() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let _local = crate::agent::local_intent::TEST_LOCK.lock().await;
    let dir = scratch();
    write_duty(&dir, "coder", "Rust 开发");
    write_duty(&dir, "scribe", "整理笔记");
    let choice = Arc::new(AtomicUsize::new(1));
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().route(
        "/api/chat",
        axum::routing::post({
            let (choice, calls, started, release) = (
                choice.clone(),
                calls.clone(),
                started.clone(),
                release.clone(),
            );
            move |axum::Json(input): axum::Json<serde_json::Value>| {
                let (choice, calls, started, release) = (
                    choice.clone(),
                    calls.clone(),
                    started.clone(),
                    release.clone(),
                );
                async move {
                    let data: serde_json::Value = serde_json::from_str(
                        input["messages"].as_array().unwrap().last().unwrap()["content"]
                            .as_str()
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(data["agents"][0]["name"], "coder");
                    assert!(data.get("history").is_none());
                    let choice = choice.load(Ordering::SeqCst);
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    let content = if choice == 99 {
                        "invalid".into()
                    } else {
                        serde_json::json!({"agent":choice}).to_string()
                    };
                    axum::Json(serde_json::json!({"message":{"content":content},"done":true}))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = dir.join("local-intent.json");
    std::fs::write(
        &config,
        serde_json::json!({"model":"test","address":address}).to_string(),
    )
    .unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "alice").await;
    until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    for name in ["coder", "scribe"] {
        owner
            .send(&ClientMsg::Mount {
                name: name.into(),
                on: true,
                cwd: None,
                context: None,
            })
            .await;
    }
    until(
        &mut bob,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "scribe")),
    )
    .await;

    async fn complete(owner: &mut Conn, bob: &mut Conn, job: ServerMsg) {
        let ServerMsg::Job { job_id, .. } = job else {
            panic!("expected job")
        };
        owner
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: Scope::Room,
                asker: "bob".into(),
                to: None,
                phase: Phase::Done,
                text: "已回复".into(),
            })
            .await;
        until(
            bob,
            |m| matches!(m, ServerMsg::Prog { job_id:id, phase:Phase::Done, .. } if id == &job_id),
        )
        .await;
    }
    for selected in [1, 0, 3, 99] {
        choice.store(selected, Ordering::SeqCst);
        bob.send(&ClientMsg::Say {
            text: "修复 Rust 编译错误".into(),
            ask: true,
            runner: Some(RUMI.into()),
            id: String::new(),
        })
        .await;
        timeout(WAIT, started.notified()).await.unwrap();
        if selected == 1 {
            owner
                .send(&ClientMsg::Ready {
                    name: "coder".into(),
                    on: true,
                })
                .await;
            until(&mut bob, |m| matches!(m, ServerMsg::Presence { backends, .. } if backends.iter().any(|b| b.name == "coder" && b.state == "ready"))).await;
        }
        release.notify_one();
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(
            matches!(&job, ServerMsg::Job { rumi, voice, edit:false, asker, text, .. }
                if *rumi == (selected != 1) && voice == if selected == 1 { "coder" } else { "" }
                    && asker == "bob" && text == "修复 Rust 编译错误")
        );
        if selected == 1 {
            let before = calls.load(Ordering::SeqCst);
            bob.send(&ClientMsg::Say {
                text: "帮我检查项目依赖".into(),
                ask: true,
                runner: Some(RUMI.into()),
                id: String::new(),
            })
            .await;
            let followup = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
            assert!(matches!(&followup, ServerMsg::Job { rumi: true, .. }));
            complete(&mut owner, &mut bob, followup).await;
            assert_eq!(calls.load(Ordering::SeqCst), before);
        }
        complete(&mut owner, &mut bob, job).await;
    }
    let before = calls.load(Ordering::SeqCst);
    for (text, runner, expected_rumi) in [
        ("@scribe 整理笔记", "scribe", false),
        ("@rumi 看一下", RUMI, true),
        ("继续", RUMI, true),
    ] {
        bob.send(&ClientMsg::Say {
            text: text.into(),
            ask: true,
            runner: Some(runner.into()),
            id: String::new(),
        })
        .await;
        let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
        assert!(matches!(&job, ServerMsg::Job { rumi, .. } if *rumi == expected_rumi));
        complete(&mut owner, &mut bob, job).await;
    }
    assert_eq!(calls.load(Ordering::SeqCst), before);

    choice.store(1, Ordering::SeqCst);
    bob.send(&ClientMsg::Say {
        text: "修复 Rust 生命周期".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    timeout(WAIT, started.notified()).await.unwrap();
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: false,
            cwd: None,
            context: None,
        })
        .await;
    until(
        &mut bob,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if !agents.iter().any(|a| a == "coder")),
    )
    .await;
    release.notify_one();
    let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(&job, ServerMsg::Job { rumi: true, .. }));
    complete(&mut owner, &mut bob, job).await;
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    until(
        &mut bob,
        |m| matches!(m, ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder")),
    )
    .await;

    bob.send(&ClientMsg::Say {
        text: "清空前尚未分派的 Rust 请求".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    timeout(WAIT, started.notified()).await.unwrap();
    owner.send(&ClientMsg::Clear { to: None }).await;
    until(&mut owner, |m| {
        matches!(
            m,
            ServerMsg::Cleared {
                scope: Scope::Room,
                ..
            }
        )
    })
    .await;
    release.notify_one();
    bob.send(&ClientMsg::Say {
        text: "清空后的同步点".into(),
        ask: false,
        runner: None,
        id: String::new(),
    })
    .await;
    loop {
        let msg = owner.recv().await;
        assert!(!matches!(msg, ServerMsg::Job { .. }), "{msg:?}");
        if matches!(msg, ServerMsg::Msg { text, .. } if text == "清空后的同步点") {
            break;
        }
    }
    std::fs::write(
        &config,
        serde_json::json!({"model":"test","address":address,"timeout_ms":100}).to_string(),
    )
    .unwrap();
    bob.send(&ClientMsg::Say {
        text: "修复 Rust 超时问题".into(),
        ask: true,
        runner: Some(RUMI.into()),
        id: String::new(),
    })
    .await;
    timeout(WAIT, started.notified()).await.unwrap();
    let job = until(&mut owner, |m| matches!(m, ServerMsg::Job { .. })).await;
    assert!(matches!(&job, ServerMsg::Job { rumi: true, .. }));
    release.notify_one();
    complete(&mut owner, &mut bob, job).await;
    let errors = std::fs::read_to_string(dir.join("error.log")).unwrap();
    assert!(errors.contains("本地 agent 分派回退 rumi"));
    assert!(errors.contains("候选或任务状态已变化"));
    server.abort();
    hub.shutdown().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn mounted_agent_persists_across_restart() {
    let dir = scratch();
    write_duty(&dir, "coder", "修代码");
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
    let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    let _ = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 coder")),
    )
    .await;
    drop(owner);
    hub.shutdown().await;

    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut bob = Conn::join(hub.addr, "bob").await;
    let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        seen,
        ServerMsg::Ok { agents, .. } if agents.iter().any(|a| a == "coder")
    ));
    let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
    let back = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        back,
        ServerMsg::Ok { owned, .. } if owned == vec!["coder".to_string()]
    ));
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: false,
            cwd: None,
            context: None,
        })
        .await;
    let _ = until(
        &mut bob,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("已卸下")),
    )
    .await;
    hub.shutdown().await;

    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut bob = Conn::join(hub.addr, "bob").await;
    let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        seen,
        ServerMsg::Ok { agents, .. } if !agents.iter().any(|a| a == "coder")
    ));
    hub.shutdown().await;
}

#[tokio::test]
async fn agent_counts_only_when_json_and_md_match() {
    let dir = scratch();
    write_duty(&dir, "stray", "没在清单里");
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
    let _ = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    owner
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    let _ = until(
        &mut bob,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 coder")),
    )
    .await;
    let seen = until(&mut bob, |m| matches!(m, ServerMsg::Presence { .. })).await;
    assert!(matches!(
        seen,
        ServerMsg::Presence { agents, .. }
            if !agents.iter().any(|a| a == "coder" || a == "stray")
    ));
    let saved = std::fs::read_to_string(dir.join("agents.json")).unwrap();
    assert!(saved.contains("coder"), "{saved}");
    hub.shutdown().await;

    write_duty(&dir, "coder", "修代码");
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut owner = Conn::enter(hub.addr, "alice", false, false).await;
    let back = until(&mut owner, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        back,
        ServerMsg::Ok { agents, owned, .. }
            if agents.iter().any(|a| a == "coder") && owned == vec!["coder".to_string()]
    ));
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    bob.send(&ClientMsg::Say {
        text: "@coder 看一下".into(),
        ask: true,
        runner: Some("coder".into()),
        id: String::new(),
    })
    .await;
    let job = until(
        &mut owner,
        |m| matches!(m, ServerMsg::Job { voice, .. } if voice == "coder"),
    )
    .await;
    assert!(matches!(job, ServerMsg::Job { duty, .. } if duty == "修代码"));
    hub.shutdown().await;
    let _ = std::fs::remove_dir_all(dir);
}

fn backend_state(msg: &ServerMsg, name: &str) -> Option<String> {
    let rows = match msg {
        ServerMsg::Ok { backends, .. } | ServerMsg::Presence { backends, .. } => backends,
        _ => return None,
    };
    rows.iter()
        .find(|row| row.name == name)
        .map(|row| row.state.clone())
}

#[tokio::test]
async fn named_backends_report_ready_and_skip_away_owners() {
    let dir = scratch();
    write_duty(&dir, "coder", "看代码");
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut alice = Conn::enter(hub.addr, "alice", true, false).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Mount {
            name: "coder".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    let mounted = until(&mut bob, |m| {
        backend_state(m, "coder").as_deref() == Some("online")
    })
    .await;
    assert_eq!(backend_state(&mounted, "coder").as_deref(), Some("online"));
    assert!(matches!(
        &mounted,
        ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder")
    ));
    alice
        .send(&ClientMsg::Ready {
            name: "coder".into(),
            on: true,
        })
        .await;
    let ready = until(&mut bob, |m| {
        backend_state(m, "coder").as_deref() == Some("ready")
    })
    .await;
    assert_eq!(backend_state(&ready, "alice").as_deref(), Some("ready"));

    bob.send(&ClientMsg::Ready {
        name: "coder".into(),
        on: false,
    })
    .await;
    let denied = until(&mut bob, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(denied, ServerMsg::Err { message } if message == "不是你挂的"));

    let mut ghost = Conn::ghost(hub.addr).await;
    let seen = until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let ServerMsg::Ok { agents, .. } = &seen else {
        panic!("{seen:?}");
    };
    assert!(agents.iter().any(|a| a == "alice"));
    assert!(agents.iter().any(|a| a == "coder"));
    ghost
        .send(&ClientMsg::Assign {
            text: "看一下".into(),
            runner: None,
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(err, ServerMsg::Err { message } if message.contains("多个 runner")));

    drop(alice);
    let away = until(&mut bob, |m| {
        backend_state(m, "coder").as_deref() == Some("mounted")
    })
    .await;
    assert!(matches!(
        &away,
        ServerMsg::Presence { agents, .. } if agents.iter().any(|a| a == "coder")
    ));
    let mut ghost = Conn::ghost(hub.addr).await;
    let _ = until(&mut ghost, |m| matches!(m, ServerMsg::Ok { .. })).await;
    ghost
        .send(&ClientMsg::Assign {
            text: "看一下".into(),
            runner: Some("coder".into()),
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(err, ServerMsg::Err { message } if message == "coder 已挂，主人不在"));
    ghost
        .send(&ClientMsg::Assign {
            text: "看一下".into(),
            runner: None,
            from: Some("Grok Bot".into()),
            to: None,
            loop_on: None,
            loop_max: None,
        })
        .await;
    let err = until(&mut ghost, |m| matches!(m, ServerMsg::Err { .. })).await;
    assert!(matches!(err, ServerMsg::Err { message } if message == "coder 已挂，主人不在"));
    hub.shutdown().await;

    let hub = start_hub("127.0.0.1", 0, String::new(), dir).await.unwrap();
    let mut bob = Conn::join(hub.addr, "bob").await;
    let seen = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert_eq!(backend_state(&seen, "coder").as_deref(), Some("mounted"));
    let mut alice = Conn::enter(hub.addr, "alice", true, false).await;
    let back = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        back,
        ServerMsg::Ok { ref owned, .. } if owned.as_slice() == ["coder".to_string()]
    ));
    assert_eq!(backend_state(&back, "coder").as_deref(), Some("online"));
    hub.shutdown().await;
}

fn place_of(msg: &ServerMsg, name: &str) -> Option<(String, String)> {
    let rows = match msg {
        ServerMsg::Ok { backends, .. } | ServerMsg::Presence { backends, .. } => backends,
        _ => return None,
    };
    rows.iter()
        .find(|row| row.name == name)
        .map(|row| (row.cwd.clone(), row.context.clone()))
}

#[tokio::test]
async fn mounted_place_survives_restart_and_stays_out_of_the_room() {
    let dir = scratch();
    let work = dir.join("max-restaurant");
    let role = dir.join("role.md");
    std::fs::create_dir_all(&work).unwrap();
    let secret = "SECRET_ROLE_BODY 餐厅角色正文";
    std::fs::write(&role, secret).unwrap();
    std::fs::write(
        dir.join("agents.json"),
        r#"[{"name":"max-bridge","owner":"alice"}]"#,
    )
    .unwrap();
    write_duty(&dir, "max-bridge", "桥");
    write_duty(&dir, "max-restaurant", "餐厅");
    let cwd = std::fs::canonicalize(&work).unwrap().display().to_string();
    let context = std::fs::canonicalize(&role).unwrap().display().to_string();

    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut alice = Conn::enter(hub.addr, "alice", false, false).await;
    let seen = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        &seen,
        ServerMsg::Ok { owned, .. } if owned.as_slice() == ["max-bridge".to_string()]
    ));
    assert_eq!(
        place_of(&seen, "max-bridge"),
        Some((String::new(), String::new()))
    );
    alice
        .send(&ClientMsg::Mount {
            name: "max-restaurant".into(),
            on: true,
            cwd: Some(cwd.clone()),
            context: Some(context.clone()),
        })
        .await;
    let note = until(
        &mut alice,
        |m| matches!(m, ServerMsg::Sys { text, .. } if text.contains("挂上 max-restaurant")),
    )
    .await;
    let ServerMsg::Sys { text, .. } = &note else {
        panic!("{note:?}");
    };
    assert!(
        text.contains(&crate::short_path(std::path::Path::new(&cwd))),
        "{text}"
    );
    assert!(text.contains("上下文"), "{text}");
    assert!(!text.contains(secret), "{text}");
    drop(alice);
    hub.shutdown().await;

    let saved = std::fs::read_to_string(dir.join("agents.json")).unwrap();
    assert!(saved.contains("max-bridge"), "{saved}");
    assert!(saved.contains("max-restaurant"), "{saved}");
    assert!(saved.contains(&cwd), "{saved}");
    assert!(saved.contains(&context), "{saved}");
    assert!(!saved.contains(secret), "{saved}");

    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut alice = Conn::enter(hub.addr, "alice", false, false).await;
    let back = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(
        &back,
        ServerMsg::Ok { owned, .. } if owned.iter().any(|n| n == "max-bridge")
            && owned.iter().any(|n| n == "max-restaurant")
    ));
    assert_eq!(
        place_of(&back, "max-restaurant"),
        Some((cwd.clone(), context.clone()))
    );
    assert_eq!(
        place_of(&back, "max-bridge"),
        Some((String::new(), String::new()))
    );
    if let ServerMsg::Ok { room, .. } = &back {
        assert!(room.iter().all(|item| match item {
            Hist::Sys { text, .. } | Hist::Msg { text, .. } => !text.contains(secret),
            Hist::Prog { text, .. } => !text.contains(secret),
        }));
    }
    alice
        .send(&ClientMsg::Mount {
            name: "max-restaurant".into(),
            on: true,
            cwd: None,
            context: None,
        })
        .await;
    alice
        .send(&ClientMsg::Ready {
            name: "max-restaurant".into(),
            on: true,
        })
        .await;
    let _ = until(&mut alice, |m| {
        backend_state(m, "max-restaurant").as_deref() == Some("ready")
    })
    .await;
    let still = std::fs::read_to_string(dir.join("agents.json")).unwrap();
    assert!(still.contains(&cwd), "{still}");
    assert!(still.contains(&context), "{still}");
    assert!(!still.contains(secret), "{still}");
    hub.shutdown().await;
}

#[tokio::test]
async fn corrupt_hist_does_not_stick() {
    let dir = scratch();
    std::fs::write(dir.join("hist.json"), b"not-json").unwrap();
    let hub = start_hub("127.0.0.1", 0, String::new(), dir.clone())
        .await
        .unwrap();
    let mut a = Conn::join(hub.addr, "alice").await;
    let ok = until(&mut a, |m| matches!(m, ServerMsg::Ok { .. })).await;
    assert!(matches!(ok, ServerMsg::Ok { room, .. } if room.is_empty()));
    assert!(dir.join("hist.json.bak").is_file());
    hub.shutdown().await;
}

#[test]
fn abnormal_leave_names_the_log() {
    let dir = scratch();
    let text = leave_text(&dir, "bob", Some("写出失败 (reset)"));
    assert!(text.starts_with("bob 离开: 写出失败 (reset) · "), "{text}");
    assert!(text.contains("error.log"), "{text}");
    assert_eq!(leave_text(&dir, "bob", None), "bob 离开");
    let log = std::fs::read_to_string(dir.join("error.log")).unwrap();
    assert!(log.contains("bob 离开: 写出失败 (reset)"), "{log}");
}

#[test]
fn outbox_drops_old_prog_not_the_peer() {
    let out = Outbox::new();
    for i in 0..1000 {
        out.push(
            bytes::Bytes::from(vec![1u8; 8]),
            Some(format!("j{i}")),
            true,
        )
        .unwrap();
    }
    out.push(bytes::Bytes::from_static(b"durable"), None, false)
        .unwrap();
    assert!(out
        .push(bytes::Bytes::from_static(b"still"), None, false)
        .is_ok());
    let n = out.inner.lock().unwrap().q.len();
    assert!(n <= PROG_KEEP + 2, "queued {n}");
}

#[test]
fn outbox_soft_cap_drops_notes_keeps_durable() {
    let out = Outbox::new();
    out.push(bytes::Bytes::from_static(b"sys"), None, false)
        .unwrap();
    for i in 0..200u16 {
        out.push(bytes::Bytes::from(i.to_le_bytes().to_vec()), None, true)
            .unwrap();
    }
    out.push(bytes::Bytes::from_static(b"msg"), None, false)
        .unwrap();
    let q = &out.inner.lock().unwrap().q;
    let notes = q.iter().filter(|i| i.droppable).count();
    assert!(notes <= OUT_SOFT, "{notes}");
    assert!(q.iter().any(|i| i.frame.as_ref() == b"sys"));
    assert!(q.iter().any(|i| i.frame.as_ref() == b"msg"));
}

#[test]
fn transient_write_is_retried_not_fatal() {
    assert!(write_transient(&std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "x"
    )));
    assert!(write_transient(&std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "x"
    )));
    assert!(write_transient(&std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "x"
    )));
    assert!(!write_transient(&std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "x"
    )));
    assert!(!write_transient(&std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "x"
    )));
}

#[tokio::test]
async fn prog_flood_does_not_drop_peer() {
    let hub = start_hub("127.0.0.1", 0, String::new(), scratch())
        .await
        .unwrap();
    let mut alice = Conn::join(hub.addr, "alice").await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    let _ = until(&mut alice, |m| matches!(m, ServerMsg::Ok { .. })).await;
    let _ = until(&mut bob, |m| matches!(m, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::Say {
            runner: Some("alice".into()),
            text: "hi".into(),
            ask: true,
            id: String::new(),
        })
        .await;
    let job = until(&mut alice, |m| matches!(m, ServerMsg::Job { .. })).await;
    let ServerMsg::Job { job_id, .. } = job else {
        unreachable!()
    };
    let blob = "x".repeat(4096);
    for _ in 0..300 {
        alice
            .send(&ClientMsg::Prog {
                job_id: job_id.clone(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Streaming,
                text: blob.clone(),
            })
            .await;
    }
    let mut carol = Conn::join(hub.addr, "carol").await;
    let ok = until(&mut carol, |m| matches!(m, ServerMsg::Ok { .. })).await;
    match ok {
        ServerMsg::Ok { peers, .. } => {
            assert!(peers.iter().any(|p| p == "bob"), "{peers:?}");
            assert!(peers.iter().any(|p| p == "alice"), "{peers:?}");
        }
        _ => unreachable!(),
    }
    alice
        .send(&ClientMsg::Say {
            runner: None,
            text: "还在".into(),
            ask: false,
            id: String::new(),
        })
        .await;
    let saw = timeout(WAIT, async {
        loop {
            let msg: ServerMsg = read_msg(&mut bob.r).await.expect("bob dropped");
            if matches!(msg, ServerMsg::Msg { text, .. } if text == "还在") {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(saw, "durable msg dropped");
    hub.shutdown().await;
}

#[tokio::test]
async fn confirmation_answer_resumes_original_task_once_and_rejects_stale_answers() {
    use crate::protocol::TaskAnswer;
    let data = scratch();
    write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut reviewer = Conn::edit(hub.addr, "mac").await;
    until(&mut reviewer, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await;
    alice
        .send(&ClientMsg::Task {
            text: "原任务目标：只改桌面，不重启".into(),
            runner: "worker".into(),
            to: None,
            priority: 7,
            resources: vec!["workspace".into()],
            depends_on: Vec::new(),
        })
        .await;
    let ServerMsg::Job { job_id: root, .. } =
        until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    result(&mut worker, &root,
        r#"需要决定范围
RUMI_LOOP {"decision":"blocked","reason":"请决定范围","question":{"id":"untrusted-id","version":"untrusted-version","title":"范围确认","prompt":"范围及代价","default_option":"1","options":[{"id":"1","label":"只改桌面","cost":"不涉及移动端，不重启"}],"allow_input":true}}"#,
    ).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.id == root && task.confirmation.is_some()))
    })
    .await;
    let ServerMsg::Job { job_id: review, .. } =
        until(&mut reviewer, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.id == root && task.status == "blocked" && task.priority == 7))).await;
    result(
        &mut reviewer,
        &review,
        r#"请原提出人决定
RUMI_LOOP {"decision":"blocked","reason":"请原提出人决定"}"#,
    )
    .await;
    timeout(WAIT, async {
        while hub.inner.lock().await.jobs.contains_key(&review) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("评审回传须完成后再采集零副作用基线");
    let before = crate::jobs::task::load(&data, &root).unwrap();
    assert_eq!(before.confirmation.as_ref().unwrap().question.id, root);
    assert_eq!(before.confirmation.as_ref().unwrap().question.version, root);
    assert_eq!(
        before.confirmation.as_ref().unwrap().question.options[0].cost,
        "不涉及移动端，不重启"
    );
    let answer = TaskAnswer {
        task_id: root.clone(),
        question_id: root.clone(),
        version: root.clone(),
        submission_id: "confirmed-1".into(),
        choice: Some("1".into()),
        text: "保留原验收".into(),
    };
    bob.send(&ClientMsg::TaskAnswer {
        answer: answer.clone(),
    })
    .await;
    until(&mut bob, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: false, error: Some(error), .. }
        if error.contains("提出人"))
    })
    .await;
    let mut stale = answer.clone();
    stale.question_id = "wrong-question".into();
    alice.send(&ClientMsg::TaskAnswer { answer: stale }).await;
    until(&mut alice, |msg| {
        matches!(
            msg,
            ServerMsg::TaskAnswerReceipt {
                accepted: false,
                ..
            }
        )
    })
    .await;
    for version in ["", "untrusted-version"] {
        let mut stale = answer.clone();
        stale.version = version.into();
        alice.send(&ClientMsg::TaskAnswer { answer: stale }).await;
        until(&mut alice, |msg| {
            matches!(
                msg,
                ServerMsg::TaskAnswerReceipt {
                    accepted: false,
                    rejection: Some(crate::protocol::TaskAnswerRejection::Updated),
                    ..
                }
            )
        })
        .await;
        assert_eq!(crate::jobs::task::load(&data, &root).unwrap(), before);
        assert!(!saw_job(&mut worker).await, "旧版本不得派发任务");
    }
    for action in [
        crate::protocol::TaskAction::Start,
        crate::protocol::TaskAction::Resume,
    ] {
        alice
            .send(&ClientMsg::TaskControl {
                id: root.clone(),
                action,
                from: None,
            })
            .await;
        until(
            &mut alice,
            |msg| matches!(msg, ServerMsg::Err { message } if message.contains("待确认")),
        )
        .await;
        assert_eq!(crate::jobs::task::load(&data, &root).unwrap(), before);
    }
    alice
        .send(&ClientMsg::TaskAnswer {
            answer: answer.clone(),
        })
        .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: true, submission_id, .. }
        if submission_id == "confirmed-1")
    })
    .await;
    let ServerMsg::Job {
        job_id: second,
        text,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("已确认代价：不涉及移动端，不重启"));
    assert_ne!(second, root);
    assert!(text.contains("原任务目标：只改桌面，不重启") && text.contains("选择：1 — 只改桌面"));
    assert!(text.contains("保留原验收") && text.contains("不代表任务完成"));
    alice
        .send(&ClientMsg::TaskAnswer {
            answer: answer.clone(),
        })
        .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: true, .. })
    })
    .await;
    assert!(!saw_job(&mut worker).await);
    let resumed = crate::jobs::task::load(&data, &root).unwrap();
    assert_eq!(resumed.goal, before.goal);
    assert_eq!(resumed.original_request, before.original_request);
    assert_eq!(resumed.priority, 7);
    assert_eq!(resumed.resources, vec!["workspace"]);
    assert_eq!(
        resumed
            .steps
            .iter()
            .flat_map(|s| &s.confirmations)
            .find(|c| c.question.id == root)
            .unwrap()
            .answer
            .as_ref(),
        Some(&answer)
    );
    assert_eq!(
        crate::jobs::task::owner(&data, &second).as_deref(),
        Some(root.as_str())
    );
    result(&mut worker, &second,
        r#"还需决定发布范围
RUMI_LOOP {"decision":"blocked","reason":"请决定发布范围","question":{"prompt":"是否仅本地验证","allow_input":true}}"#,
    ).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.confirmation.as_ref().is_some_and(|c| c.question.id == second)))).await;
    let ServerMsg::Job { job_id: review, .. } =
        until(&mut reviewer, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    result(
        &mut reviewer,
        &review,
        r#"请原提出人决定
RUMI_LOOP {"decision":"blocked","reason":"请原提出人决定"}"#,
    )
    .await;
    alice.send(&ClientMsg::TaskAnswer { answer }).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: false, error: Some(error), .. }
        if error.contains("过期"))
    })
    .await;
    alice
        .send(&ClientMsg::TaskAnswer {
            answer: TaskAnswer {
                task_id: root.clone(),
                version: second.clone(),
                question_id: second,
                submission_id: "confirmed-2".into(),
                choice: None,
                text: "仅本地验证".into(),
            },
        })
        .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: true, .. })
    })
    .await;
    let ServerMsg::Job {
        job_id: third,
        text,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("输入：仅本地验证"));
    let record = crate::jobs::task::load(&data, &root).unwrap();
    assert_eq!(
        record.steps.iter().flat_map(|s| &s.confirmations).count(),
        2
    );
    assert_eq!(
        crate::jobs::task::owner(&data, &third).as_deref(),
        Some(root.as_str())
    );
    hub.shutdown().await;
    drop((alice, bob, worker, reviewer));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn confirmation_offline_answer_is_durable_and_reconnect_resumes_once() {
    use crate::protocol::{TaskAnswer, TaskConfirmation, TaskQuestion};
    let data = scratch();
    crate::agent::archive::append_job_context(
        &data,
        1,
        "confirm-root",
        "alice",
        "worker",
        "blocked",
        "原目标",
        "待确认范围",
        "",
        40,
        "task",
        "room",
    );
    let rows = crate::jobs::query(
        &data,
        &crate::jobs::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    crate::jobs::task::on_job(
        &data,
        &crate::jobs::task::JobEvent {
            id: "confirm-root",
            from: "alice",
            runner: "worker",
            phase: "blocked",
            text: "原目标",
            result: "待确认范围",
            kind: "task",
            scope: "room",
            ts: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(rows.len(), 1);
    let mut rec = crate::jobs::task::load(&data, "confirm-root").unwrap();
    rec.iteration = Some(crate::protocol::TaskIteration {
        current: 40,
        total: Some(6),
        budget: 4,
    });
    rec.confirmation = Some(TaskConfirmation {
        withdrawn: false,
        step: 0,
        question: TaskQuestion {
            id: "confirm-root".into(),
            prompt: "请填写范围".into(),
            allow_input: true,
            ..Default::default()
        },
        answer: None,
    });
    crate::jobs::task::save(&data, &rec).unwrap();
    let answer = TaskAnswer {
        task_id: rec.id.clone(),
        question_id: "confirm-root".into(),
        version: String::new(),
        submission_id: "durable-confirm".into(),
        choice: None,
        text: "仅本地".into(),
    };
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Tasks).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { .. })).await;
    alice
        .send(&ClientMsg::TaskAnswer {
            answer: answer.clone(),
        })
        .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: true, .. })
    })
    .await;
    let pending = crate::jobs::task::load(&data, &rec.id).unwrap();
    assert_eq!(pending.pending.len(), 1);
    assert_eq!(pending.pending[0].iter, 41);
    assert_eq!(pending.status, crate::jobs::task::TaskStatus::Queued);
    assert!(pending.confirmation.as_ref().unwrap().answer.is_some());
    assert_eq!(
        pending.steps[0].confirmations[0].answer.as_ref(),
        Some(&answer)
    );
    alice
        .send(&ClientMsg::TaskControl {
            id: rec.id.clone(),
            action: crate::protocol::TaskAction::Start,
            from: None,
        })
        .await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.id == rec.id && task.status == "queued"))
    })
    .await;
    assert_eq!(
        crate::jobs::task::load(&data, &rec.id)
            .unwrap()
            .pending
            .len(),
        1
    );
    hub.shutdown().await;
    drop(alice);
    // 仅重建隔离测试Hub；不触及用户运行中的Hub。
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut worker = Conn::enter(hub.addr, "worker", true, false).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let ServerMsg::Job {
        job_id,
        text,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("输入：仅本地"));
    assert_eq!(
        task_state(&transcript)["iteration"],
        serde_json::json!({"current":41,"total":6,"budget":4})
    );
    let restored = crate::jobs::task::load(&data, &rec.id).unwrap();
    assert_eq!(restored.steps, pending.steps);
    assert_eq!(
        restored.steps[0].confirmations[0].answer.as_ref(),
        Some(&answer)
    );
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::TaskAnswer { answer }).await;
    until(&mut alice, |msg| {
        matches!(msg, ServerMsg::TaskAnswerReceipt { accepted: true, .. })
    })
    .await;
    assert!(!saw_job(&mut worker).await);
    assert_eq!(
        crate::jobs::task::owner(&data, &job_id).as_deref(),
        Some("confirm-root")
    );
    assert!(crate::jobs::task::load(&data, &rec.id)
        .unwrap()
        .pending
        .is_empty());
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn resumed_handoff_task_is_rerouted_to_rumi_for_intent_recheck() {
    let data = scratch();
    write_duty(&data, RUMI, crate::agent::prompt::DEFAULT_AGENT);
    crate::agent::archive::append_job_context(
        &data,
        1,
        "tv-root",
        "alice",
        RUMI,
        "handoff",
        "补齐 TV 卡片展示样式和更新时间",
        "交给 max-restaurant",
        "",
        1,
        "task",
        "room",
    );
    crate::agent::archive::append_job_context(
        &data,
        2,
        "tv-leaf",
        RUMI,
        "max-restaurant",
        "blocked",
        "补齐 TV 展示细节",
        "缺入口信息",
        "tv-root",
        2,
        "task",
        "room",
    );
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut owner = Conn::edit(hub.addr, "mac").await;
    until(&mut owner, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut restaurant = Conn::enter(hub.addr, "max-restaurant", true, false).await;
    until(&mut restaurant, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice
        .send(&ClientMsg::TaskControl {
            id: "tv-root".into(),
            action: crate::protocol::TaskAction::Resume,
            from: None,
        })
        .await;
    let ServerMsg::Job { text, .. } =
        until(&mut owner, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(text.contains("先重做一次意图识别"), "{text}");
    assert!(text.contains("不要从头重跑"), "{text}");
    assert!(!saw_job(&mut restaurant).await);
    hub.shutdown().await;
    drop((alice, owner, restaurant));
    std::fs::remove_dir_all(data).unwrap();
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
        matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|t| t.job_id == first && t.status == "paused" && t.result == crate::jobs::task::DISCONNECT_NOTE))
    })
    .await;
    let rec = crate::jobs::task::load(&data, &first).unwrap();
    assert_eq!(rec.status, crate::jobs::task::TaskStatus::Paused);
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
    // 等执行者挂载完成（Ok 之后 hub 才登记 agent）。
    tokio::time::sleep(Duration::from_millis(200)).await;
    alice
        .send(&ClientMsg::TaskControl {
            id: first.clone(),
            action: crate::protocol::TaskAction::Resume,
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
}

#[tokio::test]
async fn cron_tick_creates_cron_task_once_and_records_result() {
    use crate::jobs::cron::{self, CreatedBy, CronDef, RunStatus};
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
    let now = now_ms() as i64;
    let log = data.join("log");
    let mut def = CronDef {
        id: "c-t".into(),
        name: "测试定时".into(),
        schedule: cron::Schedule {
            expr: "@every 1h".into(),
            human: String::new(),
        },
        machine: "Test Box".into(),
        runner: "worker".into(),
        confirm_first: false,
        created_by: CreatedBy {
            kind: "chat".into(),
            from: "alice".into(),
            at: now - 3_600_000,
        },
        next_run: now - 1_000,
        last_due: now - 7_200_000,
        ..Default::default()
    };
    def.card.title = "定时标题".into();
    cron::save(&log, &def).unwrap();
    // 不是本机：不跑。
    hub.inner.lock().await.machine = vec!["Other".into()];
    hub.inner.lock().await.cron_tick(now);
    assert!(cron::load(&log, "c-t").unwrap().runs.is_empty());
    hub.inner.lock().await.machine = vec!["test box".into()];
    hub.inner.lock().await.cron_tick(now);
    hub.inner.lock().await.cron_tick(now + 1_000);
    let ServerMsg::Job {
        job_id, task, text, ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert!(task && text.starts_with("定时标题"));
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|t| t.job_id == job_id && t.source == "cron"))).await;
    let saved = cron::load(&log, "c-t").unwrap();
    assert_eq!(saved.runs.len(), 1, "同一应运行时刻只触发一次");
    assert_eq!(saved.runs[0].task_id, job_id);
    let verified = record_verification(&data, &job_id, "worker");
    result(&mut worker, &job_id, &format!("完成\n{verified}")).await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Tasks { tasks, .. } if tasks.iter().any(|t| t.job_id == job_id && t.status == "done"))).await;
    hub.inner.lock().await.cron_tick(now + 2_000);
    let saved = cron::load(&log, "c-t").unwrap();
    assert_eq!(saved.last().unwrap().status, RunStatus::Ok);
    assert_eq!(
        cron::load_runs(&log, "c-t").last().unwrap().status,
        RunStatus::Ok
    );
    // A later cron period is a new task; internal continuation is not another run.
    hub.inner.lock().await.cron_tick(now + 3_600_000);
    let ServerMsg::Job {
        job_id: second,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_ne!(second, job_id);
    assert_eq!(
        task_state(&transcript)["iteration"],
        serde_json::json!({"current":1,"total":null,"budget":4})
    );
    let retry = r#"未完成
RUMI_LOOP {"decision":"continue","task":"实施下一片","iteration":{"total":6}}"#;
    result(&mut worker, &second, retry).await;
    let ServerMsg::Job {
        job_id: child,
        transcript,
        ..
    } = until(&mut worker, |msg| matches!(msg, ServerMsg::Job { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(
        task_state(&transcript)["iteration"],
        serde_json::json!({"current":2,"total":6,"budget":4})
    );
    result(&mut worker, &second, retry).await;
    worker.send(&ClientMsg::Tasks).await;
    until(&mut worker, |msg| matches!(msg, ServerMsg::Tasks { .. })).await;
    hub.inner.lock().await.cron_tick(now + 3_601_000);
    let saved = cron::load(&log, "c-t").unwrap();
    assert_eq!(saved.runs.len(), 2);
    assert_eq!(saved.last().unwrap().task_id, second);
    let record = crate::jobs::task::load(&data, &second).unwrap();
    assert_eq!(record.iteration.unwrap().current, 2);
    assert_eq!(record.iteration.unwrap().total, Some(6));
    assert_eq!(record.source.kind, crate::jobs::task::SourceKind::Cron);
    assert!(!saw_job(&mut worker).await);
    let verified = record_verification(&data, &child, "worker");
    result(&mut worker, &child, &verified).await;
    worker.send(&ClientMsg::Tasks).await;
    until(&mut worker, |msg| {
        matches!(msg, ServerMsg::Tasks { tasks, .. }
        if tasks.iter().any(|task| task.id == second && task.status == "done"))
    })
    .await;
    hub.shutdown().await;
    drop((alice, worker));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn cron_save_publishes_list_and_control_is_owner_only() {
    use crate::jobs::cron;
    let data = scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    hub.inner.lock().await.machine = vec!["test box".into()];
    let mut alice = Conn::join(hub.addr, "alice").await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    let mut bob = Conn::join(hub.addr, "bob").await;
    until(&mut bob, |msg| matches!(msg, ServerMsg::Ok { .. })).await;
    alice.send(&ClientMsg::Crons).await;
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Crons { crons } if crons.is_empty()),
    )
    .await;
    let def = r#"{"id":"c-s","name":"日报","schedule":{"expr":"0 3 * * *"},"machine":"Test Box","created_by":{"from":"mallory"}}"#;
    alice
        .send(&ClientMsg::CronSave {
            def: def.into(),
            from: None,
        })
        .await;
    let ServerMsg::Crons { crons } = until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Crons { crons } if !crons.is_empty()),
    )
    .await
    else {
        unreachable!()
    };
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Sys { text, .. } if text.contains("日报")),
    )
    .await;
    assert_eq!(crons[0].owner, "alice");
    assert!(crons[0].next_run > now_ms() as i64);
    bob.send(&ClientMsg::CronControl {
        id: "c-s".into(),
        action: crate::protocol::CronAction::Pause,
        from: None,
    })
    .await;
    until(
        &mut bob,
        |msg| matches!(msg, ServerMsg::Err { message } if message.contains("自己")),
    )
    .await;
    alice
        .send(&ClientMsg::CronControl {
            id: "c-s".into(),
            action: crate::protocol::CronAction::Pause,
            from: None,
        })
        .await;
    until(&mut alice, |msg| matches!(msg, ServerMsg::Crons { crons } if crons.first().is_some_and(|c| !c.enabled))).await;
    assert!(!cron::load(&data.join("log"), "c-s").unwrap().enabled);
    alice
        .send(&ClientMsg::CronControl {
            id: "c-s".into(),
            action: crate::protocol::CronAction::Resume,
            from: None,
        })
        .await;
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Crons { crons } if crons.first().is_some_and(|c| c.enabled)),
    )
    .await;
    let saved = cron::load(&data.join("log"), "c-s").unwrap();
    assert!(saved.enabled);
    assert!(saved.paused_reason.is_empty());
    assert!(saved.next_run > now_ms() as i64);
    alice
        .send(&ClientMsg::CronControl {
            id: "c-s".into(),
            action: crate::protocol::CronAction::Delete,
            from: None,
        })
        .await;
    until(
        &mut alice,
        |msg| matches!(msg, ServerMsg::Crons { crons } if crons.is_empty()),
    )
    .await;
}
