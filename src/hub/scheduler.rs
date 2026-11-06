//! One conversation lane and three non-preemptive background lanes.

use super::*;

const BACKGROUND_LIMIT: usize = crate::protocol::BACKGROUND_SLOTS;

pub(super) fn normalize_resources(resources: Vec<String>) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for key in resources {
        let key = key.trim();
        if key.is_empty() || key.chars().any(char::is_control) {
            return Err("资源标识不能为空或包含控制字符".into());
        }
        keys.push(key.to_string());
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

pub(super) fn load_queue(data: &Path) -> std::io::Result<HashMap<String, Job>> {
    let path = data.join("log/queue.json");
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let jobs: Vec<Job> = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    let mut queue = HashMap::new();
    for job in jobs {
        if job.life != Life::Queued || job.foreground || job.chat || queue.contains_key(&job.id) {
            return Err(std::io::Error::other("待处理队列快照无效"));
        }
        if crate::jobs::task::owner(data, &job.id)
            .and_then(|id| crate::jobs::task::load(data, &id))
            .is_some_and(|record| crate::jobs::task::answer_withdrawn(&record, &job.submission_id))
        {
            continue;
        }
        queue.insert(job.id.clone(), job);
    }
    Ok(queue)
}

impl Inner {
    pub(super) fn validate_dependencies(
        &self,
        who: &str,
        id: &str,
        mut dependencies: Vec<String>,
    ) -> Result<Vec<String>, String> {
        if dependencies.is_empty() {
            return Ok(dependencies);
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let visible: HashSet<_> = crate::jobs::task::view(&self.data, &rows, who)
            .into_iter()
            .map(|task| task.id)
            .collect();
        let records: HashMap<_, _> = crate::jobs::task::list(&self.data)
            .into_iter()
            .filter(|record| visible.contains(&record.id))
            .map(|record| (record.id.clone(), record))
            .collect();
        dependencies.sort();
        dependencies.dedup();
        let mut visited = HashSet::new();
        let mut active = HashSet::new();
        let mut stack: Vec<_> = dependencies.iter().cloned().map(|id| (id, false)).collect();
        while let Some((dependency, exiting)) = stack.pop() {
            if exiting {
                active.remove(&dependency);
                visited.insert(dependency);
                continue;
            }
            if dependency == id || active.contains(&dependency) {
                return Err("任务依赖不能引用自身或形成循环".into());
            }
            if visited.contains(&dependency) {
                continue;
            }
            let record = records
                .get(&dependency)
                .ok_or("依赖任务不存在或不可见；请指定完整任务 id")?;
            active.insert(dependency.clone());
            stack.push((dependency, true));
            stack.extend(record.depends_on.iter().cloned().map(|id| (id, false)));
        }
        Ok(dependencies)
    }

    fn activate_pending(&mut self) {
        let snapshots = crate::jobs::task::list(&self.data);
        if !snapshots.iter().any(|record| !record.pending.is_empty()) {
            return;
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let cleared: HashSet<_> = rows
            .iter()
            .filter(|row| row.phase == "cleared")
            .map(|row| row.id.clone())
            .collect();
        for snapshot in snapshots {
            let Some(mut record) = crate::jobs::task::load(&self.data, &snapshot.id) else {
                self.review_error(&snapshot.source.from, "续派任务记录无法读取");
                continue;
            };
            let Some(pending) = record.pending.first().cloned() else {
                continue;
            };
            if crate::jobs::task::answer_withdrawn(&record, &pending.submission_id) {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("撤回待办清理失败：{error}"));
                }
                continue;
            }
            // 确认回执与待办已落盘，但消费待办失败时，终态/重启后也不能再派一次。
            if record
                .confirmation
                .as_ref()
                .and_then(|confirmation| confirmation.answer.as_ref())
                .is_some_and(|answer| answer.submission_id == pending.submission_id)
                && rows.iter().any(|row| {
                    row.submission_id == pending.submission_id
                        && row.parent == pending.parent
                        && row.runner == pending.runner
                        && row.task == pending.text
                })
            {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(
                        &record.source.from,
                        &format!("确认续派待办消费失败：{error}"),
                    );
                }
                continue;
            }
            if record.jobs.iter().any(|id| cleared.contains(id)) {
                record.pending.clear();
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("清空续派待办失败：{error}"));
                }
                continue;
            }
            // A queued job may already be durable when consuming its task todo failed.
            if self.jobs.values().any(|job| {
                job.parent == pending.parent
                    && job.runner == pending.runner
                    && job.iter == pending.iter
                    && job.text == pending.text
            }) {
                record.pending.remove(0);
                if let Err(error) = crate::jobs::task::save(&self.data, &record) {
                    self.review_error(&record.source.from, &format!("续派待办确认失败：{error}"));
                }
                continue;
            }
            if record.pending.is_empty()
                || matches!(
                    record.status,
                    crate::jobs::task::TaskStatus::Paused
                        | crate::jobs::task::TaskStatus::Cancelled
                )
                || self.jobs.values().any(|job| {
                    !job.foreground
                        && !job.chat
                        && crate::jobs::task::owner(&self.data, &job.id).as_deref()
                            == Some(&record.id)
                })
            {
                continue;
            }
            if self.runner_host(&pending.runner).is_none() {
                continue;
            }
            let mut flags = AskFlags::task(pending.watch.clone());
            flags.parent = pending.parent.clone();
            flags.iter = pending.iter;
            flags.loop_on = pending.loop_on;
            flags.loop_max = pending.loop_max;
            flags.loop_total = pending.loop_total;
            flags.relay_path = pending.relay_path.clone();
            flags.edit = pending.edit;
            flags.rumi = pending.rumi;
            flags.review_of = pending.review_of.clone();
            flags.submission_id = pending.submission_id.clone();
            flags.goal = Some(record.goal.clone());
            flags.task = true;
            flags.managed = crate::jobs::query(
                &self.data,
                &crate::jobs::JobQuery {
                    id: Some(record.id.clone()),
                    limit: 1,
                },
            )
            .iter()
            .any(|row| row.kind == "managed_task");
            flags.priority = record.priority;
            flags.resources = record.resources.clone();
            flags.depends_on = record.depends_on.clone();
            if self
                .assign(
                    &pending.runner,
                    if record.scope == "room" {
                        Scope::Room
                    } else {
                        Scope::Dm
                    },
                    &record.source.from,
                    pending.to.clone(),
                    pending.text.clone(),
                    flags,
                )
                .is_some()
            {
                if let Some(mut current) = crate::jobs::task::load(&self.data, &record.id) {
                    if current.pending.first() == Some(&pending) {
                        current.pending.remove(0);
                    }
                    if let Err(error) = crate::jobs::task::save(&self.data, &current) {
                        self.review_error(
                            &record.source.from,
                            &format!("续派待办确认失败：{error}"),
                        );
                    }
                } else {
                    self.review_error(&record.source.from, "续派待办确认时任务记录无法读取");
                }
            }
        }
    }

    pub(super) fn save_queue(&self) -> Result<(), String> {
        let mut jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat)
            .collect();
        jobs.sort_by_key(|job| job.seq);
        let write = || -> std::io::Result<()> {
            let dir = self.data.join("log");
            std::fs::create_dir_all(&dir)?;
            let bytes = serde_json::to_vec(&jobs).map_err(std::io::Error::other)?;
            let tmp = dir.join("queue.json.tmp");
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(tmp, dir.join("queue.json"))
        };
        write().map_err(|error| {
            let message = format!("待处理队列保存失败：{error}");
            crate::log_err(&self.data, &message);
            message
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hub() -> Hub {
        let data = crate::test_util::scratch();
        start_hub("127.0.0.1", 0, String::new(), data)
            .await
            .unwrap()
    }

    fn submit(inner: &mut Inner, runner: &str, priority: i32, resources: &[&str]) -> String {
        inner
            .clients
            .entry(runner.into())
            .or_insert_with(Outbox::new);
        let mut flags = AskFlags::task(None);
        flags.managed = true;
        flags.loop_on = false;
        flags.priority = priority;
        flags.resources = resources.iter().map(|value| value.to_string()).collect();
        inner
            .assign(runner, Scope::Room, "owner", None, runner.into(), flags)
            .unwrap()
    }

    fn running(inner: &Inner) -> usize {
        inner
            .jobs
            .values()
            .filter(|job| job.life == Life::Inflight)
            .count()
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
            "真实执行成功\nRUMI_LOOP {}",
            serde_json::json!({
                "decision": "done", "acceptance_result": results,
            })
        )
    }

    #[tokio::test]
    async fn completion_gate_uses_current_item_results_not_execution_steps() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let pass = serde_json::json!([
                {"text":"正向通过","result":"pass","evidence":"positive regression"},
                {"text":"反向拒绝","result":"pass","evidence":"negative regression"}
            ]);
            for case in 0..10 {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                record.acceptance = vec!["正向通过".into(), "反向拒绝".into()];
                let complete = case < 2 || case == 9;
                let blocked = matches!(case, 3..=5);
                record.steps = vec![crate::protocol::TaskStep {
                    status: if complete {
                        crate::protocol::StepStatus::Pending
                    } else {
                        crate::protocol::StepStatus::Done
                    },
                    ..Default::default()
                }];
                record.checkpoint.pending = vec!["旧步骤尚未执行".into()];
                if case != 0 && case != 9 {
                    crate::jobs::task::record_tool_event(
                        &data,
                        &id,
                        "检查/测试",
                        "可替代的尝试",
                        if complete { "失败" } else { "过" },
                        "worker-fiction",
                    )
                    .unwrap();
                }
                record.acceptance_result = serde_json::from_value(pass.clone()).unwrap();
                crate::jobs::task::save(&data, &record).unwrap();
                let mut results = pass.clone();
                match case {
                    2 => {
                        results.as_array_mut().unwrap().pop();
                    }
                    3 => results[1]["result"] = "fail".into(),
                    4 => results[1]["result"] = "unverified".into(),
                    5 => results[1]["evidence"] = " ".into(),
                    6 => results[1] = results[0].clone(),
                    7 => results = serde_json::json!({"not":"an array"}),
                    8 => results[1]["text"] = "替换的标准".into(),
                    _ => {}
                }
                let mut receipt = serde_json::json!({
                    "decision":"done",
                    "kind":"task",
                    "acceptance_result":results,
                    "checkpoint":{"pending":["旧步骤尚未执行"]}
                });
                if case == 9 {
                    receipt.as_object_mut().unwrap().remove("acceptance_result");
                    receipt.as_object_mut().unwrap().remove("checkpoint");
                }
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    Phase::Done,
                    format!("本次验收回报。\nRUMI_LOOP {receipt}"),
                );
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(
                    after.status,
                    if complete {
                        crate::jobs::task::TaskStatus::Done
                    } else {
                        if blocked {
                            crate::jobs::task::TaskStatus::Blocked
                        } else {
                            crate::jobs::task::TaskStatus::Running
                        }
                    },
                    "case {case}: {}",
                    after.result
                );
                if complete {
                    assert_eq!(after.acceptance_result.len(), 2);
                    assert_eq!(after.steps[0].status, crate::protocol::StepStatus::Pending);
                    if case == 1 {
                        assert_eq!(
                            after.events.last().unwrap().status,
                            crate::protocol::StepStatus::Failed
                        );
                    }
                } else {
                    assert!(crate::jobs::task::completion_error(&after).is_some());
                    assert!(after.confirmation.is_none());
                    if blocked {
                        assert!(!inner.jobs.values().any(|job| job.parent == id));
                        continue;
                    }
                    let retry = inner
                        .jobs
                        .values()
                        .find(|job| job.parent == id)
                        .unwrap()
                        .id
                        .clone();
                    assert!(inner.jobs[&retry].text.contains("只补一轮核对格式"));
                    inner.finish_inflight(
                        "worker-fiction",
                        &retry,
                        Phase::Done,
                        format!(
                            "RUMI_LOOP {}",
                            serde_json::json!({"decision":"done","acceptance_result":pass})
                        ),
                    );
                    assert_eq!(
                        crate::jobs::task::load(&data, &id).unwrap().status,
                        crate::jobs::task::TaskStatus::Done
                    );
                }
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn verification_checks_share_todo_text_state_and_evidence() {
        let checks = crate::protocol::acceptance_checks(
            &["implemented and tested".into(), "not yet tested".into()],
            &[crate::protocol::AcceptanceResult {
                text: "implemented and tested".into(),
                result: "pass".into(),
                evidence: "fixture tests: 3 passed".into(),
                ..Default::default()
            }],
        );
        assert_eq!(
            checks[0].display(),
            "implemented and tested — 通过；fixture tests: 3 passed"
        );
        assert_eq!(checks[1].label(), "未验证");
        assert!(!checks[1].evidence.is_empty());
    }

    #[tokio::test]
    async fn verification_gate_bounds_format_repair_and_settles_without_model_done() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for case in 0..10 {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                record.acceptance = vec!["implemented and tested".into()];
                crate::jobs::task::save(&data, &record).unwrap();
                let state = match case {
                    2 => "fail",
                    3 => "unverified",
                    _ => "pass",
                };
                let mut receipt = serde_json::json!({
                    "decision": "continue", "task": "再确认",
                    "acceptance_result": [{
                        "text": "implemented and tested", "result": state,
                        "evidence": "fixture tests: 3 passed",
                    }],
                });
                if case == 8 {
                    receipt["decision"] = serde_json::json!("blocked");
                    receipt["reason"] = serde_json::json!("需要你提供资料");
                }
                if case == 6 {
                    receipt["checkpoint"] = serde_json::json!({
                        "verified": ["implementation and regression completed"],
                        "evidence": ["fixture-validation.json"],
                    });
                }
                let prose = if case == 9 {
                    "需要你提供资料，尚未完成"
                } else {
                    "都通过了，继续确认"
                };
                let report = format!("{prose}\nRUMI_LOOP {receipt}\n{prose}");
                let evidence = format!(
                    "{}{}\n",
                    crate::evidence::MARK,
                    serde_json::json!({
                        "source": "conclusion", "object": format!("fixture-{case}"),
                        "version": "fixture-v1", "summary": "new regression evidence",
                    })
                );
                if matches!(case, 2 | 3 | 5) {
                    crate::jobs::task::record_tool_event(
                        &data,
                        &id,
                        "修改文件",
                        "fixture.rs",
                        "过",
                        "worker-fiction",
                    )
                    .unwrap();
                }
                let text = if case == 0 {
                    "所有核对通过\nRUMI_LOOP {\"decision\":\"done\"}".to_string()
                } else if case == 7 {
                    format!("{}invalid-json\n{report}", crate::evidence::MARK)
                } else if case == 4 || case == 6 {
                    format!("{evidence}{report}")
                } else {
                    report.clone()
                };
                inner.finish_inflight("worker-fiction", &id, Phase::Done, text);
                let after = crate::jobs::task::load(&data, &id).unwrap();
                if case == 0 {
                    assert_eq!(
                        after.status,
                        crate::jobs::task::TaskStatus::Running,
                        "case {case}: {}",
                        after.result
                    );
                    assert!(!after.checkpoint.pending.is_empty());
                    let retry = inner
                        .jobs
                        .values()
                        .find(|job| job.parent == id)
                        .unwrap()
                        .id
                        .clone();
                    let next_text =
                        format!("{evidence}散文仍说全部通过\nRUMI_LOOP {{\"decision\":\"done\"}}");
                    inner.finish_inflight("worker-fiction", &retry, Phase::Done, next_text);
                }
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(
                    after.status,
                    if matches!(case, 0 | 2 | 3 | 7) {
                        crate::jobs::task::TaskStatus::Blocked
                    } else {
                        crate::jobs::task::TaskStatus::Done
                    },
                    "case {case}: {}",
                    after.result
                );
                assert!(after.confirmation.is_none(), "结构验收不索要人工点完成");
                assert_eq!(after.verification_repair_attempted, case == 0);
                assert_eq!(after.jobs.len(), if case == 0 { 2 } else { 1 });
                if case == 6 {
                    assert_eq!(after.checkpoint.evidence, ["fixture-validation.json"]);
                    assert!(after.checkpoint.pending.is_empty());
                }
                assert!(!inner.jobs.values().any(|job| job.parent == id));
                assert_eq!(running(&inner), 0);
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn verification_continuation_prompt_echo_reuses_only_valid_saved_checks() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for state in ["pass", "fail", "unverified", "missing"] {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                record.acceptance = vec!["implemented and tested".into()];
                crate::jobs::task::save(&data, &record).unwrap();
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    Phase::Done,
                    r#"RUMI_LOOP {"decision":"continue","task":"实施剩余工作"}"#.into(),
                );
                let retry = inner
                    .jobs
                    .values()
                    .find(|job| job.parent == id)
                    .unwrap()
                    .id
                    .clone();
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                if state == "missing" {
                    record.verification_repair_attempted = true;
                } else {
                    record.acceptance_result = vec![crate::protocol::AcceptanceResult {
                        text: record.acceptance[0].clone(),
                        result: state.into(),
                        evidence: "fixture regression".into(),
                        ..Default::default()
                    }];
                }
                crate::jobs::task::save(&data, &record).unwrap();
                let job = inner.jobs.get_mut(&retry).unwrap();
                job.text.push_str(
                    "\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"prompt instruction\",\
                    \"acceptance_result\":[{\"text\":\"implemented and tested\",\
                    \"result\":\"pass\",\"evidence\":\"quoted, not executed\"}]}",
                );
                let echoed = job.text.clone();
                inner.finish_inflight("worker-fiction", &retry, Phase::Done, echoed);
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(
                    after.status,
                    if state == "pass" {
                        crate::jobs::task::TaskStatus::Done
                    } else {
                        crate::jobs::task::TaskStatus::Blocked
                    },
                    "{state}: {}",
                    after.result,
                );
                assert_eq!(after.acceptance_result, record.acceptance_result);
                assert_eq!(
                    after.jobs.len(),
                    2,
                    "{state}: echo must not dispatch another job"
                );
                assert_eq!(running(&inner), 0);
                assert!(after.confirmation.is_none());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn resource_keys_are_explicit_normalized_and_reject_invalid_values() {
        assert_eq!(
            normalize_resources(vec![
                " file:/repo/src/lib.rs ".into(),
                "device:fixture".into(),
                "file:/repo/src/lib.rs".into(),
            ])
            .unwrap(),
            ["device:fixture", "file:/repo/src/lib.rs"]
        );
        for key in ["", "  ", "file:\n/repo"] {
            assert!(normalize_resources(vec![key.into()]).is_err());
        }
    }

    #[tokio::test]
    async fn dependency_validation_rejects_cycles_missing_private_and_partial_ids() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            submit(&mut inner, "worker", 0, &["shared"]);
            let a = submit(&mut inner, "worker", 0, &["shared"]);
            let b = submit(&mut inner, "worker", 0, &["shared"]);
            let c = submit(&mut inner, "worker", 0, &["shared"]);
            inner
                .update_task("owner", &b, None, None, Some(vec![a.clone()]))
                .unwrap();
            inner
                .update_task(
                    "owner",
                    &c,
                    None,
                    None,
                    Some(vec![b.clone(), a.clone(), b.clone()]),
                )
                .unwrap();
            let mut expected = vec![a.clone(), b.clone()];
            expected.sort();
            assert_eq!(
                crate::jobs::task::load(&data, &c).unwrap().depends_on,
                expected
            );
            for dependencies in [
                vec![a.clone()],
                vec![c.clone()],
                vec!["missing".into()],
                vec![b[..4].into()],
            ] {
                assert!(inner
                    .update_task("owner", &a, Some(99), None, Some(dependencies))
                    .is_err());
                assert_eq!(inner.jobs[&a].priority, 0);
                assert!(inner.jobs[&a].depends_on.is_empty());
                assert!(crate::jobs::task::load(&data, &a)
                    .unwrap()
                    .depends_on
                    .is_empty());
                assert!(load_queue(&data).unwrap()[&a].depends_on.is_empty());
            }
            assert!(inner
                .update_task("other", &c, None, None, Some(vec![]))
                .is_err());

            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            let private = inner
                .assign(
                    "worker",
                    Scope::Dm,
                    "other",
                    Some("worker".into()),
                    "private".into(),
                    flags,
                )
                .unwrap();
            assert!(inner
                .validate_dependencies("owner", "", vec![private.clone()])
                .is_err());
            assert_eq!(
                inner
                    .validate_dependencies("other", "", vec![private.clone()])
                    .unwrap(),
                [private]
            );

            let mut record = crate::jobs::task::load(&data, &b).unwrap();
            record.depends_on = vec![c.clone()];
            crate::jobs::task::save(&data, &record).unwrap();
            assert!(inner.validate_dependencies("owner", "", vec![c]).is_err());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dependencies_wait_for_the_whole_chain_without_blocking_independent_work() {
        use crate::jobs::task::{PendingContinuation, TaskStatus};
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let upstream = submit(&mut inner, "worker", 0, &[]);
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.priority = 99;
            flags.depends_on = vec![upstream.clone()];
            let dependent = inner
                .assign(
                    "worker",
                    Scope::Room,
                    "owner",
                    None,
                    "dependent".into(),
                    flags,
                )
                .unwrap();
            assert!(inner.jobs[&dependent].life == Life::Queued);
            let independent = submit(&mut inner, "worker", -1, &[]);
            assert!(inner.jobs[&independent].life == Life::Inflight);
            inner.jobs.remove(&upstream);
            let mut record = crate::jobs::task::load(&data, &upstream).unwrap();
            for status in [
                TaskStatus::Queued,
                TaskStatus::Running,
                TaskStatus::Paused,
                TaskStatus::Blocked,
                TaskStatus::Failed,
                TaskStatus::Cancelled,
            ] {
                record.status = status;
                crate::jobs::task::save(&data, &record).unwrap();
                assert!(!inner.eligible(&inner.jobs[&dependent]), "{status:?}");
            }
            record.status = TaskStatus::Done;
            record.pending.push(PendingContinuation {
                runner: "offline".into(),
                ..Default::default()
            });
            crate::jobs::task::save(&data, &record).unwrap();
            assert!(!inner.eligible(&inner.jobs[&dependent]));
            record.pending.clear();
            record.deleted = true;
            crate::jobs::task::save(&data, &record).unwrap();
            assert!(!inner.eligible(&inner.jobs[&dependent]));
            std::fs::remove_file(data.join(format!("log/task/{upstream}.json"))).unwrap();
            assert!(!inner.eligible(&inner.jobs[&dependent]));
            record.deleted = false;
            crate::jobs::task::save(&data, &record).unwrap();

            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.parent = upstream.clone();
            flags.resources = vec!["shared".into()];
            let child = inner
                .assign(
                    "worker",
                    Scope::Room,
                    "owner",
                    None,
                    "continuation".into(),
                    flags,
                )
                .unwrap();
            assert_eq!(
                crate::jobs::task::owner(&data, &child),
                Some(upstream.clone())
            );
            assert!(inner
                .validate_dependencies("owner", "", vec![child.clone()])
                .is_err());
            assert_eq!(
                inner
                    .validate_dependencies("owner", "", vec![upstream.clone()])
                    .unwrap(),
                [upstream.clone()]
            );
            let mut record = crate::jobs::task::load(&data, &upstream).unwrap();
            record.status = TaskStatus::Done;
            crate::jobs::task::save(&data, &record).unwrap();
            assert!(!inner.eligible(&inner.jobs[&dependent]));
            inner.jobs.remove(&child);
            inner.schedule();
            assert!(inner.jobs[&dependent].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dependency_updates_rollback_both_stores_and_clear_explicitly() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let upstream = submit(&mut inner, "worker", 0, &["shared"]);
            let dependent = submit(&mut inner, "worker", 0, &["shared"]);
            let dependencies = vec![upstream.clone()];
            assert!(inner
                .update_task("owner", &upstream, None, None, Some(vec![]))
                .is_err());
            inner
                .update_task("owner", &dependent, None, None, Some(dependencies.clone()))
                .unwrap();
            inner
                .update_task("owner", &dependent, Some(3), None, None)
                .unwrap();
            for path in [
                "log/queue.json.tmp".to_string(),
                format!("log/task/{dependent}.json.tmp"),
            ] {
                std::fs::create_dir(data.join(&path)).unwrap();
                assert!(inner
                    .update_task("owner", &dependent, None, None, Some(vec![]))
                    .is_err());
                assert_eq!(inner.jobs[&dependent].depends_on, dependencies);
                assert_eq!(
                    load_queue(&data).unwrap()[&dependent].depends_on,
                    dependencies
                );
                assert_eq!(
                    crate::jobs::task::load(&data, &dependent)
                        .unwrap()
                        .depends_on,
                    dependencies
                );
                std::fs::remove_dir(data.join(&path)).unwrap();
            }
            inner
                .update_task("owner", &dependent, None, None, Some(vec![]))
                .unwrap();
            assert!(inner.jobs[&dependent].depends_on.is_empty());
            assert!(load_queue(&data).unwrap()[&dependent].depends_on.is_empty());
            assert!(crate::jobs::task::load(&data, &dependent)
                .unwrap()
                .depends_on
                .is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn dependencies_survive_resume_and_restart_and_legacy_data_defaults_empty() {
        let hub = hub().await;
        let data;
        let dependent;
        let upstream;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            upstream = submit(&mut inner, "worker", 0, &["file:/repo/src/lib.rs"]);
            let root = submit(&mut inner, "worker", 0, &["file:/repo/src/lib.rs"]);
            inner
                .update_task("owner", &root, None, None, Some(vec![upstream.clone()]))
                .unwrap();
            inner
                .control_task("owner", &root, crate::protocol::TaskAction::Pause)
                .unwrap();
            inner
                .control_task("owner", &root, crate::protocol::TaskAction::Resume)
                .unwrap();
            dependent = inner
                .jobs
                .values()
                .find(|job| job.parent == root)
                .unwrap()
                .id
                .clone();
            assert_eq!(inner.jobs[&dependent].depends_on, [upstream.clone()]);
            assert_eq!(inner.jobs[&dependent].resources, ["file:/repo/src/lib.rs"]);
            assert_eq!(
                load_queue(&data).unwrap()[&dependent].depends_on,
                [upstream.clone()]
            );

            let mut legacy = serde_json::to_value(&inner.jobs[&dependent]).unwrap();
            legacy.as_object_mut().unwrap().remove("depends_on");
            let legacy_data = data.join("legacy");
            std::fs::create_dir_all(legacy_data.join("log/task")).unwrap();
            std::fs::write(
                legacy_data.join("log/queue.json"),
                serde_json::to_vec(&vec![legacy]).unwrap(),
            )
            .unwrap();
            assert!(load_queue(&legacy_data).unwrap()[&dependent]
                .depends_on
                .is_empty());
            let mut legacy =
                serde_json::to_value(crate::jobs::task::load(&data, &root).unwrap()).unwrap();
            legacy.as_object_mut().unwrap().remove("depends_on");
            std::fs::write(
                legacy_data.join(format!("log/task/{root}.json")),
                serde_json::to_vec(&legacy).unwrap(),
            )
            .unwrap();
            assert!(crate::jobs::task::load(&legacy_data, &root)
                .unwrap()
                .depends_on
                .is_empty());
        }
        hub.shutdown().await;
        let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = restored.inner.lock().await;
            assert_eq!(inner.jobs[&dependent].depends_on, [upstream]);
            inner.clients.insert("worker".into(), Outbox::new());
            inner.schedule();
            assert!(inner.jobs[&dependent].life == Life::Queued);
        }
        restored.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn overlapping_workspaces_run_in_parallel_but_shared_resources_wait() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("owner".into(), Outbox::new());
            std::fs::create_dir_all(data.join("agents")).unwrap();
            for (name, cwd) in [
                ("a", "project"),
                ("b", "project/subdir"),
                ("c", "independent"),
                ("d", "service"),
            ] {
                let cwd = data.join(cwd);
                std::fs::create_dir_all(&cwd).unwrap();
                std::fs::write(data.join(format!("agents/{name}.md")), "worker").unwrap();
                inner.mounts.insert(
                    name.into(),
                    crate::agent::backends::Mount {
                        owner: "owner".into(),
                        cwd: cwd.to_str().unwrap().into(),
                        ..Default::default()
                    },
                );
            }
            let active = submit(&mut inner, "a", 0, &["api"]);
            let same_runner = submit(&mut inner, "a", 200, &["api"]);
            let same_workspace = submit(&mut inner, "b", 100, &[]);
            let same_resource = submit(&mut inner, "d", 90, &["api"]);
            assert!(inner.jobs[&same_workspace].life == Life::Inflight);
            assert_eq!(running(&inner), 2);
            let independent = submit(&mut inner, "c", -1, &[]);
            assert!(
                if BACKGROUND_LIMIT > 2 {
                    inner.jobs[&independent].life == Life::Inflight
                } else {
                    inner.jobs[&independent].life == Life::Queued
                }
            );
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            for id in [&same_runner, &same_resource] {
                assert!(inner.jobs[id].life == Life::Queued);
            }
            inner.jobs.remove(&active);
            inner.promote("a");
            assert!(inner.jobs[&same_runner].life == Life::Inflight);
            assert!(inner.jobs[&same_workspace].life == Life::Inflight);
            assert!(inner.jobs[&same_resource].life == Life::Queued);
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            inner.jobs.remove(&same_runner);
            inner.promote("a");
            assert!(inner.jobs[&same_workspace].life == Life::Inflight);
            assert!(inner.jobs[&same_resource].life == Life::Inflight);
            assert!(
                if BACKGROUND_LIMIT > 2 {
                    inner.jobs[&independent].life == Life::Inflight
                } else {
                    inner.jobs[&independent].life == Life::Queued
                }
            );
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn same_runner_uses_all_background_slots() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("owner".into(), Outbox::new());
            std::fs::create_dir_all(data.join("agents")).unwrap();
            std::fs::write(data.join("agents/worker-fiction.md"), "worker").unwrap();
            inner.mounts.insert(
                "worker-fiction".into(),
                crate::agent::backends::Mount {
                    owner: "owner".into(),
                    cwd: data.to_str().unwrap().into(),
                    ..Default::default()
                },
            );
            let jobs: Vec<_> = (0..4)
                .map(|_| submit(&mut inner, "worker-fiction", 0, &[]))
                .collect();
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            for id in &jobs[..BACKGROUND_LIMIT] {
                assert!(inner.jobs[id].life == Life::Inflight);
            }
            assert!(inner.jobs[&jobs[BACKGROUND_LIMIT]].life == Life::Queued);
            inner.jobs.remove(&jobs[0]);
            inner.promote("worker-fiction");
            assert!(inner.jobs[&jobs[BACKGROUND_LIMIT]].life == Life::Inflight);
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn similar_active_tasks_merge_but_unrelated_and_done_tasks_do_not() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner
                .clients
                .insert("owner-seat-fiction".into(), Outbox::new());
            inner.clients.insert("worker-fiction".into(), Outbox::new());
            let start = |inner: &mut Inner, text: &str| {
                inner.start_independent(
                    "owner-seat-fiction",
                    "person-fiction",
                    text.into(),
                    "worker-fiction".into(),
                    None,
                    false,
                    0,
                    Vec::new(),
                    Vec::new(),
                );
            };
            start(&mut inner, "Current 页面三个点下方要空一行");
            let root = inner
                .jobs
                .values()
                .min_by_key(|job| job.seq)
                .unwrap()
                .id
                .clone();
            start(&mut inner, "三个点上下都应该要一行");
            let record = crate::jobs::task::load(&data, &root).unwrap();
            assert_eq!(record.requirement_updates.len(), 1);
            assert!(record.goal.contains("三个点上下都应该要一行"));
            assert_eq!(crate::jobs::task::list(&data).len(), 1);
            assert!(inner.clients["owner-seat-fiction"]
                .inner
                .lock()
                .unwrap()
                .q
                .iter()
                .any(|message| {
                    serde_json::from_slice::<ServerMsg>(&message.frame[4..])
                        .is_ok_and(|msg| matches!(msg, ServerMsg::Sys { text, .. } if text == format!("已并入 {root}")))
                }));

            start(&mut inner, "修复登录接口超时并补充重试");
            assert_eq!(crate::jobs::task::list(&data).len(), 2);

            let linked: Vec<_> = inner
                .jobs
                .values()
                .filter(|job| crate::jobs::task::owner(&data, &job.id).as_deref() == Some(&root))
                .map(|job| job.id.clone())
                .collect();
            for id in linked {
                inner.jobs.remove(&id);
            }
            let mut record = crate::jobs::task::load(&data, &root).unwrap();
            record.status = crate::jobs::task::TaskStatus::Done;
            crate::jobs::task::save(&data, &record).unwrap();
            start(&mut inner, "Current 页面三个点下方要空一行");
            assert_eq!(crate::jobs::task::list(&data).len(), 3);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pending_ack_recovery_does_not_enqueue_the_same_continuation_twice() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            submit(&mut inner, "slot-fiction-a", 0, &[]);
            submit(&mut inner, "slot-fiction-b", 0, &[]);
            submit(&mut inner, "priority-fiction", 10, &[]);
            inner.clients.insert("next-fiction".into(), Outbox::new());
            let mut record = crate::jobs::task::load(&data, &id).unwrap();
            let pending = crate::jobs::task::PendingContinuation {
                parent: id.clone(),
                runner: "next-fiction".into(),
                text: "验证新增要求".into(),
                iter: 2,
                loop_max: crate::agent::job_loop::DEFAULT_MAX,
                ..Default::default()
            };
            record.pending.push(pending.clone());
            crate::jobs::task::save(&data, &record).unwrap();
            inner.finish_inflight("worker-fiction", &id, Phase::Done, "真实执行成功".into());
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == id)
                .unwrap()
                .clone();
            assert!(next.life == Life::Queued);
            assert!(load_queue(&data).unwrap().contains_key(&next.id));
            let mut stale = crate::jobs::task::load(&data, &id).unwrap();
            stale.pending.push(pending);
            crate::jobs::task::save(&data, &stale).unwrap();
            inner.schedule();
            assert!(crate::jobs::task::load(&data, &id)
                .unwrap()
                .pending
                .is_empty());
            assert_eq!(
                inner.jobs.values().filter(|job| job.parent == id).count(),
                1
            );
            assert!(inner.jobs.contains_key(&next.id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn confirmation_consumption_recovery_does_not_replay_a_completed_job() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let root = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight("worker-fiction", &root, Phase::Done,
                r#"请决定范围
RUMI_LOOP {"decision":"blocked","reason":"请决定范围","question":{"prompt":"只改桌面？","allow_input":true}}"#.into(),
            );
            inner
                .answer_task(
                    "owner",
                    &crate::protocol::TaskAnswer {
                        task_id: root.clone(),
                        question_id: root.clone(),
                        version: root.clone(),
                        submission_id: "confirmed".into(),
                        choice: None,
                        text: "只改桌面".into(),
                    },
                )
                .unwrap();
            let next = inner
                .jobs
                .values()
                .find(|job| job.parent == root)
                .unwrap()
                .clone();
            let pending = crate::jobs::task::PendingContinuation {
                parent: root.clone(),
                runner: next.runner.clone(),
                text: next.text.clone(),
                iter: next.iter,
                submission_id: next.submission_id.clone(),
                ..Default::default()
            };
            let verified = record_verification(&data, &next.id, "worker-fiction");
            inner.finish_inflight("worker-fiction", &next.id, Phase::Done, verified);
            assert!(!inner.jobs.contains_key(&next.id));
            let mut record = crate::jobs::task::load(&data, &root).unwrap();
            record.pending.push(pending);
            crate::jobs::task::save(&data, &record).unwrap();
            inner.schedule();
            assert!(crate::jobs::task::load(&data, &root)
                .unwrap()
                .pending
                .is_empty());
            assert!(!inner.jobs.values().any(|job| job.parent == root));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn pause_preserves_pending_requirements_but_stop_discards_them() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for action in [
                crate::protocol::TaskAction::Pause,
                crate::protocol::TaskAction::Stop,
            ] {
                let id = submit(&mut inner, "worker-fiction", 0, &[]);
                let mut record = crate::jobs::task::load(&data, &id).unwrap();
                record.pending.push(crate::jobs::task::PendingContinuation {
                    parent: id.clone(),
                    runner: "next-fiction".into(),
                    text: "新增要求".into(),
                    ..Default::default()
                });
                crate::jobs::task::save(&data, &record).unwrap();
                crate::jobs::control::record(&data, &id, action, "owner", &id).unwrap();
                inner.finish_inflight("worker-fiction", &id, Phase::Error, STOPPED.into());
                let after = crate::jobs::task::load(&data, &id).unwrap();
                assert_eq!(
                    after.pending.len(),
                    usize::from(action == crate::protocol::TaskAction::Pause)
                );
                assert!(inner.jobs.is_empty());
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_may_identify_its_own_chain_head_without_a_parent_cycle() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight(
                "worker-fiction",
                &id,
                Phase::Done,
                format!(
                "RUMI_LOOP {{\"decision\":\"continue\",\"task_id\":\"{id}\",\"task\":\"验证边界\"}}"
            ),
            );
            assert_eq!(inner.jobs.len(), 1);
            let next = inner.jobs.values().next().unwrap();
            assert_eq!(next.parent, id);
            assert_ne!(next.id, id);
            let record = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(record.goal, "worker-fiction");
            assert!(next.text.contains("验证边界"));
            assert_eq!(crate::jobs::task::owner(&data, &next.id), Some(id));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn review_ingress_and_recovery_discard_structured_guards() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            let before = crate::jobs::task::load(&data, &id).unwrap();
            let guard = r#"{"kind":"guard","reason":"重复派发已忽略"}"#;
            inner.queue_review(&source, Phase::Blocked, guard);
            assert!(inner.reviews.is_empty());
            inner.reviews.insert(
                id.clone(),
                ReviewEvent {
                    asker: source.asker.clone(),
                    runner: source.runner.clone(),
                    goal: source.goal.clone(),
                    result: guard.into(),
                    phase: "blocked".into(),
                    review_id: String::new(),
                },
            );
            inner.deliver_reviews();
            assert!(inner.reviews.is_empty());
            assert!(load_disk(&data).3.is_empty());
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.jobs.values().all(|job| job.review_of.is_empty()));
            assert!(load_queue(&data).unwrap().is_empty());
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn task_result_uses_real_runner_and_deduplicates_queued_reviews_by_source() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            submit(&mut inner, RUMI, 0, &[]);
            submit(&mut inner, "filler-fiction", 0, &[]);
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            // 显式更高优先级的排队任务先占空出的槽，复核留在队列里。
            submit(&mut inner, "waiting-fiction", 10, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            let verified = record_verification(&data, &id, "worker-fiction");
            inner.finish_inflight("worker-fiction", &id, Phase::Done, verified);
            let review = inner
                .jobs
                .values()
                .find(|job| job.review_of == id)
                .unwrap()
                .clone();
            assert!(review.life == Life::Queued);
            assert_eq!(review.runner, RUMI);
            assert_eq!(review.host, "host-fiction");
            let event: serde_json::Value = serde_json::from_str(&review.text).unwrap();
            assert_eq!(event["from"], "worker-fiction");
            assert_eq!(event["runner"], "worker-fiction");
            assert_eq!(event["asker"], source.asker);
            assert_eq!(event["source_id"], id);
            inner.queue_review(&source, Phase::Done, "重复结果");
            inner.reviews.get_mut(&id).unwrap().review_id.clear();
            inner.deliver_reviews();
            assert_eq!(inner.reviews[&id].review_id, review.id);
            inner.reviews.remove(&id);
            inner.queue_review(&source, Phase::Done, "真实执行成功");
            assert_eq!(inner.reviews[&id].review_id, review.id);
            assert_eq!(
                inner
                    .jobs
                    .values()
                    .filter(|job| job.review_of == id)
                    .count(),
                1
            );
            assert_eq!(
                load_queue(&data)
                    .unwrap()
                    .values()
                    .filter(|job| job.review_of == id)
                    .count(),
                1
            );
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn guard_results_leave_the_runner_live_and_do_not_create_review_work() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let before = crate::jobs::task::load(&data, &id).unwrap();
            for phase in [Phase::Done, Phase::Error] {
                inner.finish_inflight(
                    "worker-fiction",
                    &id,
                    phase,
                    "RUMI_LOOP {\"kind\":\"guard\",\"reason\":\"重复派发已忽略\"}".into(),
                );
            }
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
            assert!(inner.jobs[&id].life == Life::Inflight);
            assert!(inner.reviews.is_empty());
            assert!(load_queue(&data).unwrap().is_empty());
            assert_eq!(
                crate::jobs::task::read_log(&data, &id)
                    .iter()
                    .filter(|line| line["event"] == "guard")
                    .count(),
                1
            );
            let verified = record_verification(&data, &id, "worker-fiction");
            inner.finish_inflight("worker-fiction", &id, Phase::Done, verified);
            let after = crate::jobs::task::load(&data, &id).unwrap();
            assert_eq!(after.status, crate::jobs::task::TaskStatus::Done);
            assert_eq!(after.result, "真实执行成功");
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn duplicate_handoff_guard_preserves_a_successful_result() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.jobs.get_mut(&id).unwrap().task = true;
            let source = inner.jobs[&id].clone();
            let verified = record_verification(&data, &id, "worker-fiction");
            inner.finish_inflight("worker-fiction", &id, Phase::Done, verified);
            let before = crate::jobs::task::load(&data, &id).unwrap();
            inner.reviews.clear();
            inner.handoff(&source, &source.runner, "重复派发", "真实执行成功");
            let mut relayed = source.clone();
            relayed.relay_path.push("other-fiction".into());
            inner.clients.insert("other-fiction".into(), Outbox::new());
            inner.agents.insert("other-fiction".into());
            assert!(inner.relay_answer(&relayed, "@other-fiction 重复派发"));
            assert_eq!(crate::jobs::task::load(&data, &id).unwrap(), before);
            assert!(inner.reviews.is_empty());
            assert!(inner.jobs.is_empty());
            assert!(load_queue(&data).unwrap().is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_resolves_executor_and_host_without_substituting_the_asker() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for name in ["slot-fiction-a", "slot-fiction-b", "slot-fiction-c"] {
                submit(&mut inner, name, 0, &[]);
            }
            inner.clients.insert("host-fiction".into(), Outbox::new());
            inner.editor = Some("host-fiction".into());
            for review in [false, true] {
                let mut flags = AskFlags::task(None);
                flags.task = true;
                if review {
                    flags.review_of = "source-fiction".into();
                }
                let id = inner
                    .assign(
                        RUMI,
                        Scope::Room,
                        "asker-fiction",
                        None,
                        "检查任务".into(),
                        flags,
                    )
                    .unwrap();
                let saved = load_queue(&data).unwrap();
                assert_eq!(saved[&id].runner, RUMI);
                assert_eq!(saved[&id].host, "host-fiction");
                assert_eq!(saved[&id].asker, "asker-fiction");
            }
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_rejects_unresolved_executors_even_when_the_asker_is_online() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            inner.clients.insert("asker-fiction".into(), Outbox::new());
            for runner in ["missing-fiction", RUMI, ""] {
                assert!(inner
                    .assign(
                        runner,
                        Scope::Room,
                        "asker-fiction",
                        None,
                        "检查任务".into(),
                        AskFlags::task(None)
                    )
                    .is_none());
            }
            assert!(inner.jobs.is_empty());
            assert!(!data.join("log/queue.json").exists());
            assert!(inner.resolve_runner(None).is_err());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_is_a_persistent_task_todo_until_the_chain_is_idle() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "worker-fiction", 0, &[]);
            inner
                .clients
                .insert("dialogue-fiction".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue-fiction",
                    Scope::Room,
                    "owner",
                    None,
                    "新增边界要求".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue-fiction", &front, Phase::Done, format!(
                "RUMI_LOOP {{\"decision\":\"continue\",\"task_id\":\"{active}\",\"task\":\"验证新增边界\",\"checkpoint\":{{\"acceptance\":\"边界测试通过\"}}}}"
            ));
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
            let record = crate::jobs::task::load(&data, &active).unwrap();
            assert_eq!(record.pending.len(), 1);
            assert!(record.goal.contains("worker-fiction"));
            assert!(record.goal.contains("新增边界要求"));
            assert!(record
                .acceptance
                .iter()
                .any(|check| check.contains("边界测试通过")));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let tasks = crate::jobs::task::view(&data, &rows, "owner");
            assert_eq!(tasks.len(), 1);
            assert!(tasks[0].goal.contains("新增边界要求"));
            inner.finish_inflight("worker-fiction", &active, Phase::Done, "执行成功".into());
            assert!(crate::jobs::task::load(&data, &active)
                .unwrap()
                .pending
                .is_empty());
            assert_eq!(inner.jobs.len(), 1);
            let next = inner.jobs.values().next().unwrap();
            assert_eq!(crate::jobs::task::owner(&data, &next.id), Some(active));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn continuation_rejects_missing_and_cross_asker_parents() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.clients.insert("other-fiction".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            let foreign = inner
                .assign(
                    "other-fiction",
                    Scope::Room,
                    "stranger-fiction",
                    None,
                    "别人的任务".into(),
                    flags,
                )
                .unwrap();
            let mut source = inner.jobs[&first].clone();
            assert!(inner.link_task(&mut source, "missing-fiction").is_err());
            assert!(inner.link_task(&mut source, &foreign).is_err());
            assert_eq!(source.parent, "");
            assert!(crate::jobs::task::load(&data, &foreign)
                .unwrap()
                .requirement_updates
                .is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn explicit_merge_allows_same_asker_and_own_descendants_but_not_cycles() {
        use super::super::jobs::Link;
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "worker-fiction", 0, &[]);
            let second = submit(&mut inner, "other-fiction", 0, &[]);
            // a) 同一提出人跨链：显式并入放行。
            let mut source = inner.jobs[&first].clone();
            assert_eq!(inner.link_task(&mut source, &second), Ok(Link::Merged));
            assert_eq!(source.parent, second);

            // b) 目标是自己的后代：已在同链，按成功处理，链关系不变。
            let mut flags = AskFlags::task(None);
            flags.managed = true;
            flags.loop_on = false;
            flags.task = true;
            flags.parent = first.clone();
            let child = inner
                .assign(
                    "worker-fiction",
                    Scope::Room,
                    "owner",
                    None,
                    "追加要求".into(),
                    flags,
                )
                .unwrap();
            let mut source = inner.jobs[&first].clone();
            assert_eq!(inner.link_task(&mut source, &child), Ok(Link::SameChain));
            assert_eq!(source.parent, "");

            // 真环（数据里 A→B→A）仍拒绝。
            for (id, parent) in [
                ("cycle-a-fiction", "cycle-b-fiction"),
                ("cycle-b-fiction", "cycle-a-fiction"),
            ] {
                crate::jobs::persist_meta(
                    &data,
                    id,
                    "owner",
                    "worker-fiction",
                    "inflight",
                    "环",
                    "",
                    1,
                    parent,
                    1,
                    "managed_task",
                    "room",
                    "",
                );
            }
            let mut source = inner.jobs[&second].clone();
            assert!(inner.link_task(&mut source, "cycle-a-fiction").is_err());

            // 已结束的任务不能并入。
            let mut record = crate::jobs::task::load(&data, &second).unwrap();
            record.status = crate::jobs::task::TaskStatus::Done;
            crate::jobs::task::save(&data, &record).unwrap();
            let mut source = inner.jobs[&first].clone();
            assert!(inner.link_task(&mut source, &second).is_err());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn merged_result_settles_without_blocking_or_continuing() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let target = submit(&mut inner, "other-fiction", 0, &[]);
            let id = submit(&mut inner, "worker-fiction", 0, &[]);
            inner.finish_inflight(
                "worker-fiction",
                &id,
                Phase::Done,
                format!("已绑定原任务并完成\nRUMI_LOOP {{\"decision\":\"continue\",\"task_id\":\"{target}\",\"task\":\"再看一遍\"}}"),
            );
            assert!(!inner.jobs.contains_key(&id));
            assert!(!inner
                .jobs
                .values()
                .any(|job| job.parent == id || job.parent == target && job.id != target));
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let row = rows.iter().rev().find(|row| row.id == id).unwrap();
            assert_ne!(row.phase, "blocked", "{row:?}");
            assert!(!row.result.contains("不属于当前任务链"));
            assert!(!row.result.contains("形成环"));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn background_slots_leave_one_independent_conversation_slot() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for name in ["a", "b", "c"].into_iter().take(BACKGROUND_LIMIT) {
                submit(&mut inner, name, 0, &[]);
            }
            let pending = submit(&mut inner, "d", 100, &[]);
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            assert!(inner.jobs[&pending].life == Life::Queued);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign("dialogue", Scope::Room, "owner", None, "进度".into(), flags)
                .unwrap();
            assert_eq!(running(&inner), BACKGROUND_LIMIT + 1);
            assert!(inner.jobs[&front].life == Life::Inflight);
            assert!(inner.jobs[&pending].life == Life::Queued);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn priority_is_stable_non_preemptive_and_rechecks_conflicts() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let a = submit(&mut inner, "a", 0, &["project"]);
            let b = submit(&mut inner, "b", 0, &[]);
            submit(&mut inner, "c", 0, &[]);
            let conflicting = submit(&mut inner, "other", 100, &["project"]);
            let low = submit(&mut inner, "d", -1, &[]);
            let first = submit(&mut inner, "e", 10, &[]);
            let second = submit(&mut inner, "f", 10, &[]);
            assert!(inner.jobs[&a].life == Life::Inflight);
            inner.jobs.remove(&b);
            inner.promote("b");
            assert!(inner.jobs[&first].life == Life::Inflight);
            assert!(inner.jobs[&second].life == Life::Queued);
            assert!(inner.jobs[&low].life == Life::Queued);
            assert!(inner.jobs[&conflicting].life == Life::Queued);
            inner.jobs.remove(&a);
            inner.promote("a");
            assert!(inner.jobs[&conflicting].life == Life::Inflight);
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_answers_cannot_settle_live_tasks_and_execution_is_deferred() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &[]);
            submit(&mut inner, "b", 0, &[]);
            submit(&mut inner, "c", 0, &[]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign("dialogue", Scope::Room, "owner", None, "进度".into(), flags)
                .unwrap();
            inner.finish_inflight(
                "dialogue",
                &front,
                Phase::Done,
                format!("仍在运行\nRUMI_LOOP {{\"decision\":\"done\",\"task_id\":\"{active}\"}}"),
            );
            assert!(inner.jobs[&active].life == Life::Inflight);
            let rows = crate::jobs::query(
                &data,
                &crate::jobs::JobQuery {
                    id: Some(front),
                    limit: 1,
                },
            );
            assert!(
                rows[0].parent.is_empty(),
                "a progress answer cannot join the execution chain"
            );
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "新需求".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight(
                    "dialogue", &front, Phase::Done,
                    "RUMI_LOOP {\"decision\":\"continue\",\"kind\":\"task\",\"task\":\"执行新需求并验证\"}".into(),
                );
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            let deferred = inner.jobs.values().find(|job| job.parent == front).unwrap();
            assert!(!deferred.foreground);
            assert!(deferred.life == Life::Queued);
            assert!(deferred.text.contains("执行新需求并验证"));
            assert!(load_queue(&data).unwrap().contains_key(&deferred.id));
            assert!(inner.jobs[&active].life == Life::Inflight);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn stopping_one_task_preserves_and_starts_its_queued_successor() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let first = submit(&mut inner, "a", 0, &[]);
            let next = submit(&mut inner, "a", 0, &[]);
            inner.finish_inflight("a", &first, Phase::Error, STOPPED.into());
            assert!(inner.jobs[&next].life == Life::Inflight);
            assert!(!inner.jobs.contains_key(&first));
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_survives_disconnect_and_restart_without_replaying_running_work() {
        let hub = hub().await;
        let data;
        let pending;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["shared"]);
            pending = submit(&mut inner, "a", 7, &["shared"]);
            inner.cancel_host("a");
            assert!(!inner.jobs.contains_key(&active));
            assert!(inner.jobs.contains_key(&pending));
            let saved = load_queue(&data).unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[&pending].priority, 7);
            assert_eq!(saved[&pending].resources, ["shared"]);
        }
        hub.shutdown().await;
        let restored = start_hub("127.0.0.1", 0, String::new(), data.clone())
            .await
            .unwrap();
        {
            let mut inner = restored.inner.lock().await;
            assert_eq!(inner.jobs.len(), 1);
            assert!(inner.seq > inner.jobs[&pending].seq);
            inner.clients.insert("a".into(), Outbox::new());
            inner.schedule();
            assert!(inner.jobs[&pending].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
        }
        restored.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn queue_has_no_count_limit_and_write_failure_rejects_submission() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            for _ in 0..130 {
                submit(&mut inner, "a", 0, &[]);
            }
            assert_eq!(running(&inner), BACKGROUND_LIMIT);
            assert_eq!(load_queue(&data).unwrap().len(), 130 - BACKGROUND_LIMIT);
            std::fs::create_dir(data.join("log/queue.json.tmp")).unwrap();
            let failed = inner.assign(
                "a",
                Scope::Room,
                "owner",
                None,
                "must fail".into(),
                AskFlags::task(None),
            );
            assert!(failed.is_none());
            assert_eq!(inner.jobs.len(), 130);
            assert_eq!(load_queue(&data).unwrap().len(), 130 - BACKGROUND_LIMIT);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn scheduling_updates_are_persistent_stable_and_rollback_on_write_failure() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["shared"]);
            let first = submit(&mut inner, "a", 5, &["shared"]);
            let second = submit(&mut inner, "a", 0, &["shared"]);
            assert_eq!(inner.queue_order(&first), 1);
            inner
                .update_task(
                    "owner",
                    &second,
                    Some(10),
                    Some(vec![" shared ".into(), "shared".into()]),
                    None,
                )
                .unwrap();
            assert_eq!(inner.queue_order(&second), 1);
            assert_eq!(inner.queue_order(&first), 2);
            assert_eq!(load_queue(&data).unwrap()[&second].resources, ["shared"]);
            let rec = crate::jobs::task::load(&data, &second).unwrap();
            assert_eq!(rec.priority, 10);
            assert_eq!(rec.resources, ["shared"]);
            inner
                .update_task("owner", &second, Some(5), None, None)
                .unwrap();
            assert_eq!(
                inner.queue_order(&first),
                1,
                "equal priority retains submission order"
            );
            assert!(inner
                .update_task("owner", &active, None, Some(vec!["changed".into()]), None)
                .is_err());
            assert!(inner
                .update_task("other", &second, Some(20), None, None)
                .is_err());
            assert!(inner
                .update_task("owner", &second[..4], Some(20), None, None)
                .is_err());
            std::fs::create_dir(data.join("log/queue.json.tmp")).unwrap();
            assert!(inner
                .update_task("owner", &second, Some(99), None, None)
                .is_err());
            assert_eq!(inner.jobs[&second].priority, 5);
            assert_eq!(load_queue(&data).unwrap()[&second].priority, 5);
            assert_eq!(crate::jobs::task::load(&data, &second).unwrap().priority, 5);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn exact_controls_touch_only_one_task_and_resume_keeps_scheduling_fields() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &["shared"]);
            let queued = submit(&mut inner, "a", 7, &["shared"]);
            let other = submit(&mut inner, "b", 0, &[]);
            assert!(inner
                .control_task("owner", "a", crate::protocol::TaskAction::Stop)
                .is_err());
            inner
                .control_task("owner", &queued, crate::protocol::TaskAction::Pause)
                .unwrap();
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(inner.jobs[&other].life == Life::Inflight);
            assert!(!inner.jobs.contains_key(&queued));
            assert_eq!(
                crate::jobs::task::load(&data, &queued).unwrap().status,
                crate::jobs::task::TaskStatus::Paused
            );
            inner
                .control_task("owner", &queued, crate::protocol::TaskAction::Resume)
                .unwrap();
            let resumed = inner
                .jobs
                .values()
                .find(|job| job.parent == queued)
                .unwrap();
            assert_eq!(resumed.priority, 7);
            assert_eq!(resumed.resources, ["shared"]);
            assert!(resumed.life == Life::Queued);
            assert_eq!(running(&inner), 2);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_condition_update_waits_without_changing_live_execution() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 8, &["shared"]);
            inner.clients.insert("dialogue".into(), Outbox::new());
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "条件更新".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue", &front, Phase::Done, format!(
                "已记录条件更新\nRUMI_LOOP {{\"decision\":\"continue\",\"kind\":\"task\",\"task_id\":\"{active}\",\"task\":\"应用更新后按原验收标准验证\"}}"
            ));
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(!inner.jobs[&active].isolated_stop);
            let record = crate::jobs::task::load(&data, &active).unwrap();
            assert_eq!(record.pending.len(), 1);
            assert_eq!(record.priority, 8);
            assert_eq!(record.resources, ["shared"]);
            assert!(record.goal.contains("条件更新"));
            assert_eq!(
                crate::jobs::task::load(&data, &active).unwrap().status,
                crate::jobs::task::TaskStatus::Running
            );
            assert_eq!(
                inner.task_job(&active).unwrap().as_deref(),
                Some(active.as_str())
            );
            inner.finish_inflight("a", &active, Phase::Done, "原步骤完成".into());
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active)
                .unwrap();
            assert!(deferred.life == Life::Inflight);
            assert_eq!(running(&inner), 1);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn explicit_pause_holds_linked_updates_until_resume_and_stop_only_clears_that_chain() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 0, &[]);
            let unrelated = submit(&mut inner, "other", 0, &[]);
            let mut updates = Vec::new();
            for runner in ["b", "c"] {
                inner.clients.insert(runner.into(), Outbox::new());
                let mut flags = AskFlags::task(None);
                flags.managed = true;
                flags.parent = active.clone();
                flags.loop_on = false;
                let id = inner
                    .assign(runner, Scope::Room, "owner", None, "条件更新".into(), flags)
                    .unwrap();
                assert!(inner.jobs[&id].life == Life::Queued);
                updates.push(id);
            }
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Pause)
                .unwrap();
            assert!(updates.iter().all(|id| inner.jobs[id].held));
            let saved = load_queue(&data).unwrap();
            assert!(updates.iter().all(|id| saved[id].held));
            inner.finish_inflight("a", &active, Phase::Error, STOPPED.into());
            assert_eq!(running(&inner), 1);
            assert!(inner.jobs[&unrelated].life == Life::Inflight);
            inner
                .update_task(
                    "owner",
                    &active,
                    Some(12),
                    Some(vec!["new-resource".into()]),
                    None,
                )
                .unwrap();
            assert!(updates
                .iter()
                .all(|id| inner.jobs[id].priority == 12
                    && inner.jobs[id].resources == ["new-resource"]));
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Resume)
                .unwrap();
            assert!(inner.jobs[&updates[0]].life == Life::Inflight);
            assert!(inner.jobs[&updates[1]].life == Life::Queued);
            inner
                .control_task("owner", &active, crate::protocol::TaskAction::Stop)
                .unwrap();
            assert!(!inner.jobs.contains_key(&updates[1]));
            inner.finish_inflight("b", &updates[0], Phase::Error, STOPPED.into());
            assert_eq!(running(&inner), 1);
            assert!(inner.jobs[&unrelated].life == Life::Inflight);
            assert!(load_queue(&data).unwrap().is_empty());
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn foreground_handoff_keeps_task_link_and_waits_for_conflicting_work() {
        let hub = hub().await;
        let data;
        {
            let mut inner = hub.inner.lock().await;
            data = inner.data.clone();
            let active = submit(&mut inner, "a", 9, &["project"]);
            for name in ["dialogue", "next"] {
                inner.clients.insert(name.into(), Outbox::new());
            }
            let mut flags = AskFlags::task(None);
            flags.foreground = true;
            let front = inner
                .assign(
                    "dialogue",
                    Scope::Room,
                    "owner",
                    None,
                    "交接条件更新".into(),
                    flags,
                )
                .unwrap();
            inner.finish_inflight("dialogue", &front, Phase::Done, format!(
                "交给 next 排队处理\nRUMI_LOOP {{\"decision\":\"handoff\",\"task_id\":\"{active}\",\"to\":\"next\",\"task\":\"应用更新并按原验收标准验证\"}}"
            ));
            let deferred = inner
                .jobs
                .values()
                .find(|job| job.parent == active)
                .unwrap();
            assert!(deferred.life == Life::Queued);
            assert!(deferred.task && deferred.managed);
            assert_eq!(deferred.priority, 9);
            assert_eq!(deferred.resources, ["project"]);
            assert!(deferred.goal.contains("交接条件更新"));
            assert!(inner.jobs[&active].life == Life::Inflight);
            assert!(!inner.jobs[&active].isolated_stop);
        }
        hub.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
    }
}

impl Inner {
    pub(super) fn queue_order(&self, id: &str) -> u64 {
        let mut pending: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.life == Life::Queued && !job.foreground && !job.chat && !job.held)
            .collect();
        pending.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then(a.seq.cmp(&b.seq))
                .then(a.id.cmp(&b.id))
        });
        pending
            .iter()
            .position(|job| job.id == id)
            .map_or(0, |i| i as u64 + 1)
    }

    pub(super) fn update_task(
        &mut self,
        who: &str,
        id: &str,
        priority: Option<i32>,
        resources: Option<Vec<String>>,
        depends_on: Option<Vec<String>>,
    ) -> Result<(), String> {
        if priority.is_none() && resources.is_none() && depends_on.is_none() {
            return Err("缺少优先级、资源或依赖更新".into());
        }
        let rows = crate::jobs::query(
            &self.data,
            &crate::jobs::JobQuery {
                id: None,
                limit: usize::MAX,
            },
        );
        let task = crate::jobs::task::view(&self.data, &rows, who)
            .into_iter()
            .find(|task| task.id == id || task.job_id == id)
            .ok_or("任务不存在或不可见；请指定完整任务 id")?;
        let mut record = crate::jobs::task::load(&self.data, &task.id).ok_or("任务记录不存在")?;
        if record.source.from != who {
            return Err("只能更新自己提出的任务".into());
        }
        let live = self.task_job(if self.jobs.contains_key(id) {
            id
        } else {
            &task.id
        })?;
        let old_job = live.as_ref().and_then(|id| self.jobs.get(id)).cloned();
        if (resources.is_some() || depends_on.is_some())
            && old_job
                .as_ref()
                .is_some_and(|job| job.life == Life::Inflight)
        {
            return Err("执行中的资源或依赖不能修改；请明确暂停该任务后再更新".into());
        }
        if let Some(priority) = priority {
            record.priority = priority;
        }
        if let Some(resources) = resources {
            record.resources = normalize_resources(resources)?;
        }
        if let Some(dependencies) = depends_on {
            record.depends_on = self.validate_dependencies(who, &task.id, dependencies)?;
        }
        let originals: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                if id == task.id {
                    job.id == task.id
                        || crate::jobs::task::owner(&self.data, &job.id).as_deref()
                            == Some(&task.id)
                } else {
                    live.as_deref() == Some(&job.id)
                }
            })
            .cloned()
            .collect();
        for original in &originals {
            let job = self.jobs.get_mut(&original.id).unwrap();
            job.priority = record.priority;
            job.resources = record.resources.clone();
            job.depends_on = record.depends_on.clone();
        }
        if let Err(error) = self.save_queue() {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            return Err(error);
        }
        if let Err(error) = crate::jobs::task::save(&self.data, &record) {
            for job in originals {
                self.jobs.insert(job.id.clone(), job);
            }
            self.save_queue()?;
            return Err(format!("任务调度信息保存失败：{error}"));
        }
        crate::jobs::task::append_log(
            &self.data,
            &task.id,
            "schedule:update",
            None,
            &task.job_id,
            who,
        );
        self.schedule();
        self.publish_tasks();
        Ok(())
    }

    pub(super) fn task_job(&self, id: &str) -> Result<Option<String>, String> {
        if self
            .jobs
            .get(id)
            .is_some_and(|job| !job.foreground && !job.chat)
        {
            return Ok(Some(id.into()));
        }
        let mut jobs = self.jobs.values().filter(|job| {
            !job.foreground
                && !job.chat
                && (job.id == id
                    || crate::jobs::task::owner(&self.data, &job.id).as_deref() == Some(id))
        });
        let candidates: Vec<_> = jobs.by_ref().collect();
        let active: Vec<_> = candidates
            .iter()
            .filter(|job| job.life == Life::Inflight)
            .collect();
        if let [job] = active.as_slice() {
            return Ok(Some(job.id.clone()));
        }
        let first = candidates
            .iter()
            .min_by_key(|job| job.seq)
            .map(|job| job.id.clone());
        if candidates.iter().all(|job| job.held) {
            return Ok(first);
        }
        if candidates.len() > 1 {
            return Err("任务链有多个待执行项；请先明确具体任务，未改变任何状态".into());
        }
        Ok(first)
    }

    fn conflicts(&self, left: &Job, right: &Job) -> bool {
        let root = |job: &Job| crate::jobs::task::owner(&self.data, &job.id);
        if let (Some(a), Some(b)) = (root(left), root(right)) {
            if a == b {
                return true;
            }
        }
        left.resources
            .iter()
            .any(|key| right.resources.contains(key))
    }

    pub(super) fn eligible(&self, job: &Job) -> bool {
        if job.held {
            return false;
        }
        if crate::jobs::task::owner(&self.data, &job.id)
            .and_then(|id| crate::jobs::task::load(&self.data, &id))
            .is_some_and(|record| crate::jobs::task::answer_withdrawn(&record, &job.submission_id))
        {
            return false;
        }
        let runner = if job.rumi { RUMI } else { &job.runner };
        if self.runner_host(runner).is_none() {
            return false;
        }
        let foreground = job.foreground || job.chat;
        if !foreground
            && job.depends_on.iter().any(|id| {
                !crate::jobs::task::load(&self.data, id).is_some_and(|record| {
                    !record.deleted
                        && record.status == crate::jobs::task::TaskStatus::Done
                        && record.pending.is_empty()
                        && !self.jobs.values().any(|active| {
                            !active.foreground
                                && !active.chat
                                && (active.id == *id
                                    || crate::jobs::task::owner(&self.data, &active.id).as_deref()
                                        == Some(id))
                        })
                })
            })
        {
            return false;
        }
        let active: Vec<_> = self
            .jobs
            .values()
            .filter(|other| other.id != job.id && other.life == Life::Inflight)
            .collect();
        if foreground {
            return !active.iter().any(|other| other.foreground || other.chat);
        }
        let background: Vec<_> = active
            .into_iter()
            .filter(|other| !other.foreground && !other.chat)
            .collect();
        background.len() < BACKGROUND_LIMIT
            && !background.iter().any(|other| self.conflicts(job, other))
    }

    /// Re-evaluate every candidate, rather than blocking independent work behind
    /// a higher-priority job that currently conflicts.
    pub(super) fn schedule(&mut self) {
        if self.scheduling {
            return;
        }
        self.scheduling = true;
        self.activate_pending();
        loop {
            let next = self
                .jobs
                .values()
                .filter(|job| job.life == Life::Queued && self.eligible(job))
                .max_by(|a, b| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| b.seq.cmp(&a.seq))
                        .then_with(|| b.id.cmp(&a.id))
                })
                .map(|job| job.id.clone());
            let Some(id) = next else { break };
            self.launch(&id);
            if self
                .jobs
                .get(&id)
                .is_some_and(|job| job.life == Life::Queued)
            {
                break;
            }
        }
        self.scheduling = false;
    }
}
