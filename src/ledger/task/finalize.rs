//! 卡的收尾落账（见 P-Rumi-任务机制极简化设计）。
//!
//! 独立收尾裁判轮次已砍掉：TODO 全部勾完（或回执结构化声明无事可做）时，
//! Hub 直接把卡结案，不再另起一次推理复判 done/gaps。这里只留纯逻辑：
//! 把结案判定落回卡上。异步执行与回执由 Hub 负责。
//!
//! - done：经 [`settle_done`] 统一落账（清未了结 TODO、清待拍板标记、写 result）。
//! - 存量卡的待拍板标记（owner_decision）由 ledger/control.rs 的 stop 收口，
//!   同样经 [`close_by_owner`] 走 [`settle_done`]，不另写 done。

use rumi_core::protocol::StepStatus;

use super::record::{TaskRecord, TaskStatus};
use super::verdict::refresh_delivery_verdict;

/// 唯一 done 写入点：收尾判定与提出人拍板结案共用。未了结 TODO 落成 skipped，
/// 保证 done 卡始终满足「TODO 全了结」不变量（见 store::check_invariants）。
pub fn settle_done(rec: &mut TaskRecord, note: &str) {
    let now = rumi_core::protocol::now_ms();
    for step in &mut rec.steps {
        if !matches!(
            step.status,
            StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
        ) {
            step.status = StepStatus::Skipped;
            step.ended_ms = step.ended_ms.max(now);
            if step.summary.trim().is_empty() {
                step.summary = "收尾结案时关闭".to_string();
            }
        }
    }
    rec.cursor = 0;
    rec.status = TaskStatus::Done;
    rec.finalize_failures = 0;
    rec.owner_decision = None;
    rec.pending.clear();
    rec.deferred = None;
    rec.pause_req = false;
    // 结案不改写交付结果判定：被拍板结案但缺证据的卡仍记「没办成待决定」，
    // 不会因为结了案就变成「办成了」。
    if rec.delivery_verdict.is_unknown() {
        refresh_delivery_verdict(rec);
    }
    append_result(rec, note);
}

/// 提出人拍板结案（close）：走同一 [`settle_done`]，保留结案说明。
/// 明确结案后旧的受阻声明不再代表当前状态，清掉以免已结案卡仍展示受阻。
pub fn close_by_owner(rec: &mut TaskRecord) {
    if let Some(check) = rec.self_check.as_mut() {
        check.blocked = None;
    }
    settle_done(rec, "提出人拍板结案（close）");
}

fn append_result(rec: &mut TaskRecord, note: &str) {
    if note.trim().is_empty() {
        return;
    }
    if rec.result.trim().is_empty() {
        rec.result = note.to_string();
    } else {
        rec.result.push('\n');
        rec.result.push_str(note);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::TaskStep;

    use super::super::record::OwnerDecision;

    fn record() -> TaskRecord {
        let mut rec = TaskRecord::default();
        rec.goal = "把 X 做完".into();
        rec.status = TaskStatus::Doing;
        rec
    }

    #[test]
    fn done_closes_and_writes_result() {
        let mut rec = record();
        rec.result = "本轮：做完了 X".into();
        settle_done(&mut rec, "收尾：已完成。");
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("收尾：已完成。"));
        assert_eq!(rec.finalize_failures, 0);
    }

    /// done 收尾统一关闭未了结 TODO，保证 done 卡满足「TODO 全了结」不变量。
    #[test]
    fn done_verdict_closes_unfinished_steps() {
        let mut rec = record();
        rec.steps.push(TaskStep {
            n: 1,
            title: "没做完的一步".into(),
            status: StepStatus::Pending,
            ..Default::default()
        });
        rec.cursor = 1;
        settle_done(&mut rec, "收尾：已完成。");
        assert_eq!(rec.steps[0].status, StepStatus::Skipped);
        assert_eq!(rec.cursor, 0);
        assert!(super::super::todos_all_checked(&rec));
    }

    #[test]
    fn owner_close_clears_blocked_declaration_but_keeps_other_self_check() {
        let mut rec = record();
        rec.self_check = Some(crate::ledger::task::DeliverySelfCheck {
            blocked: Some(rumi_core::protocol::NoChangeNote {
                reason: "等待凭据".into(),
                evidence: "已检查配置".into(),
            }),
            diff_note: "+1 验证".into(),
            ..Default::default()
        });
        close_by_owner(&mut rec);
        let check = rec.self_check.as_ref().expect("self_check");
        assert!(check.blocked.is_none());
        assert_eq!(check.diff_note, "+1 验证");
        assert_eq!(rec.status, TaskStatus::Done);
    }

    /// 收尾判 done 清除待拍板标记：已结案不再留 owner_decision。
    #[test]
    fn done_verdict_clears_owner_decision() {
        let mut rec = record();
        rec.owner_decision = Some(OwnerDecision {
            reason: "旧收敛".into(),
            gaps: vec!["旧差距".into()],
            default: "close".into(),
            raised_ms: 1,
        });
        settle_done(&mut rec, "收尾：已完成。");
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.owner_decision.is_none());
    }
}
