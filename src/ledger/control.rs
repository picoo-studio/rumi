//! 任务控制：暂停 / 停止 / 启动 / 续跑 / 删除的状态判定与记录落盘。
//!
//! 三态（todo/doing/done）下：
//! - pause：取消当前 job，卡回 todo 并记 pause_req，cursor 不变，可续跑。
//! - stop：取消当前 job，卡回 todo，清掉在途派单与回执标记（`clear_inflight_marks`），清空续接待办，
//!   不自动续跑，可显式 start 重启；
//!   若卡带待提出人拍板标记（owner_decision），stop 即结案（close）：卡置 done。
//! - start / resume：重新入队（todo），保留进度；resume 从 cursor 接着跑；
//!   对待拍板卡即「继续」（continue），清除 owner_decision 并清零收尾失败计数；
//!   同时清掉上一终止周期遗留的 result、短结论与自验声明（`clear_terminated_result`），
//!   免得新一周期转 doing 后结果栏还显示上一轮的「已停止」或「受阻」。
//! - delete：软删，仅限不在执行中的任务。
//!
//! hub 只负责派发和取消；这里是纯判定 + 记录落盘，便于单测。

use std::path::Path;

use super::task::{self, TaskRecord, TaskStatus};
pub use rumi_core::protocol::same_requester_identity;
use rumi_core::protocol::TaskAction;

/// 某状态下能不能做这个动作。`alive` = hub 内存里还有这条任务的 job。
pub fn check(action: TaskAction, status: &str, alive: bool) -> Result<(), &'static str> {
    let state = TaskStatus::from_name(status);
    match action {
        TaskAction::Stop => {
            if state == Some(TaskStatus::Done) {
                Err("任务已完成")
            } else {
                Ok(())
            }
        }
        TaskAction::Pause => {
            if alive && state != Some(TaskStatus::Done) {
                Ok(())
            } else {
                Err("只能暂停正在执行或排队的任务")
            }
        }
        TaskAction::Start => {
            if state == Some(TaskStatus::Done) {
                Err("任务已完成")
            } else if alive {
                Err(
                    "任务当前在执行或排队，不能 start；如需改派请用 reassign（正在执行时先停止）；如需补充要求请走追问",
                )
            } else {
                Ok(())
            }
        }
        TaskAction::Delete => {
            // 没有活 job 就算已停止（含失联停留的 doing 卡），可删。
            if alive {
                Err("先暂停或结束任务再删除")
            } else {
                Ok(())
            }
        }
        TaskAction::Resume => {
            if state == Some(TaskStatus::Done) {
                Err("任务已完成")
            } else if alive {
                Err(
                    "任务当前在执行或排队，不能 resume；如需改派请用 reassign（正在执行时先停止）；如需补充要求请走追问",
                )
            } else {
                Ok(())
            }
        }
    }
}

/// 续跑 prompt。有步骤：已完成摘要 + 从第 N 步开始 + 来源引用；没有步骤：旧的「目标＋上次结果」。
pub fn resume_prompt(_task_id: &str, goal: &str, last: &str, _rec: Option<&TaskRecord>) -> String {
    crate::prompts::task::resume_prompt(goal, last)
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

/// 停止收尾：清掉在途派单与回执标记，卡不再留在「已派单待回执」。
fn clear_inflight_marks(rec: &mut TaskRecord) {
    rec.dispatch_id.clear();
    rec.delivery_job.clear();
    rec.delivery_result.clear();
}

/// 重跑收尾：start/resume 重新进入运行前，清掉上一终止周期遗留的 result、短结论
/// 与结构化自验/受阻声明，免得卡转 doing 后仍显示上一轮的「已停止」或「受阻」。
/// 与 `clear_inflight_marks` 同一处口径。
fn clear_terminated_result(rec: &mut TaskRecord) {
    rec.result.clear();
    rec.conclusion.clear();
    rec.self_check = None;
    rec.deferred = None;
    // 新一周期还没交付：清掉上一轮的交付结果判定。
    rec.delivery_verdict = crate::ledger::task::DeliveryVerdict::Unknown;
}

/// 记一次控制动作：状态与原因落盘 + 过程记录。
/// `note` 只在 stop 时有意义：结案理由写进 result 的说明段，保留原有清单；不传就保持原结果。
pub fn record(
    data: &Path,
    id: &str,
    action: TaskAction,
    who: &str,
    job_id: &str,
    note: Option<&str>,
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
                rec.status = TaskStatus::Todo;
                rec.result =
                    super::task_fold::with_note(&rec.result, &format!("{who} 手动暂停，可续跑"));
            }
            TaskAction::Stop => {
                rec.pause_req = false;
                rec.pending.clear();
                rec.deferred = None;
                // 停止即退出在途：清掉派单与回执标记，不再留在「已派单待回执」。
                clear_inflight_marks(rec);
                if rec.owner_decision.is_some() {
                    // 待提出人拍板的卡：stop＝结案（close，默认动作）。
                    task::close_by_owner(rec);
                } else {
                    rec.status = TaskStatus::Todo;
                    rec.self_check = None;
                    rec.conclusion.clear();
                    // 人停的：交付结果记「已停止」，不按办成或没办成算。
                    rec.delivery_verdict = crate::ledger::task::DeliveryVerdict::Stopped;
                }
                if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
                    rec.result = super::task_fold::with_note(&rec.result, note);
                }
            }
            TaskAction::Start | TaskAction::Resume => {
                rec.pause_req = false;
                rec.finalize_failures = 0;
                // 待提出人拍板的卡：start/resume＝继续（continue）。
                rec.owner_decision = None;
                // 重新进入运行：上一终止周期留在结果栏的文案（已停止等）不能带进新一轮。
                clear_terminated_result(rec);
                rec.status = TaskStatus::Todo;
            }
            TaskAction::Delete => {
                rec.pause_req = false;
                rec.deleted = true;
                rec.pending.clear();
                rec.deferred = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_clears_stale_blocked_and_self_check() {
        let mut rec = TaskRecord {
            result: "上一轮结果".into(),
            conclusion: "受阻：等待凭据".into(),
            self_check: Some(crate::ledger::task::DeliverySelfCheck {
                blocked: Some(rumi_core::protocol::NoChangeNote {
                    reason: "等待凭据".into(),
                    evidence: "已核对".into(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        clear_terminated_result(&mut rec);
        assert!(rec.result.is_empty());
        assert!(rec.conclusion.is_empty());
        assert!(rec.self_check.is_none());
    }

    #[test]
    fn done_card_cannot_start_stop_pause_or_resume() {
        // 已结案卡没有控制入口能绕过 settle_done 回到 todo/doing。
        for action in [TaskAction::Start, TaskAction::Resume, TaskAction::Stop] {
            assert_eq!(check(action, "done", false), Err("任务已完成"));
        }
        assert_eq!(
            check(TaskAction::Pause, "done", true),
            Err("只能暂停正在执行或排队的任务")
        );
        // 软删不改状态，允许对 done 卡执行。
        assert_eq!(check(TaskAction::Delete, "done", false), Ok(()));
    }
}
