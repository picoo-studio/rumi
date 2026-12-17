//! Apply execution and plan events to a task.

use super::*;
use crate::ledger;

pub(super) fn append_step_note(rec: &mut TaskRecord, note: &str) -> Option<u32> {
    let n = confirmation_step(rec);
    let step = rec.steps.iter_mut().find(|step| step.n == n)?;
    if !step.summary.lines().any(|line| line == note) {
        if !step.summary.is_empty() {
            step.summary.push('\n');
        }
        step.summary.push_str(note);
    }
    step.summary = ledger::step_summary::normalize(&step.summary, step.status);
    Some(n)
}

pub(super) fn settle_running_events(events: &mut [TaskStep], ts: u64) {
    for step in events {
        if step.status == StepStatus::Running {
            step.status = StepStatus::Done;
            if step.started_ms == 0 {
                step.started_ms = ts;
            }
            if step.ended_ms == 0 {
                step.ended_ms = ts.max(step.started_ms);
            }
        }
    }
}

fn append_progress_event(rec: &mut TaskRecord, job_id: &str, text: &str, ts: u64) -> Option<u32> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let title = lines.next()?;
    let summary = lines.collect::<Vec<_>>().join("\n");
    if rec
        .events
        .last()
        .is_some_and(|step| step.job_id == job_id && step.title == title && step.summary == summary)
    {
        return None;
    }
    settle_running_events(&mut rec.events, ts);
    let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
    rec.events.push(TaskStep {
        n,
        title: title.to_string(),
        status: StepStatus::Running,
        agent: rec.runner.clone(),
        started_ms: ts,
        ended_ms: 0,
        summary,
        job_id: job_id.to_string(),
        ..TaskStep::default()
    });
    Some(n)
}

pub(super) fn update_step_checks(rec: &mut TaskRecord, now: u64) {
    if rec.acceptance_result.is_empty() {
        return;
    }
    let complete = !rec.acceptance.is_empty() && completion_gate_error(rec).is_none();
    let last = rec.steps.last().map(|step| step.n);
    for step in &mut rec.steps {
        let checks: Vec<_> = rec
            .acceptance_result
            .iter()
            .filter(|result| result.step == step.n || (complete && Some(step.n) == last))
            .collect();
        if checks.is_empty() {
            continue;
        }
        step.status = if checks.iter().any(|result| result.result == "fail") {
            StepStatus::Failed
        } else if checks
            .iter()
            .all(|result| result.result == "pass" && !result.evidence.trim().is_empty())
        {
            StepStatus::Done
        } else {
            StepStatus::Pending
        };
        for result in checks {
            let note = format!("{} · {}", result.text, result.evidence);
            if !step.summary.lines().any(|line| line == note) {
                if !step.summary.is_empty() {
                    step.summary.push('\n');
                }
                step.summary.push_str(&note);
            }
        }
        if step.started_ms == 0 {
            step.started_ms = now;
        }
        step.ended_ms = match step.status {
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped if step.ended_ms == 0 => {
                now
            }
            StepStatus::Done | StepStatus::Failed | StepStatus::Skipped => step.ended_ms,
            _ => 0,
        };
    }
    rec.cursor = rec
        .steps
        .iter()
        .find(|step| !matches!(step.status, StepStatus::Done | StepStatus::Skipped))
        .map_or(0, |step| step.n);
}

fn settle_step_endings(steps: &mut [TaskStep], task_terminal: bool, ts: u64) {
    for step in steps {
        if step.ended_ms == 0
            && (task_terminal
                || matches!(
                    step.status,
                    StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
                ))
        {
            step.ended_ms = ts;
        }
    }
}

fn settle_unended_steps(rec: &mut TaskRecord, ts: u64) {
    let task_terminal = rec.status.is_execution_terminal() || rec.status == TaskStatus::Paused;
    settle_step_endings(&mut rec.steps, task_terminal, ts);
    settle_step_endings(&mut rec.events, task_terminal, ts);
}

pub fn on_progress(data: &Path, job_id: &str, text: &str) {
    let Some(id) = owner(data, job_id) else {
        return;
    };
    let Some(mut rec) = load(data, &id) else {
        return;
    };
    if ledger::step_summary::progress_text(text).is_empty() {
        return;
    }
    let now = rumi_core::protocol::now_ms();
    let step = append_step_note(&mut rec, text);
    let event = append_progress_event(&mut rec, job_id, text, now);
    if step.is_none() && event.is_none() {
        return;
    }
    rec.updated_ms = now;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务进展保存失败 {id}: {error}"));
        return;
    }
    append_log(data, &id, "progress", step.or(event), job_id, text);
}

fn source_of(ev: &JobEvent) -> SourceKind {
    if cron_of(ev.submission_id).is_some() {
        return SourceKind::Cron;
    }
    if audit_submission(ev.submission_id) {
        return SourceKind::Audit;
    }
    match ev.kind {
        "task" | "managed_task" => SourceKind::Slash,
        "review" => SourceKind::Agent,
        _ => SourceKind::Chat,
    }
}

/// 写侧投影归一：把本次 job phase 与卡上控制字段合并成落盘状态。
/// 读侧统一读快照、不再重算；这里只在 on_job 落盘前用一次，是投影的写侧本体。
fn written_status(phase: &str, result: &str, rec: &TaskRecord) -> String {
    let completed = completion_error(rec).is_none();
    if rec.status == TaskStatus::Done && completed && !ledger::is_unfinished_task_phase(phase) {
        return "done".into();
    }
    let verified = completed
        && (rec.status == TaskStatus::Done
            || rec.acceptance.iter().any(|check| !check.trim().is_empty()));
    if (phase == "cleared" || (phase == "error" && result == rumi_core::protocol::STOPPED))
        && verified
    {
        return "done".into();
    }
    if rec.status == TaskStatus::Cancelled {
        return "cancelled".into();
    }
    if rec.status == TaskStatus::NotExecuted {
        return "not_executed".into();
    }
    if rec.awaiting_receipt_review() {
        return "blocked".into();
    }
    if rec.needs_orchestrator {
        return "blocked".into();
    }
    if rec.status == TaskStatus::Paused && !phase.is_empty() {
        return "paused".into();
    }
    if ledger::control::pending_confirmation(rec).is_some() {
        return "blocked".into();
    }
    if matches!(phase, "cleared" | "blocked")
        || (matches!(phase, "done" | "accepted") && !completed)
    {
        return if !rec.pending.is_empty() {
            "queued"
        } else if verified {
            "done"
        } else {
            "paused"
        }
        .into();
    }
    match rec.status {
        TaskStatus::Paused if phase.is_empty() => {
            return if verified {
                "done"
            } else if !rec.pending.is_empty() {
                "queued"
            } else {
                "paused"
            }
            .into();
        }
        TaskStatus::Queued
            if !rec.pending.is_empty() || matches!(phase, "" | "blocked" | "planned") =>
        {
            return "queued".into();
        }
        TaskStatus::Done if matches!(phase, "" | "blocked" | "planned") => {
            return "done".into();
        }
        TaskStatus::Planned if phase.is_empty() => return "planned".into(),
        _ => {}
    }
    match (phase, result) {
        ("error", rumi_core::protocol::STOPPED) => "cancelled".into(),
        ("cleared" | "blocked" | "continue" | "handoff", _) => "paused".into(),
        _ => phase.to_string(),
    }
}

/// 建或更新 job 所属的任务。kind 为空的普通对话不建记录（进行中的由 task_list 现场列出）。
pub fn on_job(data: &Path, ev: &JobEvent) -> Option<TaskRecord> {
    on_job_with_acceptance(data, ev, None, |_| {})
}

pub(crate) fn on_job_with_acceptance(
    data: &Path,
    ev: &JobEvent,
    acceptance: Option<Vec<String>>,
    finalize: impl FnOnce(&mut TaskRecord),
) -> Option<TaskRecord> {
    let joined = owner(data, ev.id)
        .or_else(|| {
            (!ev.parent.is_empty())
                .then(|| owner(data, ev.parent))
                .flatten()
        })
        .or_else(|| {
            (!ev.parent.is_empty() && load(data, ev.parent).is_some())
                .then(|| ev.parent.to_string())
        })
        .or_else(|| {
            if ev.parent.is_empty() {
                return None;
            }
            let rows = ledger::query(
                data,
                &ledger::JobQuery {
                    id: None,
                    limit: usize::MAX,
                },
            );
            let origin = ledger::root(&rows, ev.parent)?;
            if origin.id == ev.id {
                return None;
            }
            let record = on_job(
                data,
                &JobEvent {
                    id: &origin.id,
                    from: &origin.from,
                    runner: &origin.runner,
                    phase: &origin.phase,
                    text: &origin.task,
                    result: &origin.result,
                    kind: if origin.kind.is_empty() {
                        ev.kind
                    } else {
                        &origin.kind
                    },
                    scope: &origin.scope,
                    submission_id: &origin.submission_id,
                    ts: origin.created_ms,
                    ..Default::default()
                },
            )?;
            link(data, ev.parent, &record.id);
            Some(record.id)
        });
    if joined.is_none() && ev.kind.is_empty() {
        return None;
    }
    let id = joined.unwrap_or_else(|| ev.id.to_string());
    let existing = load(data, &id);
    let mut parent_task = String::new();
    if existing.is_none() {
        for declaration in ev
            .text
            .lines()
            .filter_map(|line| line.trim().strip_prefix("关联原任务").map(str::trim))
        {
            let parent = declaration
                .trim_start_matches([':', '：'])
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(['`', '<', '>']);
            if !parent_task.is_empty() || parent == id || load(data, parent).is_none() {
                crate::log_err(data, "关联原任务声明无效：须唯一指向已存在的其他任务");
                return None;
            }
            parent_task = parent.to_string();
        }
    }
    let goal = ev.goal.unwrap_or(ev.text);
    let mut rec = existing.unwrap_or_else(|| TaskRecord {
        id: id.clone(),
        parent_task,
        title: crate::clip_head(crate::first_line(goal), 200),
        goal: goal.to_string(),
        original_request: ev.text.to_string(),
        acceptance: acceptance.unwrap_or_default(),
        dispatch_id: ev.dispatch_id.to_string(),
        dispatch_spec: ev.create_spec.cloned(),
        source: TaskSource {
            kind: source_of(ev),
            from: ev.from.to_string(),
            submission_id: ev.submission_id.to_string(),
        },
        scope: ev.scope.to_string(),
        created_ms: ev.ts,
        ..TaskRecord::default()
    });
    if !rec.dispatch_id.is_empty() && matches!(ev.phase, "done" | "accepted") {
        if rec.dispatch_id != ev.dispatch_id
            || (rec.has_current_delivery() && rec.delivery_job == ev.id)
        {
            return Some(rec);
        }
    }
    auto_register_external_links(&mut rec, ev);
    if !rec.jobs.iter().any(|j| j == ev.id) {
        rec.jobs.push(ev.id.to_string());
        link(data, ev.id, &id);
    }
    for job in rec.jobs.clone() {
        for event in read_tool_events(data, &job) {
            if rec.dispatch_id.is_empty() || job == ev.id && ev.dispatch_id == rec.dispatch_id {
                rec.observe_artifact_write(&event);
            }
            let summary = event_summary(&event);
            if !rec.events.iter().any(|step| {
                step.job_id == event.job_id
                    && step.title == event_title(&event)
                    && step.summary == summary
                    && step.started_ms == event.ts
            }) {
                let n = rec.events.last().map_or(1, |step| step.n.saturating_add(1));
                rec.events.push(TaskStep {
                    n,
                    title: event_title(&event),
                    status: match tool_event_result_kind(&event.result) {
                        Some(ToolEventResultKind::Success) => StepStatus::Done,
                        Some(ToolEventResultKind::Failed) => StepStatus::Failed,
                        _ => StepStatus::Pending,
                    },
                    agent: ev.runner.to_string(),
                    started_ms: event.ts,
                    ended_ms: event.ts,
                    summary,
                    job_id: event.job_id.clone(),
                    ..Default::default()
                });
                append_step_note(
                    &mut rec,
                    &format!("{} · {}", event_title(&event), event.result),
                );
            }
        }
        rec.events
            .sort_by_key(|step| (step.started_ms, step.job_id.clone(), step.n));
        if let Some(last_finished) = rec.events.iter().rposition(|step| {
            matches!(
                step.status,
                StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
            )
        }) {
            let settle_ts = rec.events[last_finished].started_ms.max(ev.ts);
            settle_running_events(&mut rec.events[..last_finished], settle_ts);
        }
        for (index, step) in rec.events.iter_mut().enumerate() {
            step.n = index as u32 + 1;
        }
    }
    // 确认属于执行任务；回传评审不能覆盖它的等待或已收取状态。
    let confirmation_review = (ev.review || ev.kind == "review") && rec.confirmation.is_some();
    if !ev.review
        && ev.kind != "review"
        && ev.parent.is_empty()
        && matches!(ev.phase, "queued" | "inflight")
    {
        // 步骤全完成的续跑是收尾/复核，不是重做；此时清掉验收结论会让
        // 「先 verify 再续跑结案」永远走不通——卡片停在 paused，结论也没了。
        let redoing = rec.steps.iter().any(|step| step.status != StepStatus::Done);
        if (redoing || rec.steps.is_empty()) && !keep_verification_repair_context(&rec) {
            rec.acceptance_result.clear();
            reset_verification_repair(&mut rec);
        }
    }
    let pause_receipt = rec.status == TaskStatus::Paused
        && (rec.pause_req || (ev.phase == "error" && ev.result == rumi_core::protocol::STOPPED));
    let late_failure = rec.status == TaskStatus::Done
        && matches!(ev.phase, "error" | "failed")
        && completion_error(&rec).is_none();
    if ev.phase == "inflight"
        && !ev.review
        && ev.kind != "review"
        && super::is_dependency_wait_note(&rec.result, &rec.depends_on)
    {
        rec.result.clear();
    }
    // 折写要并上一轮的「已做」，先留一份覆盖前的正文。
    let previous_result = rec.result.clone();
    // 完成校验必须看到本次终态携带的提交回执，不能先落 paused 再被投影锁住。
    if !ev.result.is_empty() && !confirmation_review && !pause_receipt && !late_failure {
        rec.result = ev.result.to_string();
        apply_commit_receipt_from_result(&mut rec, ev.result);
    }
    if ev.phase == "not_executed" {
        reset_verification_repair(&mut rec);
        rec.acceptance_result.clear();
        rec.acceptance_stale = false;
    }
    let mut auto_verified = 0;
    if matches!(ev.phase, "done" | "accepted") && !confirmation_review && !pause_receipt {
        if !ev.review && ev.kind != "review" {
            if !rec.dispatch_id.is_empty() && rec.delivery_job != ev.id {
                rec.acceptance_result.clear();
                rec.acceptance_stale = false;
                rec.delivery_dispatch_id.clear();
            }
            if rec.dispatch_id.is_empty() || !ev.result.trim().is_empty() {
                if rec.delivery_job != ev.id || !ev.result.is_empty() {
                    rec.delivery_result = ev.result.to_string();
                }
                rec.delivery_job = ev.id.to_string();
                rec.delivery_dispatch_id = ev.dispatch_id.to_string();
            }
            // 补验轮里卡还挂在 paused/blocked（旧回执待补验），但新执行已经在跑：
            // 这一轮的终态回执同样要自动核对，否则补验永远等不到 Hub 核对。
            if ev.phase == "done"
                && matches!(ev.kind, "task" | "managed_task")
                && matches!(rec.status, TaskStatus::Running | TaskStatus::Paused)
            {
                if let Some(results) = literal_delivery_results(&rec, ev) {
                    auto_verified = results.len();
                    rec.acceptance_result = results;
                }
                // 补验轮也照跑自动核对：一旦退回补验就永久停掉 Hub 核对，卡只能等
                // 人工逐条 verify，这是「任务永远关不掉」的主因。
                let mut results = std::mem::take(&mut rec.acceptance_result);
                auto_verified += fill_delivery_checks(&rec, &mut results).len();
                fill_readonly_checks(data, &rec, &mut results);
                rec.acceptance_result = results;
            }
        }
        rec.pending.clear();
    }
    if let Some(status) =
        TaskStatus::from_phase(ev.phase, ev.result).filter(|_| !confirmation_review)
    {
        rec.status = match status {
            _ if pause_receipt => TaskStatus::Paused,
            TaskStatus::Paused if ev.phase == "cleared" && rec.status == TaskStatus::Cancelled => {
                TaskStatus::Cancelled
            }
            TaskStatus::Paused | TaskStatus::Cancelled | TaskStatus::Failed
                if rec.status == TaskStatus::Done && completion_error(&rec).is_none() =>
            {
                TaskStatus::Done
            }
            TaskStatus::Done if !rec.pending.is_empty() => TaskStatus::Queued,
            TaskStatus::Done if completion_error(&rec).is_some() => match completion_error(&rec) {
                Some(reason)
                    if keep_verification_repair_context(&rec)
                        || (!rec.dispatch_id.is_empty() && !rec.has_current_delivery())
                        || (rec.acceptance_outdated() && !rec.acceptance.is_empty())
                        || acceptance_error(&rec.acceptance, &rec.completion_evidence())
                            .is_some() =>
                {
                    if rec.verification_repair_job == ev.id {
                        rec.status
                    } else {
                        mark_verification_return(&mut rec, ev.id);
                        seed_acceptance_draft(&mut rec);
                        if rec.awaiting_receipt_review() {
                            let note = verification_repair_note(&rec, reason);
                            rec.result = ledger::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify", None, ev.id, &note);
                            TaskStatus::Paused
                        } else if rec.verification_repair_failures < VERIFY_ESCALATE_THRESHOLD {
                            rec.needs_orchestrator = false;
                            let note = verification_repair_note(&rec, reason);
                            rec.result = ledger::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify", None, ev.id, &note);
                            TaskStatus::Paused
                        } else {
                            rec.needs_orchestrator = true;
                            let note = verification_escalation_note(&rec, reason);
                            rec.result = ledger::task_fold::with_note(&rec.result, &note);
                            append_log(data, &rec.id, "verify_escalated", None, ev.id, &note);
                            TaskStatus::Paused
                        }
                    }
                }
                Some(reason) => {
                    append_log(
                        data,
                        &rec.id,
                        "verify",
                        None,
                        ev.id,
                        &format!("完成被退回暂停：{reason}（执行编号：{}）", ev.id),
                    );
                    TaskStatus::Paused
                }
                None => TaskStatus::Done,
            },
            other => other,
        };
        let blocking = ev.phase == "blocked";
        if rec.confirmation.as_ref().is_some_and(|confirmation| {
            (blocking && confirmation.question.id != ev.id)
                || (!blocking && confirmation.answer.is_none())
        }) {
            archive_confirmation(&mut rec);
            rec.confirmation = None;
        }
    }
    if !confirmation_review {
        rec.runner = ev.runner.to_string();
        rec.execution_device = ev.execution_device.to_string();
    }
    if ev.phase == "cleared" {
        rec.pending.clear();
    }
    if !confirmation_review {
        let status = written_status(ev.phase, ev.result, &rec);
        if let Some(status) = TaskStatus::from_phase(&status, ev.result) {
            rec.status = status;
        }
    }
    update_step_checks(&mut rec, ev.ts);
    settle_unended_steps(&mut rec, ev.ts);
    if rec.status == TaskStatus::Done && rec.kind == TaskKind::Simple && !ev.review {
        rec.cursor = 0;
    }
    if !confirmation_review
        && matches!(
            ev.phase,
            "done" | "accepted" | "error" | "failed" | "paused" | "cleared" | "not_executed"
        )
    {
        ledger::task_fold::fold(&mut rec, &previous_result);
    }
    finalize(&mut rec);
    rec.updated_ms = ev.ts;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
        return None;
    }
    if auto_verified > 0 {
        append_log(
            data,
            &rec.id,
            "verify",
            None,
            ev.id,
            &format!(
                "Hub 核对原始回执 {auto_verified} 项；任务状态 {}",
                rec.status.as_str()
            ),
        );
    }
    let note = if ev.phase == "paused" {
        if ev.result.trim().is_empty() {
            rec.result.as_str()
        } else {
            ev.result
        }
    } else {
        ""
    };
    let phase = if !confirmation_review && (matches!(ev.phase, "done" | "accepted") || late_failure)
    {
        rec.status.as_str()
    } else {
        ev.phase
    };
    append_log(data, &id, &format!("phase:{phase}"), None, ev.id, note);
    Some(rec)
}

/// 兼容执行端计划上报：items 为 None 时只写内容。
pub fn on_plan_update(
    data: &Path,
    job_id: &str,
    agent: &str,
    items: Option<&[Todo]>,
    meta: Option<&rumi_core::protocol::PlanMeta>,
) -> Option<TaskRecord> {
    if let Err(error) = validate_plan_results(data, job_id, items, meta) {
        crate::log_err(data, &format!("任务核对更新失败：{error}"));
        return None;
    }
    let id = owner(data, job_id)?;
    let mut rec = load(data, &id)?;
    let now = rumi_core::protocol::now_ms();
    if let Some(meta) = meta {
        if !meta.goal.trim().is_empty() {
            rec.title = crate::clip_head(meta.goal.trim().lines().next().unwrap_or_default(), 200);
            if rec.requirement_updates.is_empty() {
                rec.goal = meta.goal.trim().to_string();
            }
        }
        if !meta.scope.trim().is_empty() {
            rec.scope_note = meta.scope.trim().to_string();
        }
        if !meta.no_go.is_empty() {
            rec.no_go = meta.no_go.clone();
        }
        if !meta.acceptance.is_empty() {
            if rec.requirement_updates.is_empty() {
                rec.acceptance = meta.acceptance.clone();
            } else {
                for check in &meta.acceptance {
                    if !rec.acceptance.contains(check) {
                        rec.acceptance.push(check.clone());
                    }
                }
            }
        }
        append_log(
            data,
            &id,
            "meta",
            None,
            job_id,
            &format!("验收 {} 项", rec.acceptance.len()),
        );
        rec.acceptance_result.retain(|result| {
            rec.acceptance
                .iter()
                .any(|check| check.trim() == result.text.trim())
        });
    }
    let mut kept = Vec::new();
    if let Some(items) = items {
        rec.acceptance_result.retain(|result| {
            result.step == 0
                || !items
                    .iter()
                    .enumerate()
                    .any(|(i, item)| item.redo && item.n.unwrap_or(i as u32 + 1) == result.step)
        });
        let (mut steps, cursor, k) = steps_from_plan(&rec.steps, items, job_id, agent, now);
        if let Some(step) = rec
            .confirmation
            .as_ref()
            .and_then(|c| rec.steps.iter().find(|s| s.n == c.step))
            .filter(|s| !steps.iter().any(|next| next.n == s.n))
        {
            steps.push(step.clone());
            steps.sort_by_key(|s| s.n);
        }
        if let Some(last) = steps.last_mut() {
            if !last.title.starts_with("核对：") {
                last.title = format!("核对：{}", last.title);
            }
        }
        let changes: Vec<_> = steps
            .iter()
            .filter(|next| {
                !rec.steps
                    .iter()
                    .any(|old| old.n == next.n && old.title == next.title)
            })
            .map(|step| format!("第{}步：{}", step.n, step.title))
            .chain(
                rec.steps
                    .iter()
                    .filter(|old| !steps.iter().any(|next| next.n == old.n))
                    .map(|step| format!("删除第{}步：{}", step.n, step.title)),
            )
            .collect();
        let change = (!rec.steps.is_empty() && !changes.is_empty()).then(|| {
            format!(
                "计划变更：{:+} 步，原因：{}",
                steps.len() as i64 - rec.steps.len() as i64,
                changes.join("；")
            )
        });
        kept = k;
        rec.steps = steps;
        rec.cursor = cursor;
        if let Some(change) = change {
            append_step_note(&mut rec, &change);
            append_log(data, &id, "plan_change", None, job_id, &change);
        }
        if !rec.steps.is_empty() {
            rec.kind = TaskKind::Planned;
        }
    }
    update_step_checks(&mut rec, now);
    settle_unended_steps(&mut rec, now);
    rec.updated_ms = now;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务计划保存失败：{error}"));
        return None;
    }
    if items.is_some() {
        let done = rec
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Done)
            .count();
        append_log(
            data,
            &id,
            "plan",
            (rec.cursor > 0).then_some(rec.cursor),
            job_id,
            &format!("{done}/{}", rec.steps.len()),
        );
    }
    if !kept.is_empty() {
        let list: Vec<String> = kept.iter().map(u32::to_string).collect();
        append_log(
            data,
            &id,
            "keep_done",
            None,
            job_id,
            &format!(
                "新计划把已完成的第 {} 步标成未完成或漏掉，保留完成（要重做请标 redo）",
                list.join("、")
            ),
        );
    }
    Some(rec)
}

pub const ORPHAN_NOTE: &str = "hub 重启后已暂停，可续跑";
/// 客户端/执行者断线时任务落 paused 的说明。
pub const DISCONNECT_NOTE: &str = "客户端断线，已暂停，可续跑";
/// 执行端进程已不在（重启/断线/租约超时）时任务落 paused 的说明。
pub const EXECUTION_LOST_NOTE: &str = "执行端重启/断线，进程已不在";

/// hub 内存里已没有的排队/执行任务（hub 重启或失联）显示为 paused，可续跑，不再算失败。
/// 返回是否改了。
pub fn pause_orphan(task: &mut rumi_core::protocol::Task, alive: bool) -> bool {
    if alive || !ledger::is_unfinished_task_phase(&task.status) {
        return false;
    }
    task.status = "paused".into();
    task.result = ORPHAN_NOTE.into();
    true
}

/// 把运行中的记录落成 paused（有记录才写），并记录给定原因。
pub fn mark_paused_with_reason(data: &Path, id: &str, reason: &str) -> bool {
    if let Some(mut rec) = load(data, id) {
        if matches!(rec.status, TaskStatus::Queued | TaskStatus::Running) {
            rec.status = TaskStatus::Paused;
            rec.result = ledger::task_fold::with_note(&rec.result, reason);
            if save(data, &rec).is_ok() {
                append_log(data, id, "paused", None, "", reason);
                return true;
            }
        }
    }
    false
}
