use super::*;
use crate::agent::job_loop::Verdict;
use crate::dispatch_log::{self, task};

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
                rumi_core::protocol::TaskConfirmation {
                    question: rumi_core::protocol::TaskQuestion {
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
        for kind in ["llm", "aide"] {
            let id = format!("fictional-manual-{kind}");
            snapshot(&data, &id, task::TaskStatus::Done, "room");
            row(&data, &id, "", "done", "task", 1);
            assert_eq!(task::list(&data).len(), if kind == "llm" { 1 } else { 2 });
            let mut record = task::load(&data, &id).unwrap();
            record.result = "fictional previous".into();
            record
                .external_links
                .push(rumi_core::protocol::TaskExternalLink {
                    kind: kind.into(),
                    r#ref: "fictional-session".into(),
                    open: if kind == "llm" {
                        "llm --resume fictional-session".into()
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
            assert!(!job.managed);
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
                crate::task_ops::ContinueRequest::decode(&text)
                    .unwrap()
                    .unwrap()
                    .session_id,
                "fictional-session"
            );
            // 任务仍在排队：追问不再被拒，写进任务线，起跑时带上。
            assert!(inner
                .continue_task("fiction-owner", &id, "duplicate")
                .is_ok());
            assert_eq!(inner.jobs.len(), 1);
            assert!(task::read_log(&data, &id)
                .iter()
                .any(|event| event["event"] == "followup_input" && event["note"] == "duplicate"));
            let request = crate::task_ops::ContinueRequest::decode(&job.text)
                .unwrap()
                .unwrap();
            assert_eq!(request.kind, kind);
            assert_eq!(request.session_id, "fictional-session");
            assert_eq!(request.previous, "fictional previous");
            inner.jobs.remove(&job.id);
            inner.settle(
                job.clone(),
                Phase::Done,
                "fictional next conclusion".into(),
                None,
            );
            assert!(inner.jobs.is_empty());
            let result = task::load(&data, &id).unwrap();
            assert_eq!(result.result, "fictional next conclusion");
            assert!(result.events.iter().any(|event| event.job_id == job.id
                && event.summary.contains("fictional input")
                && event.summary.contains("fictional next conclusion")));
            let logs = task::read_log(&data, &id);
            assert!(logs.iter().any(|event| event["event"] == "continue_result"
                && event["note"].as_str().unwrap().contains("fictional input")));
            assert_eq!(task::list(&data).len(), if kind == "llm" { 1 } else { 2 });
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

fn row(data: &std::path::Path, id: &str, parent: &str, phase: &str, kind: &str, ts: u64) {
    dispatch_log::persist_meta(
        data,
        id,
        "fiction-owner",
        "fiction-worker",
        phase,
        "fiction goal",
        "",
        ts,
        parent,
        kind,
        "room",
        "",
    );
}

/// 门禁测试用的假 job：只关心 id / owner 归属，其它字段取默认值。
fn gate_job(id: &str) -> Job {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "scope": "room",
        "asker": "gate-owner",
        "runner": "gate-worker",
        "host": "",
        "execution_device": "",
        "to": null,
        "text": "只读核查",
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
        "task": true,
        "review_of": "",
        "chat": false,
        "isolated_stop": false,
        "managed": false,
        "submission_id": "",
        "foreground": false,
        "priority": 0,
        "resources": [],
        "depends_on": [],
        "held": false
    }))
    .unwrap()
}

fn gate_record(id: &str, kind: task::TaskKind) -> task::TaskRecord {
    task::TaskRecord {
        id: id.into(),
        title: "门禁样本卡".into(),
        goal: "门禁样本卡".into(),
        status: task::TaskStatus::Running,
        kind,
        scope: "room".into(),
        runner: "gate-worker".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn completion_gate_keeps_read_only_card_that_only_mentions_paths() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let job = gate_job("gate-read-only");
    task::save(&data, &gate_record(&job.id, task::TaskKind::Simple)).unwrap();
    // 正文同时命中「改动路径」与带点带斜杠的路径，正是旧启发式的误伤组合。
    let full = "只读核查完毕，未改任何文件\n改动路径：engineering/changes/buffet-v1/lib/api-manifest.json\n结论：清单与实现一致";
    let inner = hub.inner.lock().await;
    let verdict = inner.enforce_completion_gate(&job, Phase::Done, full, Verdict::Pass);
    assert!(
        matches!(verdict, Verdict::Pass),
        "非 Planned 的只读卡不该被打回：{verdict:?}"
    );
    drop(inner);
    hub.shutdown().await;
}

#[tokio::test]
async fn completion_gate_still_blocks_planned_card_without_steps() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let job = gate_job("gate-planned");
    task::save(&data, &gate_record(&job.id, task::TaskKind::Planned)).unwrap();
    let inner = hub.inner.lock().await;
    let verdict =
        inner.enforce_completion_gate(&job, Phase::Done, "改完了，已跑通本地单测", Verdict::Pass);
    match verdict {
        Verdict::Blocked { reason } => {
            assert!(reason.contains("缺少 rumi_plan"), "原因不对：{reason}")
        }
        other => panic!("缺 plan 的编码卡仍应被打回：{other:?}"),
    }
    drop(inner);
    hub.shutdown().await;
}

#[tokio::test]
async fn gate_cancels_same_chain_only_when_a_confirmation_exists() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    for (id, parent) in [("gate-chain-a", ""), ("gate-chain-b", "gate-chain-a")] {
        task::on_job(
            &data,
            &task::JobEvent {
                id,
                parent,
                from: "gate-owner",
                runner: "gate-worker",
                phase: "queued",
                text: "门禁样本卡",
                kind: "task",
                scope: "room",
                ts: 1,
                ..Default::default()
            },
        )
        .unwrap();
    }
    let mut requester = gate_job("gate-chain-a");
    requester.life = Life::Inflight;
    let mut sibling = gate_job("gate-chain-b");
    sibling.life = Life::Inflight;
    let mut inner = hub.inner.lock().await;
    inner.jobs.insert(requester.id.clone(), requester);
    inner.jobs.insert(sibling.id.clone(), sibling);

    // 没有待决确认：只是这一条卡住，同链在途任务不动。
    inner.stop_chain_on_pending_gate("gate-chain-a", "gate-chain-a");
    assert!(
        inner
            .jobs
            .get("gate-chain-b")
            .is_some_and(|job| !job.isolated_stop),
        "无待决却停了同链在途任务"
    );

    // 真有待决确认：才停同链。
    let mut record = task::load(&data, "gate-chain-a").unwrap();
    record.status = task::TaskStatus::Blocked;
    record.confirmation = Some(rumi_core::protocol::TaskConfirmation {
        question: rumi_core::protocol::TaskQuestion {
            id: "gate-question".into(),
            version: "gate-question-version".into(),
            prompt: "要不要继续".into(),
            allow_input: true,
            ..Default::default()
        },
        answer: None,
        step: 0,
        withdrawn: false,
    });
    task::save(&data, &record).unwrap();
    inner.stop_chain_on_pending_gate("gate-chain-a", "gate-chain-a");
    assert!(
        inner
            .jobs
            .get("gate-chain-b")
            .is_some_and(|job| job.isolated_stop),
        "有待决却没停同链在途任务"
    );
    drop(inner);
    hub.shutdown().await;
}
