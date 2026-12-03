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

/// 改派前补上下文：卡面只有一句结论的卡挂上当前会话链接与一句提示，正文充实的卡不动。
#[tokio::test]
async fn reassign_links_current_session_only_for_context_driven_card() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let context_goal = "这个先记问题，暂时不处理";
    let detail_goal = "把待答记录的判定收进 pending_question.rs，补测试后跑 cargo test --lib";
    {
        let mut inner = hub.inner.lock().await;
        for (name, agent, editor, device) in [
            ("fiction-owner", false, true, "fiction-owner-device"),
            ("fiction-worker", true, false, "fiction-worker-device"),
            ("fiction-next", true, false, "fiction-next-device"),
        ] {
            inner
                .join(
                    &Outbox::new(),
                    ClientMsg::Join {
                        name: name.into(),
                        token: String::new(),
                        agent,
                        editor,
                        silent: false,
                        device: device.into(),
                        client_kind: ClientKind::Desktop,
                        session: String::new(),
                    },
                )
                .unwrap();
        }
        for (id, goal) in [
            ("fiction-context", context_goal),
            ("fiction-detail", detail_goal),
        ] {
            task::save(
                &data,
                &task::TaskRecord {
                    id: id.into(),
                    title: id.into(),
                    goal: goal.into(),
                    original_request: goal.into(),
                    status: task::TaskStatus::Paused,
                    scope: "room".into(),
                    source: task::TaskSource {
                        from: "fiction-owner".into(),
                        ..Default::default()
                    },
                    runner: "fiction-worker".into(),
                    aide_sessions: vec![crate::aide::AideSession {
                        session_id: "fiction-session".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
            row(&data, id, "", "queued", "task", 1);
            assert!(
                task::load(&data, id).unwrap().external_links.is_empty(),
                "{id} 建卡时不该已有外链"
            );
            inner
                .reassign_task("fiction-owner", id, "fiction-next")
                .unwrap();
        }
    }
    hub.shutdown().await;

    let context = task::load(&data, "fiction-context").unwrap();
    assert!(
        context
            .external_links
            .iter()
            .any(|link| link.kind == "aide" && link.r#ref == "fiction-session"),
        "上下文驱动的卡没挂上当前会话：{:?}",
        context.external_links
    );
    // 不搬对话原文：卡面除原句外只多这一句提示
    assert_eq!(
        context.goal,
        format!("{context_goal}\n\n{}", task::SESSION_ORIGIN_NOTE)
    );
    assert!(task::read_log(&data, "fiction-context")
        .iter()
        .any(|line| line["event"] == "session_context"));

    let detail = task::load(&data, "fiction-detail").unwrap();
    // 正文充实的卡：卡面原样不动，不补提示。卡上唯一那条会话链接来自 on_job 的
    // 自动注册（任何 job 事件都会挂），跟改派的判定无关，不该再多出第二条。
    assert_eq!(detail.goal, detail_goal);
    assert!(!detail.goal.contains(task::SESSION_ORIGIN_NOTE));
    let aide: Vec<_> = detail
        .external_links
        .iter()
        .filter(|link| link.kind == "aide")
        .collect();
    assert_eq!(aide.len(), 1, "改派不该给正文充实的卡再挂会话：{aide:?}");
    assert!(!task::read_log(&data, "fiction-detail")
        .iter()
        .any(|line| line["event"] == "session_context"));

    std::fs::remove_dir_all(data).unwrap();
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

#[tokio::test]
async fn cron_cards_keep_their_own_slot_apart_from_user_tasks() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut inner = hub.inner.lock().await;
    let mut cron = gate_job("1a23976b053-c01");
    cron.cron = true;
    cron.life = Life::Inflight;
    let mut task = gate_job("1a23976b053-t01");
    task.life = Life::Inflight;
    inner.jobs.insert(cron.id.clone(), cron);
    inner.jobs.insert(task.id.clone(), task);
    // 分池：定时卡与用户任务各算各的，互不占用对方槽位。
    assert_eq!(inner.node_cron_count(""), 1);
    assert_eq!(inner.node_task_count(""), 1);
    assert_eq!(inner.node_background_count(""), 2);
    // 专用槽缺省 1：cron 已满时不再放第二张定时卡。
    assert_eq!(inner.node_cron_limit("").unwrap(), 1);
}

#[tokio::test]
async fn chat_message_naming_an_inflight_card_attaches_to_that_card() {
    let data = crate::test_util::scratch();
    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let mut inner = hub.inner.lock().await;
    let mut live = gate_job("1a23976b053-a11");
    live.life = Life::Inflight;
    let mut done = gate_job("1a23976b053-b22");
    done.life = Life::Queued;
    inner.jobs.insert(live.id.clone(), live);
    inner.jobs.insert(done.id.clone(), done);
    assert_eq!(
        inner
            .inflight_card_in("看看 1a23976b053-a11 的进展")
            .as_deref(),
        Some("1a23976b053-a11")
    );
    // 已结束的卡不投：照常走新轮次。
    assert_eq!(inner.inflight_card_in("1a23976b053-b22 怎么样了"), None);
    assert_eq!(inner.inflight_card_in("这句没有卡号"), None);
}
