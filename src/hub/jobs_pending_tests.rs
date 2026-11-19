use super::*;
use crate::jobs::task::{self, TaskStatus};
use crate::protocol::{TaskAction, TaskAnswer, TaskConfirmation, TaskQuestion};
use crate::wire::write_msg;

async fn hub() -> Hub {
    let data = std::env::temp_dir().join(format!("rumi-pending-fiction-{}", nid()));
    start_hub("127.0.0.1", 0, String::new(), data)
        .await
        .unwrap()
}

fn blocked_task(inner: &mut Inner) -> Job {
    inner.clients.insert("fiction-worker".into(), Outbox::new());
    inner.clients.insert("fiction-owner".into(), Outbox::new());
    let mut flags = AskFlags::task(None);
    flags.task = true;
    let id = inner
        .assign(
            "fiction-worker",
            Scope::Room,
            "fiction-owner",
            None,
            "虚构任务".into(),
            flags,
        )
        .unwrap();
    let job = inner.jobs.remove(&id).unwrap();
    inner.archive(&job, "blocked", "fiction-worker 卡住了：虚构历史正文");
    job
}

fn question(job: &Job) -> TaskConfirmation {
    TaskConfirmation {
        question: TaskQuestion {
            id: job.id.clone(),
            version: "fiction-version".into(),
            prompt: "虚构材料采用星砂还是月石？\n请说明用途。".into(),
            allow_input: true,
            ..Default::default()
        },
        answer: None,
        step: 0,
        withdrawn: false,
    }
}

fn followup(inner: &mut Inner) -> Job {
    let mut flags = AskFlags::task(None);
    flags.foreground = true;
    let id = inner
        .assign(
            "fiction-worker",
            Scope::Room,
            "fiction-owner",
            None,
            "按明确要求继续虚构任务".into(),
            flags,
        )
        .unwrap();
    inner.jobs[&id].clone()
}

fn continue_task(inner: &mut Inner, front: &Job, root: &Job) {
    inner.finish_inflight(
        &front.runner,
        &front.id,
        Phase::Done,
        format!(
            "RUMI_LOOP {{\"decision\":\"continue\",\"task\":\"继续虚构任务\",\"task_id\":\"{}\",\"kind\":\"task\"}}",
            root.id
        ),
    );
}

fn continue_with_technical_error(inner: &mut Inner, front: &Job, root: &Job, reason: &str) {
    inner.finish_inflight(
        &front.runner,
        &front.id,
        Phase::Done,
        format!(
            "RUMI_LOOP {{\"decision\":\"continue\",\"task\":\"技术障碍，不是产品取舍。真实错误：{reason}。先查证已有工具结果；同一路径最多两次且无新证据必须换路，修复工具桥、使用替代工具、交接已挂载且有能力的执行者或在授权范围内创造缺失环境。用户已要求创造环境时须实际尝试并留证据，不能同文再次 blocked。副作用未知不得盲目重放；保留真实错误，不得改称业务环境缺失。\",\"task_id\":\"{}\",\"kind\":\"task\"}}",
            root.id
        ),
    );
}

fn notices(inner: &Inner) -> Vec<String> {
    inner
        .room
        .iter()
        .filter_map(|line| match line {
            Hist::Sys { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn pending_confirmation_prevents_review_and_resumes_only_after_fiction_answer() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        inner.clients.insert("fiction-host".into(), Outbox::new());
        inner.editor = Some("fiction-host".into());
        inner.clients.insert("fiction-worker".into(), Outbox::new());
        inner.clients.insert("fiction-owner".into(), Outbox::new());
        let id = inner
            .assign(
                "fiction-worker",
                Scope::Room,
                "fiction-owner",
                None,
                "虚构星砂接口任务".into(),
                AskFlags::task(None),
            )
            .unwrap();
        let source = inner.jobs[&id].clone();
        inner.finish_inflight(
            &source.runner,
            &id,
            Phase::Done,
            r#"RUMI_LOOP {"kind":"task","decision":"blocked","blocker_kind":"information","reason":"缺虚构星砂接口","question":{"prompt":"请提供虚构星砂接口路径与请求体","options":[],"allow_input":true}}"#.into(),
        );
        let blocked = task::load(&data, &id).unwrap();
        let confirmation = blocked.confirmation.as_ref().unwrap();
        assert_eq!(blocked.status, TaskStatus::Blocked);
        assert!(inner.jobs.is_empty(), "真待决不能生成评审或续派");
        assert!(inner.reviews.is_empty());
        inner.queue_review(&source, Phase::Blocked, "虚构重复回传");
        inner.deliver_reviews();
        inner.schedule();
        assert!(inner.jobs.is_empty());
        assert!(load_disk(&data).3.is_empty());
        assert_eq!(task::load(&data, &id).unwrap(), blocked);
        inner
            .answer_task(
                "fiction-owner",
                &TaskAnswer {
                    task_id: id.clone(),
                    question_id: confirmation.question.id.clone(),
                    version: confirmation.question.version.clone(),
                    submission_id: "fiction-stardust-answer".into(),
                    text: "/fiction/stardust 与虚构请求体".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let next = inner.jobs.values().next().unwrap();
        assert_eq!(inner.jobs.len(), 1);
        assert_eq!(next.parent, id);
        assert_eq!(next.runner, "fiction-worker");
        assert!(next.review_of.is_empty());
        assert!(next.life == Life::Inflight);
        assert!(next.text.contains("/fiction/stardust"));
        inner.schedule();
        assert_eq!(inner.jobs.len(), 1, "答复仅续派一次");
        assert!(inner.reviews.is_empty());
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn pending_confirmation_retires_queued_fiction_reviews_even_without_editor() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for recovery in ["schedule", "delivery", "answer"] {
            inner.clients.insert("fiction-host".into(), Outbox::new());
            inner.editor = Some("fiction-host".into());
            let root = blocked_task(&mut inner);
            inner.clients.remove(&root.runner);
            let mut slots = Vec::new();
            for n in 0..crate::protocol::BACKGROUND_SLOTS {
                let runner = format!("fiction-slot-{n}");
                inner.clients.insert(runner.clone(), Outbox::new());
                slots.push(
                    inner
                        .assign(
                            &runner,
                            Scope::Room,
                            "fiction-owner",
                            None,
                            "虚构占槽任务".into(),
                            AskFlags::task(None),
                        )
                        .unwrap(),
                );
            }
            inner.queue_review(&root, Phase::Blocked, "虚构旧回传");
            let review = inner
                .jobs
                .values()
                .find(|job| job.review_of == root.id)
                .unwrap()
                .clone();
            assert!(review.life == Life::Queued);
            assert!(super::scheduler::load_queue(&data)
                .unwrap()
                .contains_key(&review.id));
            let mut record = task::load(&data, &root.id).unwrap();
            record.status = TaskStatus::Blocked;
            record.confirmation = Some(question(&root));
            task::save(&data, &record).unwrap();
            for slot in slots {
                inner.jobs.remove(&slot);
            }
            inner.editor = None;
            inner.clients.remove("fiction-host");
            let before = notices(&inner);
            match recovery {
                "schedule" => inner.schedule(),
                "delivery" => inner.deliver_reviews(),
                "answer" => {
                    let question = &record.confirmation.as_ref().unwrap().question;
                    inner
                        .answer_task(
                            "fiction-owner",
                            &TaskAnswer {
                                task_id: root.id.clone(),
                                question_id: question.id.clone(),
                                version: question.version.clone(),
                                submission_id: format!("fiction-answer-{}", root.id),
                                text: "虚构月石".into(),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert!(!inner.jobs.contains_key(&review.id), "{recovery}");
            assert!(!inner.reviews.contains_key(&root.id), "{recovery}");
            assert!(super::scheduler::load_queue(&data).unwrap().is_empty());
            assert!(load_disk(&data).3.is_empty());
            let after = task::load(&data, &root.id).unwrap();
            if recovery == "answer" {
                assert_eq!(after.status, TaskStatus::Queued);
                assert!(after.confirmation.as_ref().unwrap().answer.is_some());
                assert_eq!(after.pending.len(), 1);
                inner.clients.insert(root.runner.clone(), Outbox::new());
                inner.schedule();
                let next = inner.jobs.values().next().unwrap();
                assert_eq!(next.runner, root.runner);
                assert!(next.review_of.is_empty());
                assert!(next.life == Life::Inflight);
                let next_id = next.id.clone();
                inner.jobs.remove(&next_id);
            } else {
                assert_eq!(after.status, TaskStatus::Blocked);
                assert_eq!(after.confirmation, record.confirmation);
            }
            assert_eq!(after.result, record.result);
            assert_eq!(notices(&inner), before, "收回评审不重复问人");
            inner.schedule();
            inner.deliver_reviews();
            assert!(inner.jobs.is_empty(), "不能复活旧评审");
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn pending_confirmation_ignores_late_fiction_review_continue_and_handoff() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        inner.clients.insert("fiction-host".into(), Outbox::new());
        inner.editor = Some("fiction-host".into());
        for decision in [
            r#""decision":"continue","task":"再次索要虚构接口""#,
            r#""decision":"handoff","to":"fiction-worker","task":"再次索要虚构接口""#,
        ] {
            let root = blocked_task(&mut inner);
            inner.queue_review(&root, Phase::Blocked, "虚构迟到评审");
            let review = inner
                .jobs
                .values()
                .find(|job| job.review_of == root.id)
                .unwrap()
                .clone();
            let mut record = task::load(&data, &root.id).unwrap();
            record.status = TaskStatus::Blocked;
            record.confirmation = Some(question(&root));
            task::save(&data, &record).unwrap();
            inner.finish_inflight(
                job_host(&review),
                &review.id,
                Phase::Done,
                format!("RUMI_LOOP {{\"kind\":\"task\",{decision}}}"),
            );
            assert!(inner.jobs.is_empty());
            assert!(inner.reviews.is_empty());
            let after = task::load(&data, &root.id).unwrap();
            assert_eq!(after.confirmation, record.confirmation);
            assert_eq!(after.result, record.result);
            assert_eq!(after.status, TaskStatus::Blocked);
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn mark_blocked_without_pending_question_only_archives_and_tells() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        inner.clients.insert("fiction-watch".into(), Outbox::new());
        for state in ["absent", "answered", "withdrawn"] {
            let mut root = blocked_task(&mut inner);
            root.watch = Some("fiction-watch".into());
            let mut record = task::load(&data, &root.id).unwrap();
            if state != "absent" {
                let mut confirmation = question(&root);
                if state == "answered" {
                    confirmation.answer = Some(TaskAnswer {
                        task_id: root.id.clone(),
                        question_id: root.id.clone(),
                        text: "虚构回答".into(),
                        ..Default::default()
                    });
                } else {
                    confirmation.withdrawn = true;
                }
                record.confirmation = Some(confirmation);
            }
            task::save(&data, &record).unwrap();
            for reason in [
                "虚构等待原因",
                "fiction-worker 卡住了：虚构正文",
                "虚构正文 待确认",
            ] {
                let before = notices(&inner);
                inner.mark_blocked(&root, reason);
                assert_eq!(notices(&inner), before, "{state}: {reason}");
                let record = task::load(&data, &root.id).unwrap();
                assert_eq!(record.status, TaskStatus::Paused);
                assert_eq!(record.result, reason);
                assert!(!inner.task_has_pending_gate(&root.id));
                let watcher = inner.clients["fiction-watch"].inner.lock().unwrap();
                assert!(watcher.q.iter().any(|item| matches!(
                    serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                    ServerMsg::Prog { job_id, phase: Phase::Blocked, text, .. }
                        if job_id == root.id && text == reason
                )));
            }
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn blocked_without_pending_question_dispatches_foreground_followup() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for state in ["absent", "answered", "withdrawn"] {
            let root = blocked_task(&mut inner);
            let mut record = task::load(&data, &root.id).unwrap();
            if state != "absent" {
                let mut confirmation = question(&root);
                if state == "answered" {
                    confirmation.answer = Some(TaskAnswer {
                        task_id: root.id.clone(),
                        question_id: root.id.clone(),
                        text: "虚构回答".into(),
                        ..Default::default()
                    });
                } else {
                    confirmation.withdrawn = true;
                }

                record.confirmation = Some(confirmation);
            }
            let front = followup(&mut inner);
            task::save(&data, &record).unwrap();
            assert_eq!(record.status, TaskStatus::Paused);
            assert!(!inner.task_has_pending_gate(&root.id), "{state}");
            continue_task(&mut inner, &front, &root);
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == root.id)
                .expect("blocked 历史叶子和正文不能阻止派发");
            assert!(next.life == Life::Inflight, "{state}");
            let worker = inner.clients["fiction-worker"].inner.lock().unwrap();
            assert!(worker.q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                ServerMsg::Job { job_id, .. } if job_id == next.id
            )));
            drop(worker);
            let next_id = next.id.clone();
            inner.jobs.remove(&next_id);
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn manual_pause_or_stop_prevents_auto_continue_dispatch() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for state in ["paused", "cancelled"] {
            let root = blocked_task(&mut inner);
            if state == "paused" {
                crate::jobs::control::record(&data, &root.id, TaskAction::Pause, "alice", &root.id)
                    .unwrap();
            } else {
                crate::jobs::control::record(&data, &root.id, TaskAction::Stop, "alice", &root.id)
                    .unwrap();
            }
            let front = followup(&mut inner);
            continue_task(&mut inner, &front, &root);
            assert!(
                !inner.jobs.values().any(|job| job.parent == root.id),
                "{state} 后不得自动续派"
            );
            let saved = task::load(&data, &root.id).unwrap();
            if state == "paused" {
                assert_eq!(saved.status, TaskStatus::Paused);
                assert!(saved.pause_req);
            } else {
                assert_eq!(saved.status, TaskStatus::Cancelled);
            }
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn consecutive_empty_continue_turns_blocked_without_respawn_loop() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.status = TaskStatus::Running;
        record.pause_req = false;
        task::save(&data, &record).unwrap();
        let front = followup(&mut inner);
        continue_task(&mut inner, &front, &root);
        let next = inner
            .jobs
            .values()
            .find(|job| job.parent == root.id)
            .cloned()
            .expect("第一次空返回允许一次重试");
        inner.finish_inflight(
            &next.runner,
            &next.id,
            Phase::Done,
            format!(
                "RUMI_LOOP {{\"decision\":\"continue\",\"task\":\"继续虚构任务\",\"task_id\":\"{}\",\"kind\":\"task\"}}",
                root.id
            ),
        );
        assert!(
            !inner.jobs.values().any(|job| job.parent == root.id),
            "连续空返回应停止续派"
        );
        let saved = task::load(&data, &root.id).unwrap();
        assert_eq!(saved.status, TaskStatus::Blocked);
        assert!(saved.result.contains("连续 2 次空返回"));
        assert_eq!(saved.empty_continue_streak, 2);
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn preflight_place_error_blocks_without_second_continue() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.status = TaskStatus::Running;
        record.pause_req = false;
        task::save(&data, &record).unwrap();
        let front = followup(&mut inner);
        continue_with_technical_error(
            &mut inner,
            &front,
            &root,
            "工作目录不存在：/Users/sm0397/Documents/GitHub/max-restaurant",
        );
        assert!(
            !inner.jobs.values().any(|job| job.parent == root.id),
            "执行前路径错误应立即停续跑"
        );
        let saved = task::load(&data, &root.id).unwrap();
        assert_eq!(saved.status, TaskStatus::Blocked);
        assert!(saved.result.contains("工作目录不存在"));
        assert_eq!(saved.technical_continue_streak, 1);
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn same_technical_error_streak_blocks_on_repeat() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.status = TaskStatus::Running;
        record.pause_req = false;
        record.technical_continue_error = "工具桥连接失败".into();
        record.technical_continue_streak = 1;
        task::save(&data, &record).unwrap();
        let front = followup(&mut inner);
        continue_with_technical_error(&mut inner, &front, &root, "工具桥连接失败");
        assert!(
            !inner.jobs.values().any(|job| job.parent == root.id),
            "同错重复应直接阻断"
        );
        let saved = task::load(&data, &root.id).unwrap();
        assert_eq!(saved.status, TaskStatus::Blocked);
        assert!(saved.result.contains("工具桥连接失败"));
        assert_eq!(saved.technical_continue_streak, 2);
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn real_pending_question_blocks_before_archive_and_shows_question() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let confirmation = question(&root);
        let mut record = task::load(&data, &root.id).unwrap();
        // The confirmation, not the coarse task status, owns the gate.
        record.status = TaskStatus::Running;
        record.confirmation = Some(confirmation.clone());
        task::save(&data, &record).unwrap();
        let front = followup(&mut inner);
        let before = notices(&inner).len();
        assert!(inner.task_has_pending_gate(&root.id));
        continue_task(&mut inner, &front, &root);
        assert!(!inner.jobs.values().any(|job| job.parent == root.id));
        assert_eq!(
            task::load(&data, &root.id).unwrap().confirmation,
            Some(confirmation.clone()),
            "拦截续跑不得先归档并清掉原问题"
        );
        let messages = notices(&inner);
        let added = &messages[before..];
        assert_eq!(added.len(), 1);
        assert!(added[0].contains(&confirmation.question.prompt));
        assert!(!added[0].contains("卡住了"));
        assert!(added[0].ends_with(" 待确认"), "复用黄色 ? 系统提示");
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn same_pending_question_only_notifies_once_across_followups() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.confirmation = Some(question(&root));
        task::save(&data, &record).unwrap();
        let before = notices(&inner).len();
        inner.mark_blocked(&root, "虚构等待原因");
        inner.mark_blocked(&root, "fiction-worker 卡住了：不同正文 待确认");
        assert_eq!(
            task::load(&data, &root.id).unwrap().confirmation,
            record.confirmation,
            "重复阻塞不得改写结构化问题"
        );
        assert_eq!(
            &notices(&inner)[before..],
            &[format!("{} 待确认", question(&root).question.prompt)]
        );
        for _ in 0..2 {
            let front = followup(&mut inner);
            continue_task(&mut inner, &front, &root);
        }
        assert_eq!(notices(&inner).len() - before, 1);
        assert!(inner.jobs.is_empty());
        let mut record = task::load(&data, &root.id).unwrap();
        record.confirmation.as_mut().unwrap().question.version = "fiction-new-version".into();
        task::save(&data, &record).unwrap();
        let front = followup(&mut inner);
        continue_task(&mut inner, &front, &root);
        assert_eq!(notices(&inner).len() - before, 2, "新版本问题应重新提示");
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn resolved_confirmation_view_ignores_historical_blocked_and_preserves_latest_result() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for state in ["answered", "withdrawn", "pending"] {
            let root = blocked_task(&mut inner);
            let mut record = task::load(&data, &root.id).unwrap();
            let mut confirmation = question(&root);
            if state == "answered" {
                confirmation.answer = Some(TaskAnswer {
                    task_id: root.id.clone(),
                    text: "虚构答复".into(),
                    ..Default::default()
                });
            }
            confirmation.withdrawn = state == "withdrawn";
            record.confirmation = Some(confirmation);
            record.status = TaskStatus::Blocked;
            task::save(&data, &record).unwrap();
            for phase in ["blocked", "accepted"] {
                crate::jobs::persist_meta(
                    &data,
                    &root.id,
                    &root.asker,
                    &root.runner,
                    phase,
                    &root.text,
                    "虚构最新结果",
                    now_ms(),
                    "",
                    1,
                    "task",
                    "room",
                    "",
                );
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: None,
                        limit: usize::MAX,
                    },
                );
                let visible = task::view(&data, &rows, "fiction-owner");
                let visible = visible.iter().find(|task| task.id == root.id).unwrap();
                if state == "pending" {
                    assert_eq!(visible.status, "blocked");
                    assert!(inner.task_has_pending_gate(&root.id));
                } else {
                    assert_ne!(visible.status, "blocked", "{state}: {phase}");
                    assert_eq!(visible.result, "虚构最新结果");
                    assert!(!inner.task_has_pending_gate(&root.id));
                    if phase == "accepted" {
                        assert_eq!(visible.status, "accepted");
                    }
                }
                assert_eq!(visible.confirmation, record.confirmation);
            }
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

fn parallel_task(inner: &mut Inner, owner: &str) -> Job {
    inner
        .clients
        .insert("fiction-parallel".into(), Outbox::new());
    let mut flags = AskFlags::task(None);
    flags.task = true;
    flags.loop_on = true;
    let id = inner
        .assign(
            "fiction-parallel",
            Scope::Room,
            owner,
            None,
            "交付虚构材料".into(),
            flags,
        )
        .unwrap();
    let mut record = task::load(&inner.data, &id).unwrap();
    record.acceptance = vec!["虚构材料齐备".into()];
    task::save(&inner.data, &record).unwrap();
    inner.jobs[&id].clone()
}

fn fulfillment(root: &Job, result: &str, version: &str) -> String {
    format!(
        "结论：虚构材料已交付，所需材料齐备。\nRUMI_LOOP {}",
        serde_json::json!({
            "kind": "task", "decision": "done",
            "answers_confirmation": {
                "task_id": root.id, "question_id": root.id,
                "version": version, "text": "虚构星砂材料已交付并核对",
                "evidence": "虚构清单逐项核对"
            },
            "acceptance_result": [{
                "text": "虚构材料齐备", "result": result, "evidence": "虚构清单逐项核对"
            }]
        })
    )
}

#[tokio::test]
async fn answers_confirmation_automatically_fulfills_original_and_resumes_without_chat() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.confirmation = Some(question(&root));
        record.status = TaskStatus::Blocked;
        task::save(&data, &record).unwrap();
        let parallel = parallel_task(&mut inner, "fiction-owner");
        inner.finish_inflight(
            &parallel.runner,
            &parallel.id,
            Phase::Done,
            fulfillment(&root, "pass", "fiction-version"),
        );
        let fulfilled = task::load(&data, &root.id).unwrap();
        let answer = fulfilled
            .confirmation
            .as_ref()
            .unwrap()
            .answer
            .as_ref()
            .unwrap();
        assert_eq!(answer.text, "虚构星砂材料已交付并核对");
        assert_eq!(answer.question_id, root.id);
        assert_eq!(answer.version, "fiction-version");
        assert_eq!(
            answer.submission_id,
            format!("system-fulfill:{}", parallel.id)
        );
        assert!(fulfilled.pending.is_empty(), "续派待办已被调度器消费");
        assert_eq!(fulfilled.status, TaskStatus::Running, "原任务未验收须续跑");
        let next = inner
            .jobs
            .values()
            .find(|job| job.parent == root.id)
            .unwrap();
        assert!(next.life == Life::Inflight);
        assert_eq!(next.runner, root.runner);
        assert!(!inner.task_has_pending_gate(&root.id));
        assert_eq!(
            task::load(&data, &parallel.id).unwrap().status,
            TaskStatus::Done
        );
        let logs = task::read_log(&data, &root.id);
        assert_eq!(
            logs.iter()
                .filter(|line| line["event"] == "confirmation:fulfill")
                .count(),
            1
        );
        assert!(!logs
            .iter()
            .any(|line| line["event"] == "confirmation:answer"));
        assert!(!inner.room.iter().any(|line| matches!(
            line, Hist::Msg { text, .. } if text.contains("虚构星砂材料已交付并核对")
        )));
        assert!(!inner
            .fulfill_confirmation_from_result(
                &parallel,
                &fulfillment(&root, "pass", "fiction-version"),
            )
            .unwrap());
        assert_eq!(
            task::read_log(&data, &root.id)
                .iter()
                .filter(|line| line["event"] == "confirmation:fulfill")
                .count(),
            1,
            "相同完成结果重试不重复履约"
        );
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answered_confirmation_closes_accepted_completed_fiction_task() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for status in [TaskStatus::Blocked, TaskStatus::Planned] {
            for step_count in [0, 3] {
                let root = blocked_task(&mut inner);
                inner.archive(&root, "accepted", "虚构星砂已验收");
                let mut record = task::load(&data, &root.id).unwrap();
                record.status = status;
                record.steps = (1..=step_count)
                    .map(|n| crate::protocol::TaskStep {
                        n,
                        title: format!("虚构星砂步骤 {n}"),
                        status: crate::protocol::StepStatus::Done,
                        ..Default::default()
                    })
                    .collect();
                record.acceptance = vec!["虚构星砂齐备".into()];
                record.acceptance_result = vec![crate::protocol::AcceptanceResult {
                    text: record.acceptance[0].clone(),
                    result: "pass".into(),
                    evidence: "虚构星砂清单已核对".into(),
                    step: 0,
                }];
                let mut confirmation = question(&root);
                confirmation.answer = Some(TaskAnswer {
                    task_id: root.id.clone(),
                    question_id: root.id.clone(),
                    text: "虚构月石已交付".into(),
                    submission_id: format!("fiction-answer-{}", root.id),
                    ..Default::default()
                });
                record.confirmation = Some(confirmation);
                task::save(&data, &record).unwrap();
                let mut review = root.clone();
                review.id = nid();
                review.parent = root.id.clone();
                review.task = false;
                review.managed = false;
                review.review_of = root.id.clone();
                inner.archive(&review, "blocked", "虚构旧评审仍为 blocked");
                let record = task::load(&data, &root.id).unwrap();
                inner.schedule();
                let settled = task::load(&data, &root.id).unwrap();
                assert_eq!(settled.status, TaskStatus::Done);
                assert_eq!(settled.cursor, 0);
                assert!(settled.pending.is_empty());
                assert_eq!(settled.steps, record.steps);
                assert_eq!(settled.acceptance_result, record.acceptance_result);
                assert_eq!(settled.confirmation, record.confirmation);
                assert!(!inner.jobs.values().any(|job| job.parent == root.id));
                inner.schedule();
                assert_eq!(task::load(&data, &root.id).unwrap(), settled);
                let rows = crate::jobs::query(
                    &data,
                    &crate::jobs::JobQuery {
                        id: None,
                        limit: usize::MAX,
                    },
                );
                let shown = task::view(&data, &rows, "fiction-owner");
                let shown = shown.iter().find(|task| task.id == root.id).unwrap();
                assert!(matches!(shown.status.as_str(), "done" | "accepted"));
            }
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answered_confirmation_does_not_replace_missing_or_failed_original_verification() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for result in ["missing", "fail", "unverified"] {
            let root = blocked_task(&mut inner);
            inner.archive(&root, "accepted", "虚构旧轮结果");
            let mut record = task::load(&data, &root.id).unwrap();
            record.status = TaskStatus::Blocked;
            record.acceptance = vec!["虚构月石须核验".into()];
            if result != "missing" {
                record.acceptance_result = vec![crate::protocol::AcceptanceResult {
                    text: record.acceptance[0].clone(),
                    result: result.into(),
                    evidence: "虚构核验未通过".into(),
                    step: 0,
                }];
            }
            record.confirmation = Some(question(&root));
            task::save(&data, &record).unwrap();
            inner.clients.remove(&root.runner);
            let parallel = parallel_task(&mut inner, "fiction-owner");
            inner.finish_inflight(
                &parallel.runner,
                &parallel.id,
                Phase::Done,
                fulfillment(&root, "pass", "fiction-version"),
            );
            let queued = task::load(&data, &root.id).unwrap();
            assert_eq!(queued.status, TaskStatus::Queued);
            assert_eq!(queued.pending.len(), 1);
            assert_eq!(queued.acceptance, record.acceptance);
            assert_eq!(queued.acceptance_result, record.acceptance_result);
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answered_confirmation_with_cleared_history_keeps_fiction_continuation() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut cleared = root.clone();
        cleared.id = nid();
        cleared.parent = root.id.clone();
        inner.archive(&cleared, "cleared", "虚构旧轮已清理");
        let mut source = root.clone();
        source.id = nid();
        source.parent = cleared.id.clone();
        inner.archive(&source, "blocked", "等待虚构材料");
        let mut record = task::load(&data, &root.id).unwrap();
        record.status = TaskStatus::Blocked;
        record.confirmation = Some(question(&source));
        task::save(&data, &record).unwrap();
        inner.clients.remove(&root.runner);
        let answer = TaskAnswer {
            task_id: root.id.clone(),
            question_id: source.id.clone(),
            version: "fiction-version".into(),
            submission_id: "fiction-cleared-answer".into(),
            text: "虚构星砂已备齐".into(),
            ..Default::default()
        };
        inner.answer_task("fiction-owner", &answer).unwrap();
        let queued = task::load(&data, &root.id).unwrap();
        assert_eq!(queued.status, TaskStatus::Queued);
        assert_eq!(queued.pending.len(), 1, "离线执行者须保留持久续跑待办");
        inner.clients.insert(root.runner.clone(), Outbox::new());
        let mut record = task::load(&data, &root.id).unwrap();
        record.depends_on = vec!["fiction-missing-dependency".into()];
        task::save(&data, &record).unwrap();
        inner.answer_task("fiction-owner", &answer).unwrap();
        let next = inner.jobs.values().next().unwrap();
        assert_eq!(inner.jobs.len(), 1);
        assert_eq!(next.parent, source.id);
        assert_eq!(next.submission_id, answer.submission_id);
        assert!(next.life == Life::Queued);
        assert!(super::scheduler::load_queue(&data)
            .unwrap()
            .contains_key(&next.id));
        assert!(task::load(&data, &root.id).unwrap().pending.is_empty());
        inner.answer_task("fiction-owner", &answer).unwrap();
        assert_eq!(inner.jobs.len(), 1, "重复回答不得重复入队");
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn startup_repairs_answered_fiction_queued_shell_without_restarting_live_hub() {
    for completed in [false, true] {
        let original = hub().await;
        let data;
        let id;
        {
            let mut inner = original.inner.lock().await;
            data = inner.data.clone();
            let root = blocked_task(&mut inner);
            id = root.id.clone();
            inner.archive(&root, "accepted", "虚构旧轮结果");
            let mut record = task::load(&data, &id).unwrap();
            record.status = TaskStatus::Queued;
            let mut confirmation = question(&root);
            confirmation.answer = Some(TaskAnswer {
                task_id: id.clone(),
                question_id: root.id.clone(),
                version: "fiction-version".into(),
                submission_id: format!("fiction-shell-answer-{id}"),
                text: "虚构月石已备齐".into(),
                ..Default::default()
            });
            record.confirmation = Some(confirmation);
            record.acceptance = vec!["虚构月石核验".into()];
            if completed {
                record.acceptance_result = vec![crate::protocol::AcceptanceResult {
                    text: record.acceptance[0].clone(),
                    result: "pass".into(),
                    evidence: "虚构月石记录已核对".into(),
                    step: 0,
                }];
            }
            task::save(&data, &record).unwrap();
            assert!(record.pending.is_empty());
            assert!(inner.jobs.is_empty());
            assert!(super::scheduler::load_queue(&data).unwrap().is_empty());
        }
        original.shutdown().await;
        let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = restored.inner.lock().await;
            let repaired = task::load(&data, &id).unwrap();
            if completed {
                assert_eq!(repaired.status, TaskStatus::Done);
                assert!(repaired.pending.is_empty());
            } else {
                assert_eq!(repaired.status, TaskStatus::Queued);
                assert_eq!(repaired.pending.len(), 1);
                inner.clients.insert("fiction-worker".into(), Outbox::new());
                inner.schedule();
                assert_eq!(inner.jobs.len(), 1);
                assert_eq!(task::load(&data, &id).unwrap().status, TaskStatus::Running);
            }
            inner.schedule();
            assert_eq!(inner.jobs.len(), usize::from(!completed));
        }
        restored.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

#[tokio::test]
async fn startup_marks_unrecoverable_answered_fiction_shell_paused_with_error() {
    let data = std::env::temp_dir().join(format!("rumi-pending-fiction-{}", nid()));
    let mut record = task::TaskRecord {
        id: "fiction-missing-execution-chain".into(),
        status: TaskStatus::Queued,
        ..Default::default()
    };
    record.confirmation = Some(TaskConfirmation {
        question: TaskQuestion::default(),
        answer: Some(TaskAnswer {
            submission_id: "fiction-missing-chain-answer".into(),
            ..Default::default()
        }),
        step: 0,
        withdrawn: false,
    });
    task::save(&data, &record).unwrap();
    let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    let repaired = task::load(&data, &record.id).unwrap();
    assert_eq!(repaired.status, TaskStatus::Paused);
    assert!(repaired.result.contains("执行链不完整"));
    assert!(repaired.pending.is_empty());
    restored.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answered_fiction_recovery_preserves_explicit_stop_pause_delete_and_withdrawal() {
    let original = hub().await;
    let data;
    let mut records = Vec::new();
    {
        let mut inner = original.inner.lock().await;
        data = inner.data.clone();
        for state in ["paused", "cancelled", "deleted", "withdrawn"] {
            let root = blocked_task(&mut inner);
            let mut record = task::load(&data, &root.id).unwrap();
            record.status = match state {
                "paused" => TaskStatus::Paused,
                "cancelled" => TaskStatus::Cancelled,
                _ => TaskStatus::Queued,
            };
            record.deleted = state == "deleted";
            let mut confirmation = question(&root);
            confirmation.withdrawn = state == "withdrawn";
            confirmation.answer = Some(TaskAnswer {
                task_id: root.id.clone(),
                question_id: root.id.clone(),
                version: "fiction-version".into(),
                submission_id: format!("fiction-protected-{}", root.id),
                text: "虚构旧回答".into(),
                ..Default::default()
            });
            record.confirmation = Some(confirmation);
            task::save(&data, &record).unwrap();
            records.push(task::load(&data, &record.id).unwrap());
        }
        inner.schedule();
        assert!(inner.jobs.is_empty());
        for record in &records {
            assert_eq!(task::load(&data, &record.id).unwrap(), *record);
        }
    }
    original.shutdown().await;
    let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .unwrap();
    {
        let mut inner = restored.inner.lock().await;
        inner.clients.insert("fiction-worker".into(), Outbox::new());
        inner.schedule();
        assert!(inner.jobs.is_empty());
        for record in &records {
            let current = task::load(&data, &record.id).unwrap();
            assert!(current.pending.is_empty());
            assert_eq!(current.confirmation, record.confirmation);
            assert_eq!(current.deleted, record.deleted);
            if matches!(record.status, TaskStatus::Paused | TaskStatus::Cancelled) {
                assert_eq!(current.status, record.status);
            }
        }
    }
    restored.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answered_confirmation_queues_and_dispatches_unfinished_fiction_task() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for status in [TaskStatus::Blocked, TaskStatus::Planned] {
            let root = blocked_task(&mut inner);
            inner.archive(&root, "accepted", "虚构旧轮结果");
            let mut record = task::load(&data, &root.id).unwrap();
            record.status = status;
            record.cursor = 2;
            record.steps = (1..=3)
                .map(|n| crate::protocol::TaskStep {
                    n,
                    title: format!("虚构月石步骤 {n}"),
                    status: if n == 1 {
                        crate::protocol::StepStatus::Done
                    } else {
                        crate::protocol::StepStatus::Pending
                    },
                    ended_ms: if n == 1 { 1 } else { 0 },
                    ..Default::default()
                })
                .collect();
            let mut confirmation = question(&root);
            confirmation.answer = Some(TaskAnswer {
                task_id: root.id.clone(),
                question_id: root.id.clone(),
                text: "虚构材料已备好".into(),
                submission_id: format!("fiction-answer-{}", root.id),
                ..Default::default()
            });
            record.confirmation = Some(confirmation);
            task::save(&data, &record).unwrap();
            inner.clients.remove(&root.runner);
            inner.schedule();
            let queued = task::load(&data, &root.id).unwrap();
            assert_eq!(queued.status, TaskStatus::Queued);
            assert_eq!(queued.pending.len(), 1);
            assert_eq!(queued.cursor, 2);
            assert_eq!(queued.steps, record.steps);
            assert!(queued.pending[0].text.contains("从第 2 步开始"));
            assert!(queued.pending[0].text.contains("虚构材料已备好"));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let shown = task::view(&data, &rows, "fiction-owner");
            assert_eq!(
                shown.iter().find(|task| task.id == root.id).unwrap().status,
                "queued",
                "旧 accepted 不能盖过持久续跑待办"
            );
            inner.schedule();
            assert_eq!(task::load(&data, &root.id).unwrap().pending, queued.pending);
            inner.clients.insert(root.runner.clone(), Outbox::new());
            inner.schedule();
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == root.id)
                .unwrap();
            let next_id = next.id.clone();
            assert!(next.life == Life::Inflight);
            assert_eq!(next.runner, root.runner);
            let worker = inner.clients[&root.runner].inner.lock().unwrap();
            assert!(worker.q.iter().any(|item| matches!(
                serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap(),
                ServerMsg::Job { job_id, .. } if job_id == next_id
            )));
            drop(worker);
            let running = task::load(&data, &root.id).unwrap();
            assert_eq!(running.status, TaskStatus::Running);
            assert!(running.pending.is_empty());
            assert_eq!(running.steps, record.steps);
            inner.schedule();
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job.parent == root.id)
                    .count(),
                1
            );
            inner.jobs.remove(&next_id);
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn answers_confirmation_rejects_unverified_stale_and_withdrawn_results() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        for state in [
            "fail",
            "unverified",
            "stale",
            "withdrawn",
            "error",
            "chat-only",
        ] {
            let root = blocked_task(&mut inner);
            let mut record = task::load(&data, &root.id).unwrap();
            let mut confirmation = question(&root);
            confirmation.withdrawn = state == "withdrawn";
            record.confirmation = Some(confirmation);
            task::save(&data, &record).unwrap();
            let parallel = parallel_task(&mut inner, "fiction-owner");
            let text = if state == "chat-only" {
                "结论：虚构问题已经答完。".into()
            } else {
                fulfillment(
                    &root,
                    if matches!(state, "fail" | "unverified") {
                        state
                    } else {
                        "pass"
                    },
                    if state == "stale" {
                        "fiction-old-version"
                    } else {
                        "fiction-version"
                    },
                )
            };
            inner.finish_inflight(
                &parallel.runner,
                &parallel.id,
                if state == "error" {
                    Phase::Error
                } else {
                    Phase::Done
                },
                text,
            );
            assert_eq!(task::load(&data, &root.id).unwrap(), record, "{state}");
            assert!(!task::read_log(&data, &root.id)
                .iter()
                .any(|line| line["event"] == "confirmation:fulfill"));
            inner.jobs.clear();
        }
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn cli_answer_uses_same_owner_validation_and_durable_idempotent_answer_path() {
    let hub = hub().await;
    let (data, id);
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        id = root.id.clone();
        let mut record = task::load(&data, &id).unwrap();
        record.confirmation = Some(question(&root));
        record.status = TaskStatus::Blocked;
        task::save(&data, &record).unwrap();
        inner.clients.remove("fiction-worker");
        inner
            .clients
            .insert("fiction-intruder".into(), Outbox::new());
        inner.on_client(
            "fiction-intruder",
            ClientMsg::TaskAnswer {
                answer: TaskAnswer {
                    task_id: id.clone(),
                    question_id: id.clone(),
                    version: "fiction-version".into(),
                    submission_id: "fiction-forged".into(),
                    text: "虚构回答".into(),
                    ..Default::default()
                },
                from: Some("fiction-owner".into()),
            },
        );
        assert_eq!(
            task::load(&data, &id).unwrap(),
            record,
            "聊天连接不得伪造 from"
        );
    }
    let args = |who: &str| {
        [
            "answer",
            &id,
            "--from",
            who,
            "--text",
            "虚构回答",
            "--submission-id",
            "fiction-cli-submission",
            "--data",
            data.to_str().unwrap(),
            "--port",
            &hub.addr.port().to_string(),
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>()
    };
    assert_eq!(crate::task_cli::entry(&args("fiction-intruder")).await, 1);
    assert!(task::load(&data, &id)
        .unwrap()
        .confirmation
        .unwrap()
        .answer
        .is_none());
    assert_eq!(crate::task_cli::entry(&args("fiction-owner")).await, 0);
    assert_eq!(crate::task_cli::entry(&args("fiction-owner")).await, 0);
    let record = task::load(&data, &id).unwrap();
    assert_eq!(record.status, TaskStatus::Queued);
    assert_eq!(record.pending.len(), 1);
    assert_eq!(
        record.confirmation.unwrap().answer.unwrap().text,
        "虚构回答"
    );
    let logs = task::read_log(&data, &id);
    assert_eq!(
        logs.iter()
            .filter(|line| line["event"] == "confirmation:answer")
            .count(),
        1
    );
    assert!(!logs
        .iter()
        .any(|line| line["event"] == "confirmation:fulfill"));
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[test]
#[ignore = "仅以环境变量指定真实记录做只读回归"]
fn recorded_answered_confirmations_are_not_pending_gates() {
    let data = std::path::PathBuf::from(std::env::var_os("RUMI_REGRESSION_DATA").unwrap());
    let ids = std::env::var("RUMI_REGRESSION_TASKS").unwrap();
    for id in ids.split(',') {
        let record = task::load(&data, id).expect("指定记录存在");
        assert!(record.confirmation.as_ref().unwrap().answer.is_some());
        assert!(crate::jobs::control::pending_confirmation(&record).is_none());
        let rows = crate::jobs::query(
            &data,
            &crate::jobs::JobQuery {
                id: Some(id.into()),
                limit: usize::MAX,
            },
        );
        let visible = task::view(&data, &rows, &record.source.from);
        let visible = visible.iter().find(|task| task.id == id).expect("任务可见");
        assert_ne!(visible.status, "blocked");
        println!(
            "{id}: stored={} view={} pending_gate=false",
            record.status.as_str(),
            visible.status
        );
    }
}

#[tokio::test]
async fn done_with_structured_answers_confirmation_auto_fulfills_source_question() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.confirmation = Some(question(&root));
        record.status = TaskStatus::Blocked;
        task::save(&data, &record).unwrap();
        let mut flags = AskFlags::task(None);
        flags.task = true;
        let fulfill_id = inner
            .assign(
                "fiction-worker",
                Scope::Room,
                "fiction-operator",
                None,
                "兑现原确认".into(),
                flags,
            )
            .unwrap();
        let question = question(&root).question;
        inner.finish_inflight(
            "fiction-worker",
            &fulfill_id,
            Phase::Done,
            format!(
                "兑现完成。\nRUMI_LOOP {{\"kind\":\"task\",\"decision\":\"done\",\"answers_confirmation\":{{\"task_id\":\"{}\",\"question_id\":\"{}\",\"version\":\"{}\",\"text\":\"仅本地\",\"evidence\":\"job://{}#acceptance\"}}}}",
                root.id, question.id, question.version, fulfill_id
            ),
        );
        let updated = task::load(&data, &root.id).unwrap();
        let answer = updated
            .confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.answer.as_ref())
            .expect("系统兑现必须写回 answer");
        assert!(answer.submission_id.starts_with("system-fulfill:"));
        assert!(answer.choice.is_none());
        assert_eq!(answer.text, "仅本地");
        assert!(!inner.task_has_pending_gate(&root.id));
        assert!(task::read_log(&data, &root.id).iter().any(|line| {
            line["event"] == "confirmation:fulfill"
                && line["job_id"] == fulfill_id
                && line["note"]
                    .as_str()
                    .is_some_and(|note| note.contains("evidence="))
        }));
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

#[tokio::test]
async fn done_without_structured_answers_confirmation_keeps_source_question_pending() {
    let hub = hub().await;
    let data;
    {
        let mut inner = hub.inner.lock().await;
        data = inner.data.clone();
        let root = blocked_task(&mut inner);
        let mut record = task::load(&data, &root.id).unwrap();
        record.confirmation = Some(question(&root));
        record.status = TaskStatus::Blocked;
        task::save(&data, &record).unwrap();
        let mut flags = AskFlags::task(None);
        flags.task = true;
        let id = inner
            .assign(
                "fiction-worker",
                Scope::Room,
                "fiction-operator",
                None,
                "仅汇报进度".into(),
                flags,
            )
            .unwrap();
        inner.finish_inflight(
            "fiction-worker",
            &id,
            Phase::Done,
            r#"仅汇报，不处理确认。
RUMI_LOOP {"kind":"task","decision":"done"}"#
                .into(),
        );
        let updated = task::load(&data, &root.id).unwrap();
        assert!(updated
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.answer.is_none() && !confirmation.withdrawn));
        assert!(inner.task_has_pending_gate(&root.id));
    }
    hub.shutdown().await;
    std::fs::remove_dir_all(data).unwrap();
}

fn answered_record(id: &str, status: TaskStatus, past: &str) -> task::TaskRecord {
    task::TaskRecord {
        id: id.into(),
        title: "虚构夜巡".into(),
        goal: "虚构目标：核对月相".into(),
        original_request: "虚构目标：核对月相".into(),
        source: task::TaskSource {
            from: "fiction-owner".into(),
            ..Default::default()
        },
        status,
        scope: "room".into(),
        runner: "fiction-worker".into(),
        result: "虚构上次结果".into(),
        acceptance: vec!["虚构验收".into()],
        jobs: vec![past.into()],
        confirmation: Some(TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: TaskQuestion {
                id: past.into(),
                version: "fiction-version".into(),
                prompt: "是否继续虚构夜巡？".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: Some(TaskAnswer {
                task_id: id.into(),
                question_id: past.into(),
                version: "fiction-version".into(),
                submission_id: format!("fiction-answer-{id}"),
                choice: None,
                text: "是".into(),
            }),
        }),
        created_ms: 1,
        updated_ms: 1,
        ..Default::default()
    }
}

fn queued_background_job(id: &str, parent: &str, submission_id: &str, seq: u64) -> Job {
    Job {
        id: id.into(),
        scope: Scope::Room,
        asker: "fiction-owner".into(),
        runner: "fiction-worker".into(),
        host: String::new(),
        execution_device: String::new(),
        to: None,
        text: "虚构续跑".into(),
        sent_text: String::new(),
        goal: "虚构目标：核对月相".into(),
        images: Vec::new(),
        answer: String::new(),
        status: String::new(),
        execution: crate::protocol::ExecutionState::Running,
        life: Life::Queued,
        seq,
        edit: false,
        rumi: false,
        watch: None,
        relay_path: Vec::new(),
        loop_on: true,
        loop_max: 4,
        loop_total: None,
        parent: parent.into(),
        iter: 2,
        task: true,
        review_of: String::new(),
        chat: false,
        isolated_stop: false,
        managed: true,
        submission_id: submission_id.into(),
        accepted_ms: 0,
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

/// 磁盘上已有已答确认，并且队列里还有后台 job 时，启动不能卡死事件循环。
/// 自死锁发生在不可重入的任务缓存锁上，超时后直接结束进程，避免测试线程一直占着锁。
#[tokio::test(flavor = "current_thread")]
async fn startup_settles_answered_confirmation_without_deadlocking_the_loop() {
    let data = std::env::temp_dir().join(format!("rumi-answered-lock-{}", nid()));
    let _ = std::fs::remove_dir_all(&data);
    let cases = [
        ("fiction-owned", TaskStatus::Queued, "fiction-past-owned"),
        (
            "fiction-blocked",
            TaskStatus::Blocked,
            "fiction-past-blocked",
        ),
        (
            "fiction-planned",
            TaskStatus::Planned,
            "fiction-past-planned",
        ),
        ("fiction-orphan", TaskStatus::Queued, "fiction-past-orphan"),
    ];
    for (id, status, past) in cases {
        task::save(&data, &answered_record(id, status, past)).unwrap();
        crate::agent::archive::append_job_context(
            &data,
            1,
            past,
            "fiction-owner",
            "fiction-worker",
            "blocked",
            "虚构目标：核对月相",
            "虚构上次结果",
            "",
            1,
            "managed_task",
            "room",
        );
    }
    let owner_dir = data.join("log/task/job");
    std::fs::create_dir_all(&owner_dir).unwrap();
    std::fs::write(owner_dir.join("fiction-continue"), "fiction-owned").unwrap();
    let queued = vec![
        queued_background_job(
            "fiction-continue",
            "fiction-past-owned",
            "fiction-answer-fiction-owned",
            1,
        ),
        queued_background_job(
            "fiction-other",
            "fiction-past-other",
            "fiction-other-submit",
            2,
        ),
    ];
    std::fs::write(
        data.join("log/queue.json"),
        serde_json::to_vec(&queued).unwrap(),
    )
    .unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if done_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .is_err()
        {
            eprintln!("已答确认启动或登录卡死：事件循环没有在时限内继续处理 Join");
            std::process::exit(101);
        }
    });
    let _release_watchdog = Done(done_tx);

    let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
        .await
        .expect("hub");
    let owned = task::load(&data, "fiction-owned").unwrap();
    assert_eq!(owned.status, TaskStatus::Queued);
    assert!(owned.pending.is_empty(), "已有归属 job 时不能再补一条续跑");
    for id in ["fiction-blocked", "fiction-planned", "fiction-orphan"] {
        let record = task::load(&data, id).unwrap();
        assert_eq!(record.status, TaskStatus::Queued, "{id}");
        assert_eq!(record.pending.len(), 1, "{id}");
        assert!(record.pending[0].text.contains('是'), "{id}");
        assert!(record
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.answer.is_some()));
    }

    let mut sock = TcpStream::connect(hub.addr).await.unwrap();
    write_msg(
        &mut sock,
        &ClientMsg::Join {
            name: "fiction-observer".into(),
            token: String::new(),
            agent: false,
            editor: false,
            silent: false,
            device: "fiction-desk".into(),
            client_kind: ClientKind::Desktop,
            session: String::new(),
        },
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        read_msg::<ServerMsg>(&mut sock),
    )
    .await
    .expect("登录没有回应")
    .expect("frame");
    assert!(matches!(reply, ServerMsg::Ok { name, .. } if name == "fiction-observer"));
    let owned = task::load(&data, "fiction-owned").unwrap();
    assert!(owned.pending.is_empty());
    hub.shutdown().await;
    drop(sock);
    drop(_release_watchdog);
    watchdog.join().unwrap();
    std::fs::remove_dir_all(data).unwrap();
}

struct Done(std::sync::mpsc::Sender<()>);

impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}
