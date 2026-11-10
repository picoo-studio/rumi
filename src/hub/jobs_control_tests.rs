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
                let expected = if rec.status == TaskStatus::Done {
                    "accepted"
                } else {
                    rec.status.as_str()
                };
                assert_eq!(task.status, expected, "{}", rec.id);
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
                "accepted",
            );
            for rec in listed {
                if rec.id == "fiction-child" {
                    continue;
                }
                let action = if rec.status == TaskStatus::Done {
                    TaskAction::Delete
                } else if rec.status == TaskStatus::Planned {
                    TaskAction::Stop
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
