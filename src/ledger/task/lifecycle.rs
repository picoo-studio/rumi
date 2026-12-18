//! Apply execution and plan events to a task.
//!
//! 卡 = 目标 + TODO。账本层执行终态（done）不直接结案：卡片停在 doing，
//! 由 Hub 在 TODO 全了结（或回执声明无事可做）时直接结案，无独立收尾裁判。

use super::*;
use crate::ledger;

pub(super) fn append_step_note(rec: &mut TaskRecord, note: &str) -> Option<u32> {
    let n = active_step_n(rec);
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

fn settle_step_endings(steps: &mut [TaskStep], task_terminal: bool, ts: u64) {
    for step in steps {
        if step.ended_ms == 0
            && (task_terminal
                || matches!(
                    step.status,
                    StepStatus::Done
                        | StepStatus::Failed
                        | StepStatus::Skipped
                        | StepStatus::NoChange
                ))
        {
            step.ended_ms = ts;
        }
    }
}

fn settle_unended_steps(rec: &mut TaskRecord, ts: u64) {
    let task_terminal = rec.status.is_execution_terminal();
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
        _ => SourceKind::Chat,
    }
}

/// 写侧投影归一：三态下只保住已结案结论与待派队列，其余直接用 from_phase 的映射。
fn written_status(phase: &str, _result: &str, rec: &TaskRecord) -> String {
    if rec.status == TaskStatus::Done && !ledger::is_unfinished_task_phase(phase) {
        return "done".into();
    }
    if !rec.pending.is_empty()
        && matches!(phase, "" | "cleared" | "blocked" | "planned" | "done" | "accepted")
    {
        return "todo".into();
    }
    rec.status.as_str().to_string()
}

/// TODO 是否全部了结（done/skipped/无需改动）；零步骤视为平凡全勾。直接收尾的前置之一。
pub fn todos_all_checked(rec: &TaskRecord) -> bool {
    !rec.steps.iter().any(|step| {
        !matches!(
            step.status,
            StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
        )
    })
}

/// 交付回执是否结构化声明本轮无事可做（RUMI_SELFCHECK.no_change）。
/// 不要求依据充分——收尾只做实质完成判断（不做证据审计），
/// 所以这里只看声明是否存在，让收尾能被触发而不是静默停在 doing。
pub fn delivery_declares_no_change(rec: &TaskRecord) -> bool {
    rec.self_check
        .as_ref()
        .is_some_and(|check| check.no_change.is_some())
}

/// 直接收尾触发前置：TODO 全了结，或回执结构化声明本轮无事可做。
/// 不再以「TODO 全勾」为唯一硬前置——执行器声明无事可做时也要能收尾，
/// 否则「声明无新改动 → TODO 未清 → 不收尾 → 静默停 doing」的断链会重现。
pub fn finalize_ready(rec: &TaskRecord) -> bool {
    todos_all_checked(rec) || delivery_declares_no_change(rec)
}

/// 建或更新 job 所属的任务。kind 为空的普通对话不建记录（进行中的由 task_list 现场列出）。
pub fn on_job(data: &Path, ev: &JobEvent) -> Option<TaskRecord> {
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
    auto_register_external_links(&mut rec, ev);
    if !rec.jobs.iter().any(|j| j == ev.id) {
        rec.jobs.push(ev.id.to_string());
        link(data, ev.id, &id);
    }
    for job in rec.jobs.clone() {
        for event in read_tool_events(data, &job) {
            rec.observe_artifact_write(&event);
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
                StepStatus::Done | StepStatus::Failed | StepStatus::Skipped | StepStatus::NoChange
            )
        }) {
            let settle_ts = rec.events[last_finished].started_ms.max(ev.ts);
            settle_running_events(&mut rec.events[..last_finished], settle_ts);
        }
        for (index, step) in rec.events.iter_mut().enumerate() {
            step.n = index as u32 + 1;
        }
    }
    // 收尾失败计数只由显式 start/resume/改派清零（见 control::record / apply_reassign），
    // 续派补差不清零，否则「连续第 4 次强制收尾」永远数不到。
    if ev.phase == "inflight" && super::is_dependency_wait_note(&rec.result, &rec.depends_on) {
        rec.result.clear();
    }
    // 折写要并上一轮的「已做」，先留一份覆盖前的正文。
    let previous_result = rec.result.clone();
    let late_failure = rec.status == TaskStatus::Done && matches!(ev.phase, "error" | "failed");
    if !ev.result.is_empty() && !late_failure {
        rec.result = ev.result.to_string();
        apply_commit_receipt_from_result(&mut rec, ev.result);
        apply_self_check_from_result(&mut rec, ev.result);
        // 收工 TODO 写回：回执 todos 字段更新已有步骤（命令式执行器的写回通道）。
        let receipt_todos = rec
            .self_check
            .as_ref()
            .map(|check| check.todos.clone())
            .unwrap_or_default();
        if !receipt_todos.is_empty()
            && apply_receipt_todos(&mut rec.steps, &receipt_todos, &ev.id, &ev.runner, ev.ts)
        {
            rec.cursor = rec
                .steps
                .iter()
                .find(|step| {
                    !matches!(
                        step.status,
                        StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
                    )
                })
                .map_or(0, |step| step.n);
        }
    }
    if matches!(ev.phase, "done" | "accepted") {
        if rec.dispatch_id.is_empty() || !ev.result.trim().is_empty() {
            if rec.delivery_job != ev.id || !ev.result.is_empty() {
                rec.delivery_result = ev.result.to_string();
            }
            rec.delivery_job = ev.id.to_string();
        }
        rec.pending.clear();
    }
    if let Some(status) = TaskStatus::from_phase(ev.phase, ev.result) {
        rec.status = match status {
            // 账本层执行终态 done 不直接结案：停在 doing，由 Hub 直接收尾。
            // 已结案卡不被重复终态事件重开。
            TaskStatus::Done if rec.status != TaskStatus::Done => TaskStatus::Doing,
            TaskStatus::Done if !rec.pending.is_empty() => TaskStatus::Todo,
            other => other,
        };
    }
    rec.runner = ev.runner.to_string();
    rec.execution_device = ev.execution_device.to_string();
    if ev.phase == "cleared" {
        rec.pending.clear();
    }
    let status = written_status(ev.phase, ev.result, &rec);
    if let Some(status) = TaskStatus::from_phase(&status, ev.result) {
        rec.status = status;
    }
    settle_unended_steps(&mut rec, ev.ts);
    if rec.status == TaskStatus::Done && rec.kind == TaskKind::Simple {
        rec.cursor = 0;
    }
    if matches!(
        ev.phase,
        "done" | "accepted" | "error" | "failed" | "paused" | "cleared" | "not_executed"
    ) {
        ledger::task_fold::fold(&mut rec, &previous_result);
    }
    rec.updated_ms = ev.ts;
    if let Err(error) = save(data, &rec) {
        crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
        return None;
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
    let phase = if matches!(ev.phase, "done" | "accepted") || late_failure {
        rec.status.as_str()
    } else {
        ev.phase
    };
    append_log(data, &id, &format!("phase:{phase}"), None, ev.id, note);
    Some(rec)
}

/// 兼容执行端计划上报：items 为 None 时只写内容。TODO 由执行器自列自勾。
pub fn on_plan_update(
    data: &Path,
    job_id: &str,
    agent: &str,
    items: Option<&[Todo]>,
    meta: Option<&rumi_core::protocol::PlanMeta>,
) -> Option<TaskRecord> {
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
        append_log(data, &id, "meta", None, job_id, "目标/范围更新");
    }
    let mut kept = Vec::new();
    if let Some(items) = items {
        let (steps, cursor, k) = steps_from_plan(&rec.steps, items, job_id, agent, now);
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

pub const ORPHAN_NOTE: &str = "hub 重启后停在 doing，可重派或人工处理";
/// 客户端/执行者断线时任务停在 doing 的说明（崩溃不引入新状态）。
pub const DISCONNECT_NOTE: &str = "客户端断线，停在 doing，可重派";
/// 执行端进程已不在（重启/断线/租约超时）时任务停在 doing 的说明。
pub const EXECUTION_LOST_NOTE: &str = "执行端重启/断线，进程已不在，停在 doing";

/// hub 内存里已没有的排队/执行任务（hub 重启或失联）停在 doing，可重派，不再算失败。
/// 入参是三态线协议状态（todo/doing/done）；返回是否改了。
pub fn pause_orphan(task: &mut rumi_core::protocol::Task, alive: bool) -> bool {
    if alive || !matches!(task.status.as_str(), "todo" | "doing") {
        return false;
    }
    task.status = "doing".into();
    task.result = ORPHAN_NOTE.into();
    true
}

/// 把运行中的记录停在 doing（崩溃失联，有记录才写），并记录给定原因。
/// 原因追加一行，不折掉已有结果正文（交付摘要要留着能翻）。
pub fn mark_paused_with_reason(data: &Path, id: &str, reason: &str) -> bool {
    if let Some(mut rec) = load(data, id) {
        if rec.status == TaskStatus::Doing {
            if rec.result.contains(reason) {
                return false;
            }
            if rec.result.trim().is_empty() {
                rec.result = reason.to_string();
            } else {
                rec.result.push('\n');
                rec.result.push_str(reason);
            }
            if save(data, &rec).is_ok() {
                append_log(data, id, "lost", None, "", reason);
                return true;
            }
        }
    }
    false
}
