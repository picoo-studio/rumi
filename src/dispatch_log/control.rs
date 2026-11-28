//! 任务控制（P3）：暂停 / 停止 / 启动 / 续跑的状态判定与续跑 prompt。
//!
//! - pause：取消当前 job，任务记 paused，cursor 不变，可续跑。
//! - stop：任务记 cancelled，不自动续跑，可显式 start 重启。
//! - start：planned / 未派发的 queued / paused / blocked / cancelled 启动；保留进度。
//! - resume：从 cursor（第一个未完成步骤）接着跑，不重做已完成步骤。
//! - delete：planned 可直接删除；其他仅限已结束、已暂停或阻塞且没有存活 job 的任务。
//!
//! hub 只负责派发和取消；这里是纯判定 + 记录落盘，便于单测。

use std::path::Path;

use super::task::{self, StepStatus, TaskRecord, TaskStatus};
use rumi_core::protocol::TaskAction;

pub const SYSTEM_FULFILL_PREFIX: &str = "system-fulfill:";

/// 未回答且未撤回的确认才算待决；视图、门闩与完成校验共用。
pub fn pending_confirmation(rec: &TaskRecord) -> Option<&rumi_core::protocol::TaskConfirmation> {
    rec.confirmation
        .as_ref()
        .filter(|confirmation| confirmation.answer.is_none() && !confirmation.withdrawn)
}

/// 合并旧链与记录；只有未答确认能显示 blocked，终态不能遗留 running。
pub fn effective(status: &str, result: &str, rec: Option<&TaskRecord>) -> String {
    if let Some(rec) = rec {
        let completed = task::completion_error(rec).is_none();
        let verified = completed
            && (rec.status == TaskStatus::Done
                || rec.acceptance.iter().any(|check| !check.trim().is_empty()));
        if (status == "cleared" || (status == "error" && result == rumi_core::protocol::STOPPED))
            && verified
        {
            return "done".into();
        }
        if rec.status == TaskStatus::Cancelled {
            return "cancelled".into();
        }
        if rec.status == TaskStatus::Paused {
            return "paused".into();
        }
        if pending_confirmation(rec).is_some() {
            return "blocked".into();
        }
        if matches!(status, "cleared" | "blocked")
            || (matches!(status, "done" | "accepted") && !completed)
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
            TaskStatus::Blocked if status.is_empty() => {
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
                if !rec.pending.is_empty() || matches!(status, "" | "blocked" | "planned") =>
            {
                return "queued".into();
            }
            TaskStatus::Done if matches!(status, "" | "blocked" | "planned") => {
                return "done".into();
            }
            TaskStatus::Cancelled => return "cancelled".into(),
            TaskStatus::Planned if status.is_empty() => return "planned".into(),
            _ => {}
        }
    }
    match (status, result) {
        ("error", rumi_core::protocol::STOPPED) => "cancelled".into(),
        ("cleared" | "blocked" | "continue" | "handoff", _) => "paused".into(),
        _ => status.to_string(),
    }
}

/// 返回 true 表示同一提交已接收；纯校验供 Hub 和原子保存入口共用。
pub fn same_requester_identity(expected: &str, actual: &str) -> bool {
    let expected = expected.trim();
    let actual = actual.trim();
    if expected.is_empty() || actual.is_empty() {
        return false;
    }
    if expected == actual {
        return true;
    }
    if rumi_core::protocol::is_rumi(expected) && rumi_core::protocol::is_rumi(actual) {
        return true;
    }
    match (
        rumi_core::protocol::device_agent_parts(expected),
        rumi_core::protocol::device_agent_parts(actual),
    ) {
        (Some((owner, device, agent)), Some((other_owner, other_device, other_agent))) => {
            owner.eq_ignore_ascii_case(&other_owner)
                && device
                    .split('.')
                    .next()
                    .unwrap_or(&device)
                    .eq_ignore_ascii_case(other_device.split('.').next().unwrap_or(&other_device))
                && (agent == other_agent
                    || rumi_core::protocol::is_rumi(&agent)
                        && rumi_core::protocol::is_rumi(&other_agent))
        }
        _ => false,
    }
}

pub fn check_answer(
    rec: &TaskRecord,
    who: &str,
    answer: &rumi_core::protocol::TaskAnswer,
) -> Result<bool, rumi_core::protocol::TaskAnswerError> {
    use rumi_core::protocol::{TaskAnswerError, TaskAnswerRejection};
    if rec.id != answer.task_id || !same_requester_identity(&rec.source.from, who) {
        return Err("只能由原任务提出人回答".into());
    }
    if rec.deleted || rec.status == TaskStatus::Cancelled {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Processed,
            message: "该问题已处理，任务已删除或停止".into(),
        });
    }

    let confirmation = open_confirmation(rec, answer)?;
    if confirmation.withdrawn {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Processed,
            message: "该回复已撤回，旧链接已失效".into(),
        });
    }
    if let Some(previous) = &confirmation.answer {
        return if previous == answer {
            Ok(true)
        } else {
            Err(TaskAnswerError {
                kind: TaskAnswerRejection::Processed,
                message: "该问题已处理，本次问题已经提交，不能重复回答".into(),
            })
        };
    }
    if rec.status != TaskStatus::Blocked {
        return Err("任务不处于待决状态".into());
    }
    validate_answer_payload(confirmation, answer)?;
    Ok(false)
}

fn reconcile_blocked_pending(rec: &mut TaskRecord, rows: &[super::JobRecord]) -> Option<String> {
    if rec.pending.is_empty() || pending_confirmation(rec).is_none() {
        return None;
    }
    let mut blocker = None;
    rec.pending.retain(|pending| {
        let Some(row) = rows.iter().find(|row| row.id == pending.parent) else {
            return false;
        };
        let alive = super::is_live_phase(&row.phase)
            && !matches!(
                row.result.as_str(),
                rumi_core::protocol::STOPPED | "断线取消"
            );
        if alive && blocker.is_none() {
            blocker = Some(row.id.clone());
        }
        alive
    });
    blocker
}

fn open_confirmation<'a>(
    rec: &'a TaskRecord,
    answer: &rumi_core::protocol::TaskAnswer,
) -> Result<&'a rumi_core::protocol::TaskConfirmation, rumi_core::protocol::TaskAnswerError> {
    use rumi_core::protocol::{TaskAnswerError, TaskAnswerRejection};
    let confirmation = rec.confirmation.as_ref().ok_or_else(|| TaskAnswerError {
        kind: TaskAnswerRejection::Processed,
        message: "该问题已处理，任务没有待决问题".into(),
    })?;
    if confirmation.question.id != answer.question_id
        || confirmation.question.version != answer.version
    {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Updated,
            message: "问题已更新，旧链接已过期，请刷新任务".into(),
        });
    }
    Ok(confirmation)
}

fn validate_answer_payload(
    confirmation: &rumi_core::protocol::TaskConfirmation,
    answer: &rumi_core::protocol::TaskAnswer,
) -> Result<(), rumi_core::protocol::TaskAnswerError> {
    if answer.submission_id.trim().is_empty() || answer.submission_id.len() > 128 {
        return Err("提交ID不能为空或过长".into());
    }
    if answer.text.len() > 16_000
        || (!answer.text.trim().is_empty() && !confirmation.question.allow_input)
        || answer.choice.as_ref().is_some_and(|id| {
            !confirmation
                .question
                .options
                .iter()
                .any(|option| &option.id == id)
        })
        || (answer.choice.is_none() && answer.text.trim().is_empty())
    {
        return Err("回答须选择有效选项或填写允许的文本（最多16000字节）".into());
    }
    Ok(())
}

/// 回答与续接待办一起原子保存；重试只有完全相同的提交可复用回执。
pub fn answer(
    data: &Path,
    who: &str,
    answer: &rumi_core::protocol::TaskAnswer,
    continuation: task::PendingContinuation,
) -> Result<bool, rumi_core::protocol::TaskAnswerError> {
    use rumi_core::protocol::{TaskAnswerError, TaskAnswerRejection};
    let mut rec = task::load(data, &answer.task_id).ok_or("任务不存在")?;
    if check_answer(&rec, who, answer)? {
        return Ok(false);
    }
    let rows = super::query(
        data,
        &super::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    if let Some(job_id) = reconcile_blocked_pending(&mut rec, &rows) {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Rejected,
            message: format!("原任务仍在执行或排队，不能回答（job_id={job_id}）"),
        });
    }
    rec.confirmation.as_mut().unwrap().answer = Some(answer.clone());
    rec.pending.push(continuation);
    task::archive_confirmation(&mut rec);
    rec.status = TaskStatus::Queued;
    rec.updated_ms = rumi_core::protocol::now_ms();
    task::save(data, &rec).map_err(|error| {
        let message = format!("确认回答保存失败：{error}");
        crate::log_err(data, &message);
        message
    })?;
    task::append_log(
        data,
        &rec.id,
        "confirmation:answer",
        None,
        "",
        &answer.submission_id,
    );
    Ok(true)
}

/// 系统兑现待决确认：不走聊天回答权限校验，但必须匹配未撤回的问题与版本，并记录兑现证据。
pub fn fulfill_confirmation(
    data: &Path,
    answer: &rumi_core::protocol::TaskAnswer,
    fulfilling_task_id: &str,
    evidence: &str,
) -> Result<bool, rumi_core::protocol::TaskAnswerError> {
    use rumi_core::protocol::{TaskAnswerError, TaskAnswerRejection};
    if fulfilling_task_id.trim().is_empty() {
        return Err("兑现来源任务不能为空".into());
    }
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Err("兑现证据不能为空".into());
    }
    if !answer.submission_id.starts_with(SYSTEM_FULFILL_PREFIX) {
        return Err("系统兑现 submission_id 前缀非法".into());
    }
    let mut rec = task::load(data, &answer.task_id).ok_or("任务不存在")?;
    if rec.deleted || rec.status == TaskStatus::Cancelled {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Processed,
            message: "该问题已处理，任务已删除或停止".into(),
        });
    }
    let confirmation = open_confirmation(&rec, answer)?;
    if confirmation.withdrawn {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Processed,
            message: "该回复已撤回，旧链接已失效".into(),
        });
    }
    if let Some(previous) = &confirmation.answer {
        return if previous == answer {
            Ok(false)
        } else {
            Err(TaskAnswerError {
                kind: TaskAnswerRejection::Processed,
                message: "该问题已处理，本次问题已经提交，不能重复回答".into(),
            })
        };
    }
    validate_answer_payload(confirmation, answer)?;
    let rows = super::query(
        data,
        &super::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    if let Some(job_id) = reconcile_blocked_pending(&mut rec, &rows) {
        return Err(TaskAnswerError {
            kind: TaskAnswerRejection::Rejected,
            message: format!("原任务仍在执行或排队，不能回答（job_id={job_id}）"),
        });
    }
    rec.confirmation.as_mut().unwrap().answer = Some(answer.clone());
    task::archive_confirmation(&mut rec);
    let rows = super::query(
        data,
        &super::JobQuery {
            id: None,
            limit: usize::MAX,
        },
    );
    settle_answered_confirmation(&mut rec, &rows)?;
    rec.updated_ms = rumi_core::protocol::now_ms();
    task::save(data, &rec).map_err(|error| {
        let message = format!("系统兑现保存失败：{error}");
        crate::log_err(data, &message);
        message
    })?;
    task::append_log(
        data,
        &rec.id,
        "confirmation:fulfill",
        None,
        fulfilling_task_id,
        &format!(
            "submission_id={}; evidence={evidence}",
            answer.submission_id
        ),
    );
    Ok(true)
}

/// 解除待决时复用原执行链的进度与验收；旧快照也由调度器通过此入口恢复。
pub(crate) fn settle_answered_confirmation(
    rec: &mut TaskRecord,
    rows: &[super::JobRecord],
) -> Result<bool, String> {
    if rec.deleted
        || !matches!(rec.status, TaskStatus::Blocked | TaskStatus::Planned)
        || !rec
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.answer.is_some() && !confirmation.withdrawn)
    {
        return Ok(false);
    }
    let last = rec
        .jobs
        .iter()
        .rev()
        .find_map(|id| {
            rows.iter()
                .find(|row| row.id == *id && row.kind != "review")
        })
        .ok_or("已答待决任务的执行链不完整")?;
    let steps_done = rec
        .steps
        .iter()
        .all(|step| matches!(step.status, StepStatus::Done | StepStatus::Skipped));
    if steps_done
        && matches!(last.phase.as_str(), "done" | "accepted")
        && task::completion_error(rec).is_none()
    {
        rec.status = TaskStatus::Done;
        rec.cursor = 0;
        rec.pending.clear();
    } else {
        rec.pending.clear();
        rec.status = TaskStatus::Paused;
        rec.result =
            "待决已解除，已停止自动续跑；如需继续请在工作台手动点击「继续」或「启动」。".into();
    }
    rec.updated_ms = rumi_core::protocol::now_ms();
    Ok(true)
}

/// 某状态下能不能做这个动作。`alive` = hub 内存里还有这条任务的 job。
pub fn check(action: TaskAction, status: &str, alive: bool) -> Result<(), &'static str> {
    let ended = matches!(status, "done" | "accepted" | "cancelled" | "cleared");
    match action {
        TaskAction::Stop => {
            if status == "cancelled" {
                Err("任务已停止")
            } else if matches!(status, "accepted" | "cleared") {
                Err("任务已结束")
            } else {
                Ok(())
            }
        }
        TaskAction::Pause => {
            if alive && matches!(status, "inflight" | "running" | "queued") {
                Ok(())
            } else {
                Err("只能暂停正在执行或排队的任务")
            }
        }
        TaskAction::Start => {
            if alive {
                Err("任务已经在执行或排队")
            } else if matches!(
                status,
                "planned" | "queued" | "paused" | "blocked" | "cancelled"
            ) {
                Ok(())
            } else {
                Err("只能启动待开始、已暂停、阻塞或已取消的任务")
            }
        }
        TaskAction::Delete => {
            if alive
                || !matches!(
                    status,
                    "done"
                        | "accepted"
                        | "error"
                        | "cancelled"
                        | "failed"
                        | "cleared"
                        | "paused"
                        | "blocked"
                        | "planned"
                )
            {
                Err("先暂停或结束任务再删除")
            } else {
                Ok(())
            }
        }
        TaskAction::Resume => {
            if status == "cancelled" {
                Err("任务已停止，请用 start 显式重启")
            } else if alive {
                Err("任务已经在执行或排队")
            } else if ended && !matches!(status, "done" | "accepted") {
                Err("任务已结束")
            } else if matches!(
                status,
                "paused"
                    | "blocked"
                    | "error"
                    | "failed"
                    | "done"
                    | "accepted"
                    | "inflight"
                    | "queued"
                    | "planned"
            ) {
                Ok(())
            } else {
                Err("只能继续未验收的已停止任务")
            }
        }
    }
}

/// 续跑 prompt。有步骤：已完成摘要 + 从第 N 步开始 + 来源引用；没有步骤：旧的「目标＋上次结果」。
pub fn resume_prompt(task_id: &str, goal: &str, last: &str, rec: Option<&TaskRecord>) -> String {
    let steps = rec.map(|r| r.steps.as_slice()).unwrap_or_default();
    if steps.is_empty() {
        let acceptance_done = rec
            .map(|r| matches!(r.status, TaskStatus::Done))
            .unwrap_or(false);
        return format!(
            "续跑任务 [{task_id}]。继续前先核对已有结果，避免重复。\n目标：{goal}\n\
步骤与进展：\n  ○ 1. plan：明确目标/范围/验收\n\
验收完成标志：{}\n\
上次结果：{last}{}",
            if acceptance_done {
                "已完成"
            } else {
                "未完成"
            },
            checkpoint_note(rec),
        );
    }
    let cursor = rec.map_or(0, |r| r.cursor);
    let next = steps.iter().find(|s| s.n == cursor).or_else(|| {
        steps
            .iter()
            .find(|s| !matches!(s.status, StepStatus::Done | StepStatus::Skipped))
    });
    let mut out = format!(
        "续跑任务 [{task_id}]。来源：`rumi task show {task_id}`，过程记录 log/task/{task_id}.log。\n目标：{goal}\n"
    );
    let done: Vec<_> = steps
        .iter()
        .filter(|s| matches!(s.status, StepStatus::Done | StepStatus::Skipped))
        .collect();
    if !done.is_empty() {
        out.push_str("已完成步骤（不要重做）：\n");
        for s in &done {
            let summary = if s.summary.is_empty() {
                "已完成"
            } else {
                s.summary.as_str()
            };
            out.push_str(&format!("  ✓ {}. {} — {}\n", s.n, s.title, summary));
        }
    }
    match next {
        Some(next) => {
            out.push_str(&format!("从第 {} 步开始：{}\n", next.n, next.title));
            let rest: Vec<_> = steps.iter().filter(|s| s.n > next.n).collect();
            if !rest.is_empty() {
                out.push_str("之后：\n");
                for s in rest {
                    out.push_str(&format!("  ○ {}. {}\n", s.n, s.title));
                }
            }
            out.push_str("先核对第 ");
            out.push_str(&next.n.to_string());
            out.push_str(" 步是否做到一半，再接着做；用 rumi_plan 更新进度。");
        }
        None => out.push_str("步骤都已完成，只做收尾核对与验收。"),
    }
    if !last.is_empty() {
        out.push_str(&format!("\n上次结果：{last}"));
    }
    out.push_str(&checkpoint_note(rec));
    out
}

fn checkpoint_note(rec: Option<&TaskRecord>) -> String {
    let Some(rec) = rec else {
        return String::new();
    };
    let mut out = String::new();
    if rec.checkpoint != Default::default() {
        out.push_str(&format!(
            "\n持久检查点（非验收）：{}",
            serde_json::to_string(&rec.checkpoint).expect("checkpoint serializes")
        ));
    }
    out
}
/// 步骤标记：✓ 完成 ● 运行中 ○ 待跑 ✗ 失败 – 跳过。
pub fn mark(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Done => "✓",
        StepStatus::Running => "●",
        StepStatus::Pending => "○",
        StepStatus::Failed => "✗",
        StepStatus::Skipped => "–",
    }
}

pub fn verb(action: TaskAction) -> &'static str {
    match action {
        TaskAction::Stop => "停止",
        TaskAction::Pause => "暂停",
        TaskAction::Start => "启动",
        TaskAction::Resume => "继续",
        TaskAction::Delete => "删除",
    }
}

/// 记一次控制动作：状态与暂停原因落盘 + 过程记录，暂停后的取消回执不得覆盖原因。
pub fn record(
    data: &Path,
    id: &str,
    action: TaskAction,
    who: &str,
    job_id: &str,
) -> Result<(), String> {
    let mut rec = task::load(data, id);
    let event = match action {
        TaskAction::Stop => "control:stop",
        TaskAction::Pause => "control:pause",
        TaskAction::Start => "control:start",
        TaskAction::Resume => "control:resume",
        TaskAction::Delete => "control:delete",
    };
    let cursor = rec.as_ref().map(|r| r.cursor).filter(|c| *c > 0);
    if let Some(rec) = rec.as_mut() {
        match action {
            TaskAction::Pause => {
                rec.pause_req = true;
                rec.empty_continue_streak = 0;
                rec.technical_continue_streak = 0;
                rec.technical_continue_error.clear();
                rec.status = TaskStatus::Paused;
                rec.result = format!("{who} 手动暂停，可续跑");
            }
            TaskAction::Stop => {
                rec.pause_req = false;
                rec.empty_continue_streak = 0;
                rec.technical_continue_streak = 0;
                rec.technical_continue_error.clear();
                rec.status = TaskStatus::Cancelled;
                rec.pending.clear();
            }
            TaskAction::Start | TaskAction::Resume => {
                rec.pause_req = false;
                rec.empty_continue_streak = 0;
                rec.technical_continue_streak = 0;
                rec.technical_continue_error.clear();
                rec.acceptance_result.clear();
                rec.verification_repair_attempted = false;
                if rec.status != TaskStatus::Running {
                    rec.status = TaskStatus::Queued;
                }
            }
            TaskAction::Delete => {
                rec.pause_req = false;
                rec.empty_continue_streak = 0;
                rec.technical_continue_streak = 0;
                rec.technical_continue_error.clear();
                rec.deleted = true;
                rec.pending.clear();
            }
        }
        rec.updated_ms = rumi_core::protocol::now_ms();
        if let Err(error) = task::save(data, rec) {
            crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
            return Err(format!("任务记录保存失败 {id}: {error}"));
        }
    }
    task::append_log(data, id, event, cursor, job_id, who);
    Ok(())
}
