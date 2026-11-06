use super::*;
use crate::protocol::{ExecutionState, LiveTurn, TaskPool};

impl Inner {
    pub(super) fn task_pool(&self, person: &str) -> TaskPool {
        let visible = |job: &Job| {
            job.scope == Scope::Room
                || job.asker == person
                || shown_runner(job) == person
                || job.to.as_deref() == Some(person)
        };
        let mut active: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight)
            .collect();
        active.sort_by_key(|job| job.seq);
        let mut background = active
            .iter()
            .filter(|job| !job.foreground && !job.chat)
            .map(|job| match &job.execution {
                ExecutionState::ToolWait { started_ms, .. } if !visible(job) => {
                    ExecutionState::ToolWait {
                        tool: "工具".into(),
                        started_ms: *started_ms,
                    }
                }
                state => state.clone(),
            });
        TaskPool {
            slots: std::array::from_fn(|_| background.next()),
            queued: self
                .jobs
                .values()
                .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat)
                .count(),
            turns: {
                let mut turns: Vec<_> = self.jobs.values().collect();
                turns.sort_by_key(|job| job.seq);
                turns
                    .into_iter()
                    .filter(|job| visible(job))
                    .map(|job| LiveTurn {
                        job_id: job.id.clone(),
                        submission_id: job.submission_id.clone(),
                    })
                    .collect()
            },
        }
    }

    pub(super) fn update_execution(&mut self, job_id: &str, text: &str) {
        // Empty pulses from older clients remain ordinary heartbeats.
        if text.is_empty() {
            return;
        }
        let state = match serde_json::from_str::<ExecutionState>(text) {
            Ok(state) => state,
            Err(error) => {
                crate::log_err(&self.data, &format!("执行状态格式无效：{error}"));
                return;
            }
        };
        if let Some(job) = self.jobs.get_mut(job_id) {
            if job.execution != state {
                job.execution = state;
                self.publish_tasks();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(inner: &mut Inner, runner: &str, foreground: bool) -> String {
        inner
            .clients
            .entry(runner.into())
            .or_insert_with(Outbox::new);
        let mut flags = AskFlags::task(None);
        flags.managed = !foreground;
        flags.foreground = foreground;
        flags.loop_on = false;
        flags.submission_id = format!("request-{runner}");
        inner
            .assign(runner, Scope::Room, "alice", None, runner.into(), flags)
            .unwrap()
    }

    fn complete(inner: &mut Inner, runner: &str, id: &str) {
        let mut record = crate::jobs::task::load(&inner.data, id).unwrap();
        record.acceptance = vec!["fixture execution released".into()];
        record.acceptance_result = vec![crate::protocol::AcceptanceResult {
            text: record.acceptance[0].clone(),
            result: "pass".into(),
            evidence: "fixture completion".into(),
            ..Default::default()
        }];
        crate::jobs::task::save(&inner.data, &record).unwrap();
        inner.finish_inflight(runner, id, Phase::Done, "完成".into());
    }

    fn pulse(inner: &mut Inner, runner: &str, id: &str, state: &ExecutionState) {
        inner.on_client(
            runner,
            ClientMsg::Prog {
                job_id: id.into(),
                scope: Scope::Room,
                asker: "alice".into(),
                to: None,
                phase: Phase::Pulse,
                text: serde_json::to_string(state).unwrap(),
            },
        );
    }

    fn published(inner: &Inner) -> TaskPool {
        inner.clients["observer"]
            .inner
            .lock()
            .unwrap()
            .q
            .iter()
            .rev()
            .find_map(
                |item| match serde_json::from_slice::<ServerMsg>(&item.frame[4..]).unwrap() {
                    ServerMsg::Tasks { pool, .. } => pool,
                    _ => None,
                },
            )
            .expect("subscriber did not receive a pool snapshot")
    }

    #[tokio::test]
    async fn task_pool_tracks_background_slots_queue_tool_lifecycle_and_release() {
        let data = std::env::temp_dir().join(format!("rumi-pool-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            inner.clients.insert("observer".into(), Outbox::new());
            inner.on_client("observer", ClientMsg::Tasks);
            assert!(published(&inner).slots.iter().all(Option::is_none));
            let mut background_jobs = Vec::new();
            for runner in ["a", "b", "c", "d"]
                .into_iter()
                .take(crate::protocol::BACKGROUND_SLOTS + 1)
            {
                let id = submit(&mut inner, runner, false);
                background_jobs.push((runner, id));
            }
            let front = submit(&mut inner, "dialogue", true);
            let (_, queued_id) = background_jobs.last().unwrap();
            let pool = published(&inner);
            assert_eq!(
                pool.slots,
                std::array::from_fn(|_| Some(ExecutionState::Running))
            );
            assert_eq!(pool.queued, 1);
            assert_eq!(pool.turns.len(), background_jobs.len() + 1);
            assert!(pool.turns.iter().any(|turn| turn.job_id == *queued_id));
            let wait = ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: now_ms(),
            };
            let (first_runner, first_id) = &background_jobs[0];
            pulse(&mut inner, "outsider", first_id, &wait);
            assert_eq!(published(&inner), pool, "wrong host changed slot state");
            pulse(&mut inner, first_runner, first_id, &wait);
            assert_eq!(published(&inner).slots[0], Some(wait));
            pulse(&mut inner, first_runner, first_id, &ExecutionState::Running);
            assert_eq!(published(&inner).slots[0], Some(ExecutionState::Running));
            complete(&mut inner, first_runner, first_id);
            assert_eq!(published(&inner).queued, 0);
            assert_eq!(
                published(&inner).slots.iter().flatten().count(),
                crate::protocol::BACKGROUND_SLOTS
            );
            assert!(inner.jobs[queued_id].life == Life::Inflight);
            for (runner, id) in background_jobs.iter().skip(1) {
                complete(&mut inner, runner, id);
            }
            assert!(published(&inner).slots.iter().all(Option::is_none));
            assert!(inner.jobs[&front].life == Life::Inflight);
            for (_, id) in background_jobs {
                assert!(
                    crate::jobs::task::load(&data, &id).is_some(),
                    "finished background task {id} must remain persisted"
                );
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_pool_redacts_private_tools_and_excludes_held_jobs_from_slots() {
        let data = std::env::temp_dir().join(format!("rumi-pool-private-{}", nid()));
        let hub = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = hub.inner.lock().await;
            let id = submit(&mut inner, "worker", false);
            let job = inner.jobs.get_mut(&id).unwrap();
            job.scope = Scope::Dm;
            job.to = Some("worker".into());
            job.execution = ExecutionState::ToolWait {
                tool: "private-tool".into(),
                started_ms: 12,
            };
            let wait = submit(&mut inner, "worker", false);
            let held = inner.jobs.get_mut(&wait).unwrap();
            held.held = true;
            held.life = Life::Queued;
            let outsider = inner.task_pool("outsider");
            assert_eq!(outsider.turns.len(), 1);
            assert_eq!(outsider.turns[0].job_id, wait);
            assert_eq!(outsider.queued, 1);
            assert_eq!(outsider.slots.iter().flatten().count(), 1);
            assert_eq!(
                outsider.slots[0],
                Some(ExecutionState::ToolWait {
                    tool: "工具".into(),
                    started_ms: 12
                })
            );
            for person in ["alice", "worker"] {
                let pool = inner.task_pool(person);
                assert_eq!(pool.turns.len(), 2);
                assert_eq!(pool.turns[0].submission_id, "request-worker");
                assert!(matches!(&pool.slots[0],
                    Some(ExecutionState::ToolWait { tool, .. }) if tool == "private-tool"));
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}
