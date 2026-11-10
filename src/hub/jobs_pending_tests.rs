use super::*;
use crate::jobs::task::{self, TaskStatus};
use crate::protocol::{TaskAnswer, TaskConfirmation, TaskQuestion};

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
                assert_eq!(record.status, TaskStatus::Blocked);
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
            task::save(&data, &record).unwrap();
            assert_eq!(record.status, TaskStatus::Blocked);
            assert!(!inner.task_has_pending_gate(&root.id), "{state}");
            let front = followup(&mut inner);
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
