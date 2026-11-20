use super::*;
use crate::jobs::{self, task};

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
