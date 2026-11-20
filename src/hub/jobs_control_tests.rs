use super::*;
use crate::jobs::{self, task};
use crate::protocol::TaskAction;

fn snapshot(data: &std::path::Path, id: &str, status: task::TaskStatus, scope: &str) {
    task::save(
        data,
        &task::TaskRecord {
            id: id.into(),
            title: "fiction goal".into(),
            goal: "fiction goal".into(),
            status,
            scope: scope.into(),
            source: task::TaskSource {
                from: "fiction-owner".into(),
                ..Default::default()
            },
            runner: "fiction-worker".into(),
            jobs: vec![id.into()],
            confirmation: (status == task::TaskStatus::Blocked).then(|| {
                crate::protocol::TaskConfirmation {
                    question: crate::protocol::TaskQuestion {
                        id: id.into(),
                        version: "fiction-question-version".into(),
                        prompt: "fiction pending question".into(),
                        allow_input: true,
                        ..Default::default()
                    },
                    answer: None,
                    withdrawn: false,
                    step: 0,
                }
            }),
            ..Default::default()
        },
    )
    .unwrap();
}

#[tokio::test]
async fn manual_continue_dispatches_registered_sessions_and_records_same_card_without_loop() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        inner
            .join(
                &Outbox::new(),
                ClientMsg::Join {
                    name: "fiction-worker".into(),
                    token: String::new(),
                    agent: true,
                    editor: false,
                    silent: false,
                    device: "fiction-device".into(),
                    client_kind: ClientKind::Desktop,
                    session: String::new(),
                },
            )
            .unwrap();
        for kind in ["copilot", "aide"] {
            let id = format!("fictional-manual-{kind}");
            snapshot(&data, &id, task::TaskStatus::Done, "room");
            row(&data, &id, "", "done", "task", 1);
            assert!(inner
                .continue_task("fiction-owner", &id, "fictional input")
                .is_err());
            assert!(inner.jobs.is_empty());
            assert_eq!(
                task::list(&data).len(),
                if kind == "copilot" { 1 } else { 2 }
            );
            let mut record = task::load(&data, &id).unwrap();
            record.result = "fictional previous".into();
            record
                .external_links
                .push(crate::protocol::TaskExternalLink {
                    kind: kind.into(),
                    r#ref: "fictional-session".into(),
                    open: if kind == "copilot" {
                        "copilot --resume fictional-session".into()
                    } else {
                        "rumi aide show fictional-session --since 0".into()
                    },
                    label: "fictional session".into(),
                });
            task::save(&data, &record).unwrap();
            assert!(inner
                .continue_task("fictional-stranger", &id, "fictional input")
                .is_err());
            inner
                .continue_task("fiction-owner", &id, "fictional input")
                .unwrap();
            let job = inner.jobs.values().next().unwrap().clone();
            assert_eq!(job.runner, "fiction-worker");
            assert_eq!(task::owner(&data, &job.id).as_deref(), Some(id.as_str()));
            assert!(!job.loop_on && !job.managed);
            assert_eq!(
                inner.offline_queue_pin_reason(&job),
                Some("手动继续绑定原会话，不改派")
            );
            let (_, message) = inner.job_request(&job.id).unwrap().unwrap();
            let ServerMsg::Job { text, task, .. } = message else {
                panic!("expected executor request")
            };
            assert!(task);
            assert_eq!(
                crate::task_cli::ContinueRequest::decode(&text)
                    .unwrap()
                    .unwrap()
                    .session_id,
                "fictional-session"
            );
            assert!(inner
                .continue_task("fiction-owner", &id, "duplicate")
                .is_err());
            let request = crate::task_cli::ContinueRequest::decode(&job.text)
                .unwrap()
                .unwrap();
            assert_eq!(request.kind, kind);
            assert_eq!(request.session_id, "fictional-session");
            assert_eq!(request.previous, "fictional previous");
            inner.jobs.remove(&job.id);
            inner.settle(job.clone(), Phase::Done, "fictional next conclusion\nRUMI_LOOP {\"kind\":\"task\",\"decision\":\"continue\",\"task\":\"must not run\"}".into());
            assert!(inner.jobs.is_empty());
            let result = task::load(&data, &id).unwrap();
            assert_eq!(result.result, "fictional next conclusion");
            assert!(result.events.iter().any(|event| event.job_id == job.id
                && event.summary.contains("fictional input")
                && event.summary.contains("fictional next conclusion")));
            let logs = task::read_log(&data, &id);
            assert!(logs.iter().any(|event| event["event"] == "continue_result"
                && event["note"].as_str().unwrap().contains("fictional input")));
            assert_eq!(
                task::list(&data).len(),
                if kind == "copilot" { 1 } else { 2 }
            );
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

fn row(data: &std::path::Path, id: &str, parent: &str, phase: &str, kind: &str, ts: u64) {
    jobs::persist_meta(
        data,
        id,
        "fiction-owner",
        "fiction-worker",
        phase,
        "fiction goal",
        "",
        ts,
        parent,
        1,
        kind,
        "room",
        "",
    );
}

fn view(data: &std::path::Path, person: &str) -> Vec<crate::protocol::Task> {
    task::view(
        data,
        &jobs::query(
            data,
            &jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        ),
        person,
    )
}

fn synthetic_managed_job(id: &str, life: Life, accepted_ms: u64) -> Job {
    Job {
        id: id.into(),
        scope: Scope::Room,
        asker: "fiction-owner".into(),
        runner: "fiction-worker".into(),
        host: "fiction-worker".into(),
        execution_device: String::new(),
        to: None,
        text: "fiction goal".into(),
        sent_text: String::new(),
        goal: "fiction goal".into(),
        images: Vec::new(),
        answer: String::new(),
        status: "排队中".into(),
        execution: crate::protocol::ExecutionState::Running,
        life,
        seq: 1,
        edit: false,
        rumi: false,
        watch: None,
        relay_path: Vec::new(),
        loop_on: false,
        loop_max: 0,
        loop_total: None,
        parent: String::new(),
        iter: 1,
        task: true,
        review_of: String::new(),
        chat: false,
        isolated_stop: false,
        managed: true,
        submission_id: String::new(),
        accepted_ms,
        offline_since_ms: None,
        heartbeat_ms: 0,
        foreground: false,
        priority: 0,
        resources: Vec::new(),
        depends_on: Vec::new(),
        held: false,
        aide_wait: None,
    }
}

#[tokio::test]
async fn terminal_job_projection_and_restart_reconcile_stale_running_snapshots() {
    use task::TaskStatus;
    let data = crate::test_util::scratch();
    let cases = [
        ("cleared", "", false, TaskStatus::Paused),
        ("cleared", "", true, TaskStatus::Done),
        ("done", "", true, TaskStatus::Done),
        ("done", "", false, TaskStatus::Paused),
        ("accepted", "", false, TaskStatus::Paused),
        ("accepted", "", true, TaskStatus::Done),
        ("error", "fiction failure", false, TaskStatus::Failed),
        (
            "error",
            crate::protocol::STOPPED,
            false,
            TaskStatus::Cancelled,
        ),
        ("paused", "", false, TaskStatus::Paused),
        ("cancelled", "", false, TaskStatus::Cancelled),
    ];
    for (index, (phase, result, verified, _)) in cases.iter().enumerate() {
        let id = format!("fiction-terminal-{index}");
        let job = format!("fiction-terminal-job-{index}");
        snapshot(&data, &id, TaskStatus::Running, "room");
        let mut record = task::load(&data, &id).unwrap();
        record.jobs.push(job.clone());
        record.created_ms = 1;
        record.updated_ms = 30;
        if index % 2 == 1 {
            record.scope = "dm".into();
        }
        record.acceptance = vec!["fiction outcome".into()];
        if *phase == "cleared" {
            record.pending.push(task::PendingContinuation {
                parent: job.clone(),
                runner: "fiction-worker".into(),
                text: "fiction stale continuation".into(),
                ..Default::default()
            });
        }
        if *verified {
            record.acceptance_result = vec![task::AcceptanceResult {
                text: record.acceptance[0].clone(),
                result: "pass".into(),
                evidence: "fiction receipt".into(),
                ..Default::default()
            }];
        }
        task::save(&data, &record).unwrap();
        jobs::persist_meta(
            &data,
            &job,
            "fiction-owner",
            "fiction-worker",
            phase,
            "fiction goal",
            result,
            20,
            &id,
            1,
            "task",
            &record.scope,
            "",
        );
    }
    // Both an event-backed root and a snapshot-only root must settle.
    row(&data, "fiction-terminal-0", "", "continue", "task", 10);
    for (index, (_, _, _, expected)) in cases.iter().enumerate() {
        let id = format!("fiction-terminal-{index}");
        assert_eq!(
            task::list(&data)
                .iter()
                .find(|record| record.id == id)
                .unwrap()
                .status,
            *expected
        );
        assert_eq!(task::load(&data, &id).unwrap().status, TaskStatus::Running);
        assert_eq!(
            view(&data, "fiction-owner")
                .iter()
                .find(|task| task.id == id)
                .and_then(|task| TaskStatus::from_phase(&task.status, &task.result)),
            Some(*expected)
        );
    }
    // Loading repairs disk before any client subscribes or a new job event arrives.
    for _ in 0..2 {
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        assert!(hub.inner.lock().await.jobs.is_empty());
        for (index, (_, _, _, expected)) in cases.iter().enumerate() {
            let id = format!("fiction-terminal-{index}");
            let record = task::load(&data, &id).unwrap();
            assert_eq!(record.status, *expected);
            assert!(record.pending.is_empty());
        }
        hub.shutdown().await;
    }
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn startup_projects_paused_snapshot_over_stale_inflight_job_phase() {
    let data = crate::test_util::scratch();
    snapshot(
        &data,
        "fiction-paused-root",
        task::TaskStatus::Paused,
        "room",
    );
    row(&data, "fiction-paused-root", "", "inflight", "task", 1);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    hub.shutdown().await;
    let rows = jobs::query(
        &data,
        &jobs::JobQuery {
            id: Some("fiction-paused-root".into()),
            limit: 1,
        },
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].phase, "paused");
    assert_eq!(rows[0].result, task::ORPHAN_NOTE);
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn settle_does_not_reproject_paused_jobs_on_each_tick() {
    let data = crate::test_util::scratch();
    snapshot(
        &data,
        "fiction-paused-root",
        task::TaskStatus::Paused,
        "room",
    );
    row(&data, "fiction-paused-root", "", "inflight", "task", 1);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    // 启动投影会把 inflight 写成 paused。再写一条更新的 inflight，settle 不应再次覆盖。
    // 持锁避免 cron 的存活核对插入；时间戳必须晚于投影写入的 now_ms。
    {
        let mut inner = hub.inner.lock().await;
        row(
            &data,
            "fiction-paused-root",
            "",
            "inflight",
            "task",
            now_ms().saturating_add(1_000),
        );
        inner.settle_answered_confirmations();
        let rows = jobs::query(
            &data,
            &jobs::JobQuery {
                id: Some("fiction-paused-root".into()),
                limit: 1,
            },
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].phase, "inflight");
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn startup_pauses_orphan_running_task_with_execution_lost_reason() {
    let data = crate::test_util::scratch();
    snapshot(
        &data,
        "fiction-orphan-running",
        task::TaskStatus::Running,
        "room",
    );
    row(&data, "fiction-orphan-running", "", "inflight", "task", 1);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    hub.shutdown().await;
    let record = task::load(&data, "fiction-orphan-running").unwrap();
    assert_eq!(record.status, task::TaskStatus::Paused);
    assert!(record.result.contains(task::EXECUTION_LOST_NOTE));
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn liveness_reconcile_keeps_live_inflight_task_unchanged() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        inner
            .join(
                &Outbox::new(),
                ClientMsg::Join {
                    name: "fiction-worker".into(),
                    token: String::new(),
                    agent: true,
                    editor: false,
                    silent: false,
                    device: "fiction-device".into(),
                    client_kind: ClientKind::Desktop,
                    session: String::new(),
                },
            )
            .unwrap();
        let mut flags = AskFlags::task(None);
        flags.task = true;
        flags.managed = true;
        flags.loop_on = false;
        flags.goal = Some("fiction goal".into());
        let job_id = inner
            .assign(
                "fiction-worker",
                Scope::Room,
                "fiction-owner",
                None,
                "fiction goal".into(),
                flags,
            )
            .unwrap();
        let task_id = crate::jobs::task::owner(&data, &job_id).unwrap_or(job_id.clone());
        let before = task::load(&data, &task_id).unwrap();
        assert_eq!(before.status, task::TaskStatus::Running);
        inner.reconcile_running_task_liveness(None, now_ms());
        let after = task::load(&data, &task_id).unwrap();
        assert_eq!(after.status, task::TaskStatus::Running);
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn liveness_reconcile_keeps_inflight_task_with_heartbeat_and_no_progress_rows() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        let id = "fiction-heartbeat-no-progress";
        let accepted_ms = now_ms().saturating_sub(RUNNER_HEARTBEAT_LEASE_MS + 10_000);
        snapshot(&data, id, task::TaskStatus::Running, "room");
        inner.jobs.insert(
            id.into(),
            synthetic_managed_job(id, Life::Inflight, accepted_ms),
        );
        inner.on_client(
            "fiction-worker",
            ClientMsg::TaskEvent {
                job_id: id.into(),
                action: "job_heartbeat".into(),
                target: String::new(),
                result: String::new(),
            },
        );
        let heartbeat = inner.jobs[id].heartbeat_ms;
        assert!(heartbeat > accepted_ms);
        inner.reconcile_running_task_liveness(
            None,
            heartbeat.saturating_add(RUNNER_HEARTBEAT_LEASE_MS - 1),
        );
        assert!(inner.jobs.contains_key(id));
        assert_eq!(
            task::load(&data, id).unwrap().status,
            task::TaskStatus::Running
        );
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn liveness_reconcile_pauses_task_when_heartbeat_and_progress_both_stale() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        let id = "fiction-heartbeat-stale";
        let accepted_ms = now_ms().saturating_sub(RUNNER_HEARTBEAT_LEASE_MS + 10_000);
        snapshot(&data, id, task::TaskStatus::Running, "room");
        inner.jobs.insert(
            id.into(),
            synthetic_managed_job(id, Life::Inflight, accepted_ms),
        );
        inner.reconcile_running_task_liveness(
            None,
            accepted_ms.saturating_add(RUNNER_HEARTBEAT_LEASE_MS + 1),
        );
        assert!(!inner.jobs.contains_key(id));
        let saved = task::load(&data, id).unwrap();
        assert_eq!(saved.status, task::TaskStatus::Paused);
        assert!(saved.result.contains(task::EXECUTION_LOST_NOTE));
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn liveness_reconcile_keeps_runner_queued_task_with_heartbeat() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        let id = "fiction-runner-queued-heartbeat";
        let accepted_ms = now_ms().saturating_sub(RUNNER_HEARTBEAT_LEASE_MS + 10_000);
        snapshot(&data, id, task::TaskStatus::Running, "room");
        inner.jobs.insert(
            id.into(),
            synthetic_managed_job(id, Life::Queued, accepted_ms),
        );
        inner.on_client(
            "fiction-worker",
            ClientMsg::TaskEvent {
                job_id: id.into(),
                action: "job_heartbeat".into(),
                target: String::new(),
                result: String::new(),
            },
        );
        let heartbeat = inner.jobs[id].heartbeat_ms;
        assert!(heartbeat > accepted_ms);
        inner.reconcile_running_task_liveness(
            None,
            heartbeat.saturating_add(RUNNER_HEARTBEAT_LEASE_MS - 1),
        );
        assert!(inner.jobs.contains_key(id));
        assert!(inner.jobs[id].life == Life::Queued);
        assert_eq!(
            task::load(&data, id).unwrap().status,
            task::TaskStatus::Running
        );
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn auto_paused_orphan_task_can_resume() {
    let data = crate::test_util::scratch();
    snapshot(&data, "fiction-resume", task::TaskStatus::Running, "room");
    row(&data, "fiction-resume", "", "inflight", "task", 1);
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        inner
            .join(
                &Outbox::new(),
                ClientMsg::Join {
                    name: "fiction-worker".into(),
                    token: String::new(),
                    agent: true,
                    editor: false,
                    silent: false,
                    device: "fiction-device".into(),
                    client_kind: ClientKind::Desktop,
                    session: String::new(),
                },
            )
            .unwrap();
        inner
            .control_task("fiction-owner", "fiction-resume", TaskAction::Resume)
            .unwrap();
    }
    let resumed = task::load(&data, "fiction-resume").unwrap();
    assert!(matches!(
        resumed.status,
        task::TaskStatus::Queued | task::TaskStatus::Running
    ));
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
fn terminal_projection_preserves_newer_execution_and_explicit_control_states() {
    use task::TaskStatus;
    let data = crate::test_util::scratch();
    for (id, status) in [
        ("fiction-newer", TaskStatus::Running),
        ("fiction-stopped", TaskStatus::Cancelled),
        ("fiction-paused", TaskStatus::Paused),
        ("fiction-question", TaskStatus::Blocked),
    ] {
        snapshot(&data, id, status, "room");
        row(&data, id, "", "cleared", "task", 10);
    }
    let mut record = task::load(&data, "fiction-newer").unwrap();
    record.jobs.push("fiction-newer-child".into());
    task::save(&data, &record).unwrap();
    row(
        &data,
        "fiction-newer-child",
        "fiction-newer",
        "inflight",
        "task",
        20,
    );
    task::reconcile(&data).unwrap();
    for (id, expected) in [
        ("fiction-newer", TaskStatus::Running),
        ("fiction-stopped", TaskStatus::Cancelled),
        ("fiction-paused", TaskStatus::Paused),
        ("fiction-question", TaskStatus::Blocked),
    ] {
        assert_eq!(task::load(&data, id).unwrap().status, expected);
    }
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn listed_snapshots_keep_their_control_boundary_and_displayed_status() {
    use task::TaskStatus;
    for action in [TaskAction::Stop, TaskAction::Delete] {
        let data = crate::test_util::scratch();
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            row(&data, "fiction-conversation", "", "done", "", 1);
            row(&data, "fiction-parent", "", "accepted", "task", 2);
            snapshot(&data, "fiction-parent", TaskStatus::Done, "room");
            let cases = [
                ("fiction-root", "", "blocked", "task", TaskStatus::Blocked),
                (
                    "fiction-child",
                    "fiction-parent",
                    "accepted",
                    "task",
                    TaskStatus::Blocked,
                ),
                (
                    "fiction-chat",
                    "fiction-conversation",
                    "accepted",
                    "",
                    TaskStatus::Blocked,
                ),
                (
                    "fiction-orphan",
                    "fiction-missing",
                    "accepted",
                    "task",
                    TaskStatus::Blocked,
                ),
                ("fiction-plan", "", "planned", "", TaskStatus::Planned),
            ];
            for (id, parent, phase, kind, status) in cases {
                snapshot(&data, id, status, "room");
                if id != "fiction-plan" {
                    row(&data, id, parent, phase, kind, 3);
                }
            }
            let listed = task::list(&data);
            let shown = view(&data, "fiction-owner");
            for rec in &listed {
                let task = shown.iter().find(|task| task.id == rec.id).unwrap();
                assert_eq!(task.status, rec.status.as_str(), "{}", rec.id);
            }
            // Deleting a child must not clear its independent historical parent.
            inner
                .control_task("fiction-owner", "fiction-child", TaskAction::Delete)
                .unwrap();
            assert_eq!(
                view(&data, "fiction-owner")
                    .iter()
                    .find(|t| t.id == "fiction-parent")
                    .unwrap()
                    .status,
                "done",
            );
            for rec in listed {
                if rec.id == "fiction-child" {
                    continue;
                }
                let action = if rec.status == TaskStatus::Done {
                    TaskAction::Delete
                } else {
                    action
                };
                inner
                    .control_task("fiction-owner", &rec.id, action)
                    .unwrap();
                let saved = task::load(&data, &rec.id).unwrap();
                if action == TaskAction::Delete {
                    assert!(saved.deleted);
                    assert!(!view(&data, "fiction-owner").iter().any(|t| t.id == rec.id));
                } else {
                    assert_eq!(saved.status, TaskStatus::Cancelled);
                    assert_eq!(
                        view(&data, "fiction-owner")
                            .iter()
                            .find(|t| t.id == rec.id)
                            .unwrap()
                            .status,
                        "cancelled",
                    );
                    inner
                        .control_task("fiction-owner", &rec.id, TaskAction::Delete)
                        .unwrap();
                }
            }
            assert!(task::list(&data).is_empty());
            assert!(view(&data, "fiction-owner").is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn live_job_blocks_delete_even_when_snapshot_is_blocked_and_history_accepted() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        inner.clients.insert("fiction-worker".into(), Outbox::new());
        let mut flags = AskFlags::task(None);
        flags.managed = true;
        flags.loop_on = false;
        let id = inner
            .assign(
                "fiction-worker",
                Scope::Room,
                "fiction-owner",
                None,
                "fiction live goal".into(),
                flags,
            )
            .unwrap();
        let mut rec = task::load(&data, &id).unwrap();
        rec.status = task::TaskStatus::Blocked;
        task::save(&data, &rec).unwrap();
        row(&data, &id, "", "accepted", "task", now_ms());
        assert!(inner
            .control_task("fiction-owner", &id, TaskAction::Delete)
            .is_err());
        assert!(!task::load(&data, &id).unwrap().deleted);
        assert!(inner.jobs.contains_key(&id));
        inner
            .control_task("fiction-owner", &id, TaskAction::Stop)
            .unwrap();
        assert!(inner.jobs[&id].isolated_stop);
        inner.finish_inflight("fiction-worker", &id, Phase::Error, STOPPED.into());
        inner
            .control_task("fiction-owner", &id, TaskAction::Delete)
            .unwrap();
        assert!(view(&data, "fiction-owner").is_empty());
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}
#[tokio::test]
async fn control_resolves_historical_job_alias_without_crossing_private_task_boundary() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock().await;
        snapshot(&data, "fiction-private", task::TaskStatus::Blocked, "dm");
        for (id, parent, phase, ts) in [
            ("fiction-private", "fiction-missing", "continue", 1),
            ("fiction-middle", "fiction-private", "continue", 2),
            ("fiction-leaf", "fiction-middle", "accepted", 3),
        ] {
            jobs::persist_meta(
                &data,
                id,
                "fiction-owner",
                "fiction-worker",
                phase,
                "fiction goal",
                "",
                ts,
                parent,
                1,
                "task",
                "dm",
                "",
            );
        }
        assert!(view(&data, "fiction-stranger").is_empty());
        assert!(inner
            .control_task("fiction-stranger", "fiction-middle", TaskAction::Delete)
            .is_err());
        assert!(!task::load(&data, "fiction-private").unwrap().deleted);
        let shown = view(&data, "fiction-owner");
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].status, "blocked");
        assert_eq!(shown[0].job_id, "fiction-leaf");
        assert!(shown[0].jobs.iter().any(|id| id == "fiction-middle"));
        inner
            .control_task("fiction-owner", "fiction-middle", TaskAction::Delete)
            .unwrap();
        assert!(view(&data, "fiction-owner").is_empty());
        assert!(task::load(&data, "fiction-private").unwrap().deleted);
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}
