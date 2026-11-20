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
use crate::protocol::TaskAction;

pub const SYSTEM_FULFILL_PREFIX: &str = "system-fulfill:";

/// 未回答且未撤回的确认才算待决；视图、门闩与完成校验共用。
pub fn pending_confirmation(rec: &TaskRecord) -> Option<&crate::protocol::TaskConfirmation> {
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
        if (status == "cleared" || (status == "error" && result == crate::protocol::STOPPED))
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
        ("error", crate::protocol::STOPPED) => "cancelled".into(),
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
    if crate::protocol::is_rumi(expected) && crate::protocol::is_rumi(actual) {
        return true;
    }
    match (
        crate::protocol::device_agent_parts(expected),
        crate::protocol::device_agent_parts(actual),
    ) {
        (Some((owner, device, agent)), Some((other_owner, other_device, other_agent))) => {
            owner.eq_ignore_ascii_case(&other_owner)
                && device
                    .split('.')
                    .next()
                    .unwrap_or(&device)
                    .eq_ignore_ascii_case(other_device.split('.').next().unwrap_or(&other_device))
                && (agent == other_agent
                    || crate::protocol::is_rumi(&agent) && crate::protocol::is_rumi(&other_agent))
        }
        _ => false,
    }
}

pub fn check_answer(
    rec: &TaskRecord,
    who: &str,
    answer: &crate::protocol::TaskAnswer,
) -> Result<bool, crate::protocol::TaskAnswerError> {
    use crate::protocol::{TaskAnswerError, TaskAnswerRejection};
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
            && !matches!(row.result.as_str(), crate::protocol::STOPPED | "断线取消");
        if alive && blocker.is_none() {
            blocker = Some(row.id.clone());
        }
        alive
    });
    blocker
}

fn open_confirmation<'a>(
    rec: &'a TaskRecord,
    answer: &crate::protocol::TaskAnswer,
) -> Result<&'a crate::protocol::TaskConfirmation, crate::protocol::TaskAnswerError> {
    use crate::protocol::{TaskAnswerError, TaskAnswerRejection};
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
    confirmation: &crate::protocol::TaskConfirmation,
    answer: &crate::protocol::TaskAnswer,
) -> Result<(), crate::protocol::TaskAnswerError> {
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
    answer: &crate::protocol::TaskAnswer,
    continuation: task::PendingContinuation,
) -> Result<bool, crate::protocol::TaskAnswerError> {
    use crate::protocol::{TaskAnswerError, TaskAnswerRejection};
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
    task::archive_confirmation(&mut rec);
    rec.pending.push(continuation);
    rec.status = TaskStatus::Queued;
    rec.updated_ms = crate::protocol::now_ms();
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
    answer: &crate::protocol::TaskAnswer,
    fulfilling_task_id: &str,
    evidence: &str,
) -> Result<bool, crate::protocol::TaskAnswerError> {
    use crate::protocol::{TaskAnswerError, TaskAnswerRejection};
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
    rec.updated_ms = crate::protocol::now_ms();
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
    rec.updated_ms = crate::protocol::now_ms();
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
            iteration_context(rec),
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
    out.push_str(&iteration_context(rec));
    out
}

fn iteration_context(rec: Option<&TaskRecord>) -> String {
    let Some(rec) = rec else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(progress) = rec.iteration {
        out.push_str(&format!(
            "\n持久迭代进度：{}；轮数仅供参考，不限制续跑，未验收须保留检查点。",
            progress.label()
        ));
    }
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
        rec.updated_ms = crate::protocol::now_ms();
        if let Err(error) = task::save(data, rec) {
            crate::log_err(data, &format!("任务记录保存失败 {id}: {error}"));
            return Err(format!("任务记录保存失败 {id}: {error}"));
        }
    }
    task::append_log(data, id, event, cursor, job_id, who);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::TaskStep;

    #[test]
    fn planned_delete_requires_no_live_job() {
        assert!(check(TaskAction::Delete, "planned", false).is_ok());
        assert_eq!(
            check(TaskAction::Delete, "planned", true),
            Err("先暂停或结束任务再删除")
        );
        for status in ["queued", "inflight", "running", "scheduled"] {
            assert!(
                check(TaskAction::Delete, status, false).is_err(),
                "{status}"
            );
        }
    }

    fn confirmation_fixture(data: &Path) -> crate::protocol::TaskAnswer {
        let mut rec = five(3);
        rec.status = TaskStatus::Blocked;
        rec.source.from = "alice".into();
        rec.original_request = rec.goal.clone();
        rec.acceptance = vec!["原验收不变".into()];
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 0,
            question: crate::protocol::TaskQuestion {
                id: "q1".into(),
                prompt: "选范围".into(),
                allow_input: true,
                options: vec![crate::protocol::TaskOption {
                    id: "1".into(),
                    label: "桌面".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            answer: None,
        });
        task::save(data, &rec).unwrap();
        crate::protocol::TaskAnswer {
            task_id: "t1".into(),
            question_id: "q1".into(),
            version: String::new(),
            submission_id: "s1".into(),
            choice: Some("1".into()),
            text: "保留原范围".into(),
        }
    }

    #[test]
    fn confirmation_binds_owner_version_and_payload_and_preserves_original_task() {
        let data = std::env::temp_dir().join(format!("rumi-confirm-{}", crate::protocol::nid()));
        let reply = confirmation_fixture(&data);
        let before = task::load(&data, "t1").unwrap();
        let pending = task::PendingContinuation {
            submission_id: "s1".into(),
            ..Default::default()
        };
        assert!(answer(&data, "bob", &reply, pending.clone()).is_err());
        let mut invalid = reply.clone();
        invalid.question_id = "old".into();
        assert!(answer(&data, "alice", &invalid, pending.clone()).is_err());
        invalid = reply.clone();
        invalid.choice = Some("invalid".into());
        assert!(answer(&data, "alice", &invalid, pending.clone()).is_err());
        invalid = reply.clone();
        invalid.choice = None;
        invalid.text.clear();
        assert!(answer(&data, "alice", &invalid, pending.clone()).is_err());
        assert_eq!(task::load(&data, "t1").unwrap(), before);
        let mut unavailable = before.clone();
        for status in [TaskStatus::Running, TaskStatus::Paused, TaskStatus::Done] {
            unavailable.status = status;
            task::save(&data, &unavailable).unwrap();
            assert!(answer(&data, "alice", &reply, pending.clone()).is_err());
        }
        unavailable = before.clone();
        unavailable.deleted = true;
        task::save(&data, &unavailable).unwrap();
        assert!(answer(&data, "alice", &reply, pending.clone()).is_err());
        unavailable = before.clone();
        unavailable
            .confirmation
            .as_mut()
            .unwrap()
            .question
            .allow_input = false;
        task::save(&data, &unavailable).unwrap();
        assert!(answer(&data, "alice", &reply, pending.clone()).is_err());
        task::save(&data, &before).unwrap();
        assert_eq!(answer(&data, "alice", &reply, pending.clone()), Ok(true));
        assert_eq!(answer(&data, "alice", &reply, pending.clone()), Ok(false));
        let after = task::load(&data, "t1").unwrap();
        assert_eq!(after.pending.len(), 1);
        assert_eq!(after.steps[2].confirmations.len(), 1);
        assert_eq!(
            after.steps[2].confirmations[0].answer.as_ref(),
            Some(&reply)
        );
        let mut expected = before.steps.clone();
        expected[2].confirmations = after.steps[2].confirmations.clone();
        assert_eq!(after.steps, expected);
        assert_eq!(after.goal, before.goal);
        assert_eq!(after.original_request, before.original_request);
        assert_eq!(after.acceptance, before.acceptance);
        invalid = reply.clone();
        invalid.text.push_str("不同回答");
        assert!(answer(&data, "alice", &invalid, pending.clone()).is_err());
        record(&data, "t1", TaskAction::Stop, "alice", "j1").unwrap();
        assert!(answer(&data, "alice", &reply, pending).is_err());
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn confirmation_explicit_version_rejects_stale_links_without_writes() {
        use crate::protocol::TaskAnswerRejection;
        let data =
            std::env::temp_dir().join(format!("rumi-confirm-version-{}", crate::protocol::nid()));
        let mut reply = confirmation_fixture(&data);
        let mut rec = task::load(&data, "t1").unwrap();
        rec.confirmation.as_mut().unwrap().question.version = "v2".into();
        task::save(&data, &rec).unwrap();
        let path = data.join("log/task/t1.json");
        let before = std::fs::read(&path).unwrap();
        for version in ["", "v1", "other-task-v2"] {
            reply.version = version.into();
            let error = answer(&data, "alice", &reply, Default::default()).unwrap_err();
            assert_eq!(error.kind, TaskAnswerRejection::Updated);
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        reply.version = "v2".into();
        let mut wrong_task = rec.clone();
        wrong_task.id = "another-task".into();
        assert_eq!(
            check_answer(&wrong_task, "alice", &reply).unwrap_err().kind,
            TaskAnswerRejection::Rejected
        );
        assert_eq!(answer(&data, "alice", &reply, Default::default()), Ok(true));
        let accepted = std::fs::read(&path).unwrap();
        assert_eq!(
            answer(&data, "alice", &reply, Default::default()),
            Ok(false)
        );
        assert_eq!(std::fs::read(&path).unwrap(), accepted);
        reply.submission_id = "another-submission".into();
        assert_eq!(
            answer(&data, "alice", &reply, Default::default())
                .unwrap_err()
                .kind,
            TaskAnswerRejection::Processed
        );
        assert_eq!(std::fs::read(&path).unwrap(), accepted);
        rec.confirmation = None;
        task::save(&data, &rec).unwrap();
        let processed = std::fs::read(&path).unwrap();
        assert_eq!(
            answer(&data, "alice", &reply, Default::default())
                .unwrap_err()
                .kind,
            TaskAnswerRejection::Processed
        );
        assert_eq!(std::fs::read(&path).unwrap(), processed);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn requester_identity_accepts_rumi_alias_and_rejects_unrelated_name() {
        assert!(same_requester_identity(crate::protocol::RUMI, "rumi"));
        assert!(same_requester_identity(crate::protocol::RUMI, "copilot"));
        assert!(!same_requester_identity(
            crate::protocol::RUMI,
            "someone-else"
        ));
    }

    #[test]
    fn confirmation_save_failure_does_not_accept_or_enqueue_and_retry_works() {
        let data =
            std::env::temp_dir().join(format!("rumi-confirm-save-{}", crate::protocol::nid()));
        let reply = confirmation_fixture(&data);
        let before = task::load(&data, "t1").unwrap();
        let tmp = data.join("log/task/t1.json.tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(answer(&data, "alice", &reply, Default::default()).is_err());
        assert_eq!(task::load(&data, "t1").unwrap(), before);
        std::fs::remove_dir(tmp).unwrap();
        assert_eq!(answer(&data, "alice", &reply, Default::default()), Ok(true));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn stale_pending_in_blocked_task_does_not_block_answer() {
        let data = std::env::temp_dir().join(format!(
            "rumi-confirm-stale-pending-{}",
            crate::protocol::nid()
        ));
        let reply = confirmation_fixture(&data);
        let mut rec = task::load(&data, "t1").unwrap();
        rec.pending.push(task::PendingContinuation {
            parent: "stale-job".into(),
            submission_id: "old".into(),
            ..Default::default()
        });
        task::save(&data, &rec).unwrap();
        crate::agent::archive::append_job_context(
            &data,
            1,
            "stale-job",
            "alice",
            "coder",
            "blocked",
            "old task",
            "old blocked",
            "",
            1,
            "task",
            "room",
        );
        assert_eq!(
            answer(
                &data,
                "alice",
                &reply,
                task::PendingContinuation {
                    parent: "next-job".into(),
                    submission_id: "new".into(),
                    ..Default::default()
                }
            ),
            Ok(true)
        );
        let after = task::load(&data, "t1").unwrap();
        assert!(after
            .pending
            .iter()
            .all(|pending| pending.parent != "stale-job"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn live_pending_in_blocked_task_rejects_answer_with_job_id() {
        use crate::protocol::TaskAnswerRejection;
        let data = std::env::temp_dir().join(format!(
            "rumi-confirm-live-pending-{}",
            crate::protocol::nid()
        ));
        let reply = confirmation_fixture(&data);
        let mut rec = task::load(&data, "t1").unwrap();
        rec.pending.push(task::PendingContinuation {
            parent: "live-job".into(),
            submission_id: "old".into(),
            ..Default::default()
        });
        task::save(&data, &rec).unwrap();
        crate::agent::archive::append_job_context(
            &data,
            1,
            "live-job",
            "alice",
            "coder",
            "inflight",
            "still running",
            "",
            "",
            1,
            "task",
            "room",
        );
        let error = answer(&data, "alice", &reply, Default::default()).unwrap_err();
        assert_eq!(error.kind, TaskAnswerRejection::Rejected);
        assert!(
            error.message.contains("job_id=live-job"),
            "{}",
            error.message
        );
        assert!(task::load(&data, "t1")
            .unwrap()
            .confirmation
            .as_ref()
            .and_then(|confirmation| confirmation.answer.as_ref())
            .is_none());
        std::fs::remove_dir_all(data).unwrap();
    }

    fn five(cursor: u32) -> TaskRecord {
        let steps = (1..=5)
            .map(|n| TaskStep {
                n,
                title: format!("步骤{n}"),
                status: if n < cursor {
                    StepStatus::Done
                } else if n == cursor {
                    StepStatus::Running
                } else {
                    StepStatus::Pending
                },
                summary: if n < cursor {
                    format!("完成{n}")
                } else {
                    String::new()
                },
                ..TaskStep::default()
            })
            .collect();
        TaskRecord {
            id: "t1".into(),
            goal: "五步任务".into(),
            status: TaskStatus::Paused,
            steps,
            cursor,
            ..TaskRecord::default()
        }
    }

    #[test]
    fn resume_starts_at_cursor_and_does_not_redo_done_steps() {
        let rec = five(3);
        let text = resume_prompt("t1", "五步任务", "", Some(&rec));
        assert!(text.contains("从第 3 步开始：步骤3"), "{text}");
        assert!(!text.contains("从第 1 步") && !text.contains("从第 2 步"));
        assert!(text.contains("✓ 1. 步骤1 — 完成1") && text.contains("✓ 2. 步骤2"));
        assert!(!text.contains("○ 1.") && !text.contains("○ 2."));
        assert!(text.contains("○ 4. 步骤4") && text.contains("○ 5. 步骤5"));
        assert!(text.contains("rumi task show t1"));
    }

    #[test]
    fn no_steps_falls_back_to_goal_and_last_result() {
        let text = resume_prompt("t1", "目标X", "上次Y", None);
        assert!(text.contains("目标：目标X") && text.contains("上次结果：上次Y"));
        assert!(text.contains("○ 1. plan：明确目标/范围/验收"), "{text}");
        assert!(text.contains("验收完成标志：未完成"), "{text}");
        assert!(!text.contains("从第"));
    }

    #[test]
    fn stop_then_resume_is_refused() {
        let data = std::env::temp_dir().join(format!("rumi-control-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        task::save(&data, &five(3)).unwrap();
        record(&data, "t1", TaskAction::Stop, "yj", "j1").unwrap();
        let rec = task::load(&data, "t1").unwrap();
        let status = effective("error", crate::protocol::STOPPED, Some(&rec));
        assert_eq!(status, "cancelled");
        assert!(check(TaskAction::Resume, &status, false).is_err());
        assert!(check(TaskAction::Start, &status, false).is_ok());
        assert!(check(TaskAction::Start, &status, true).is_err());
        let log = task::read_log(&data, "t1");
        assert_eq!(log.last().unwrap()["event"], "control:stop");
        record(&data, "t1", TaskAction::Start, "yj", "j1").unwrap();
        let restarted = task::load(&data, "t1").unwrap();
        assert_eq!(restarted.status, TaskStatus::Queued);
        assert_eq!(restarted.steps, rec.steps);
        assert_eq!(restarted.cursor, rec.cursor);
        assert_eq!(restarted.goal, rec.goal);
        assert!(!restarted.pause_req);
        let prompt = resume_prompt("t1", &rec.goal, &rec.result, Some(&restarted));
        assert!(prompt.contains("从第 3 步开始"));
        assert!(prompt.contains("已完成步骤（不要重做）"));
        assert_eq!(
            task::read_log(&data, "t1").last().unwrap()["event"],
            "control:start"
        );
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn paused_can_start_and_resume_keeps_cursor() {
        let data = std::env::temp_dir().join(format!("rumi-control-p-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        task::save(&data, &five(3)).unwrap();
        record(&data, "t1", TaskAction::Pause, "yj", "j1").unwrap();
        let rec = task::load(&data, "t1").unwrap();
        assert_eq!(rec.cursor, 3);
        assert_eq!(rec.result, "yj 手动暂停，可续跑");
        assert_eq!(rec.steps, five(3).steps);
        // job 被取消后旧链是 error/已停止，记录的 paused 优先。
        let status = effective("error", crate::protocol::STOPPED, Some(&rec));
        assert_eq!(status, "paused");
        assert!(check(TaskAction::Start, &status, false).is_ok());
        assert!(check(TaskAction::Resume, &status, false).is_ok());
        assert!(check(TaskAction::Pause, &status, false).is_err());
        record(&data, "t1", TaskAction::Resume, "yj", "j1").unwrap();
        let rec = task::load(&data, "t1").unwrap();
        assert_eq!(rec.status, TaskStatus::Queued);
        assert!(!rec.pause_req);
        assert_eq!(rec.cursor, 3);
        assert_eq!(rec.steps, five(3).steps);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn legacy_iteration_blocked_can_start_without_bypassing_live_or_stopped_guards() {
        assert!(check(TaskAction::Start, "blocked", false).is_ok());
        assert!(check(TaskAction::Resume, "blocked", false).is_ok());
        for action in [TaskAction::Start, TaskAction::Resume] {
            assert!(check(action, "blocked", true).is_err());
            assert!(check(action, "cleared", false).is_err());
        }
        assert!(check(TaskAction::Start, "cancelled", false).is_ok());
        assert!(check(TaskAction::Start, "cancelled", true).is_err());
        assert!(check(TaskAction::Resume, "cancelled", false).is_err());
    }

    #[test]
    fn pause_needs_live_job_and_start_refuses_live() {
        assert!(check(TaskAction::Pause, "inflight", true).is_ok());
        assert!(check(TaskAction::Start, "queued", true).is_err());
        assert!(check(TaskAction::Start, "planned", false).is_ok());
        assert!(check(TaskAction::Resume, "accepted", false).is_ok());
        assert!(check(TaskAction::Stop, "accepted", false).is_err());
    }

    #[test]
    fn fulfill_confirmation_stops_auto_enqueue_and_requires_manual_continue() {
        let data =
            std::env::temp_dir().join(format!("rumi-confirm-fulfill-{}", crate::protocol::nid()));
        let mut rec = five(2);
        rec.status = TaskStatus::Blocked;
        rec.acceptance = vec!["虚构验收：继续需手动触发".into()];
        rec.jobs = vec!["fiction-parent".into()];
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 2,
            question: crate::protocol::TaskQuestion {
                id: "fiction-q".into(),
                version: "fiction-v1".into(),
                prompt: "虚构问题".into(),
                allow_input: true,
                options: vec![crate::protocol::TaskOption {
                    id: "fiction-opt".into(),
                    label: "虚构选项".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            answer: None,
        });
        task::save(&data, &rec).unwrap();
        crate::agent::archive::append_job_context(
            &data,
            1,
            "fiction-parent",
            "alice",
            "coder",
            "done",
            "已执行",
            "已完成",
            "",
            1,
            "task",
            "room",
        );
        let answer = crate::protocol::TaskAnswer {
            task_id: rec.id.clone(),
            question_id: "fiction-q".into(),
            version: "fiction-v1".into(),
            submission_id: "system-fulfill:fiction-1".into(),
            choice: Some("fiction-opt".into()),
            text: "虚构回答".into(),
        };
        assert_eq!(
            fulfill_confirmation(&data, &answer, "fiction-fulfiller", "fiction-evidence"),
            Ok(true)
        );
        let after = task::load(&data, &rec.id).unwrap();
        assert_eq!(after.status, TaskStatus::Paused);
        assert!(after.pending.is_empty());
        assert!(after.result.contains("手动点击「继续」"));
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn answered_or_withdrawn_confirmation_does_not_force_blocked_view() {
        let mut rec = five(1);
        rec.status = TaskStatus::Blocked;
        rec.confirmation = Some(crate::protocol::TaskConfirmation {
            withdrawn: false,
            step: 1,
            question: crate::protocol::TaskQuestion {
                id: "fiction-q".into(),
                version: "fiction-v1".into(),
                prompt: "虚构问题".into(),
                allow_input: true,
                ..Default::default()
            },
            answer: Some(crate::protocol::TaskAnswer {
                task_id: rec.id.clone(),
                question_id: "fiction-q".into(),
                version: "fiction-v1".into(),
                submission_id: "fiction-answer-1".into(),
                text: "虚构回答".into(),
                ..Default::default()
            }),
        });
        assert_eq!(effective("done", "", Some(&rec)), "done");
        rec.confirmation.as_mut().unwrap().answer = None;
        rec.confirmation.as_mut().unwrap().withdrawn = true;
        assert_eq!(effective("done", "", Some(&rec)), "done");
        rec.confirmation.as_mut().unwrap().withdrawn = false;
        assert_eq!(effective("done", "", Some(&rec)), "blocked");
    }
}
