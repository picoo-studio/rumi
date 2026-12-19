//! 卡的收尾落账（见 P-Rumi-任务机制极简化设计）。
//!
//! 独立收尾裁判轮次已砍掉：TODO 全部勾完（或回执结构化声明无事可做）时，
//! Hub 直接把卡结案，不再另起一次推理复判 done/gaps。这里只留纯逻辑：
//! 把结案判定落回卡上。异步执行与回执由 Hub 负责。
//!
//! - done：经 [`settle_done`] 统一落账（清未了结 TODO、清待拍板标记、写 result）。
//! - 存量卡的待拍板标记（owner_decision）由 ledger/control.rs 的 stop 收口，
//!   同样经 [`close_by_owner`] 走 [`settle_done`]，不另写 done。

use rumi_core::protocol::{StepStatus, TaskStep};

use super::record::{OwnerDecision, TaskRecord, TaskStatus};

/// 连续判未完成达到这个次数就强制收尾，剩余差距写进 result。
pub const FORCE_CLOSE_AFTER: u32 = 4;

/// 一次收尾判定的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeVerdict {
    pub done: bool,
    /// 执行器工作类差距：续派为 TODO。
    pub gaps: Vec<String>,
    /// 提出人决策／环境部署类差距（收件人＝提出人）。
    pub owner_gaps: Vec<String>,
}

/// 把判定落回卡上。返回 true 表示已收尾（done），false 表示带新 TODO 回到 doing。
pub fn apply_verdict(rec: &mut TaskRecord, verdict: FinalizeVerdict) -> bool {
    if verdict.done {
        settle_done(rec, "收尾：已完成。");
        return true;
    }
    rec.finalize_failures = rec.finalize_failures.saturating_add(1);
    let gaps = if verdict.gaps.is_empty() && verdict.owner_gaps.is_empty() {
        vec!["收尾判断未完成，但未给出具体差距".to_string()]
    } else {
        verdict.gaps
    };
    // B 收件人分流：替掉旧提示词「未完成时……在 gaps 里逐条列出还需补做的具体事项」
    // 的全员续派口径。提出人决策／环境类 gap 执行器无权做，续派只会 no_change 空转
    // 3-4 轮才收敛；这里第一轮就落 todo＋owner_decision（复用 no_change 收敛通道：
    // stop＝close，start/resume/改派/追加要求＝continue），不自动续派。
    // 执行器类 gap 仍落成 TODO（可读工作清单），拍板继续后一并续派。
    if !verdict.owner_gaps.is_empty() {
        if !gaps.is_empty() {
            push_gap_steps(rec, &gaps);
        }
        rec.status = TaskStatus::Todo;
        rec.owner_decision = Some(OwnerDecision {
            reason: "收尾判断给出需提出人拍板或环境/部署处理的差距，停止自动续派".to_string(),
            gaps: verdict.owner_gaps.clone(),
            default: "close".to_string(),
            raised_ms: rumi_core::protocol::now_ms(),
        });
        let mut note = String::from(
            "收尾：存在需提出人拍板或环境/部署处理的差距，停止自动续派，待提出人拍板（结案或继续）。待拍板事项：",
        );
        for gap in &verdict.owner_gaps {
            note.push_str("\n- ");
            note.push_str(gap);
        }
        if !gaps.is_empty() {
            note.push_str("\n执行器可做的补差已列为 TODO，拍板继续后一并续派：");
            for gap in &gaps {
                note.push_str("\n- ");
                note.push_str(gap);
            }
        }
        append_result(rec, &note);
        return true;
    }
    if rec.finalize_failures >= FORCE_CLOSE_AFTER {
        // 执行器连续声明无事可做仍被判 gap：不再无限续派，也不静默停在 doing，
        // 收敛到待提出人拍板（todo），剩余差距写进 result，停止自动续派。
        if super::delivery_declares_no_change(rec) {
            rec.status = TaskStatus::Todo;
            // 可机读的待拍板标记：stop＝结案（默认 close），
            // start/resume/改派/追加要求＝继续（continue）。
            rec.owner_decision = Some(OwnerDecision {
                reason: "收尾判断连续多次判未完成且执行器声明无事可做，停止自动续派".to_string(),
                gaps: gaps.clone(),
                default: "close".to_string(),
                raised_ms: rumi_core::protocol::now_ms(),
            });
            let mut note = String::from(
                "收尾：连续多次判未完成且执行器声明无事可做，停止自动续派，待提出人拍板（结案或继续）。剩余差距：",
            );
            for gap in &gaps {
                note.push_str("\n- ");
                note.push_str(gap);
            }
            append_result(rec, &note);
            return true;
        }
        let mut note = String::from("收尾：连续 4 次判未完成，强制收尾。剩余差距：");
        for gap in &gaps {
            note.push_str("\n- ");
            note.push_str(gap);
        }
        settle_done(rec, &note);
        return true;
    }
    push_gap_steps(rec, &gaps);
    rec.status = TaskStatus::Doing;
    false
}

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
    rec.pause_req = false;
    append_result(rec, note);
}

/// 提出人拍板结案（close）：走同一 [`settle_done`]，保留结案说明。
pub fn close_by_owner(rec: &mut TaskRecord) {
    settle_done(rec, "提出人拍板结案（close）");
}

/// gap 落成待跑 TODO，cursor 指到第一条未了结步骤（续派与待拍板共用）。
fn push_gap_steps(rec: &mut TaskRecord, gaps: &[String]) {
    let mut next_n = rec.steps.iter().map(|step| step.n).max().unwrap_or(0) + 1;
    for gap in gaps {
        rec.steps.push(TaskStep {
            n: next_n,
            title: gap.clone(),
            status: StepStatus::Pending,
            agent: String::new(),
            started_ms: 0,
            ended_ms: 0,
            summary: String::new(),
            job_id: String::new(),
            no_change: None,
        });
        next_n += 1;
    }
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

fn append_result(rec: &mut TaskRecord, note: &str) {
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
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: true, gaps: vec![], owner_gaps: vec![] });
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("收尾：已完成。"));
        assert_eq!(rec.finalize_failures, 0);
    }

    #[test]
    fn gaps_become_todos_and_return_to_doing() {
        let mut rec = record();
        rec.steps.push(TaskStep {
            n: 1,
            title: "第一步".into(),
            status: StepStatus::Done,
            ..Default::default()
        });
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["补测试".into(), "改文档".into()], owner_gaps: vec![] },
        );
        assert!(!closed);
        assert_eq!(rec.status, TaskStatus::Doing);
        assert_eq!(rec.finalize_failures, 1);
        assert_eq!(rec.steps.len(), 3);
        assert_eq!(rec.steps[1].title, "补测试");
        assert_eq!(rec.steps[1].status, StepStatus::Pending);
        assert_eq!(rec.steps[2].n, 3);
        assert_eq!(rec.cursor, 2);
    }

    #[test]
    fn fourth_consecutive_not_done_forces_close() {
        let mut rec = record();
        for _ in 0..3 {
            let closed = apply_verdict(
                &mut rec,
                FinalizeVerdict { done: false, gaps: vec!["还差一点".into()], owner_gaps: vec![] },
            );
            assert!(!closed);
            assert_eq!(rec.status, TaskStatus::Doing);
        }
        assert_eq!(rec.finalize_failures, 3);
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差一点".into()], owner_gaps: vec![] },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("强制收尾"));
        assert!(rec.result.contains("仍差一点"));
    }

    #[test]
    fn empty_gaps_not_done_uses_fallback() {
        let mut rec = record();
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: false, gaps: vec![], owner_gaps: vec![] });
        assert!(!closed);
        assert_eq!(rec.steps.len(), 1);
        assert!(!rec.steps[0].title.is_empty());
    }

    /// 防无限回环：执行器连续声明无事可做仍被判 gap，第 4 次收敛到待提出人拍板（todo），
    /// 停止自动续派，不静默停在 doing，也不自动 done。
    #[test]
    fn no_change_loop_converges_to_owner_pending() {
        let mut rec = record();
        rec.self_check = Some(crate::ledger::task::DeliverySelfCheck {
            no_change: Some(rumi_core::protocol::NoChangeNote {
                reason: "本轮无新改动".into(),
                evidence: "已核对盘上交付物".into(),
            }),
            ..Default::default()
        });
        for _ in 0..3 {
            let closed = apply_verdict(
                &mut rec,
                FinalizeVerdict { done: false, gaps: vec!["还差一点".into()], owner_gaps: vec![] },
            );
            assert!(!closed);
            assert_eq!(rec.status, TaskStatus::Doing);
        }
        assert_eq!(rec.finalize_failures, 3);
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差一点".into()], owner_gaps: vec![] },
        );
        assert!(closed, "收敛后应停止续派");
        assert_eq!(rec.status, TaskStatus::Todo, "待提出人拍板，不是 doing 也不是自动 done");
        assert!(rec.result.contains("待提出人拍板"));
        assert!(rec.result.contains("仍差一点"));
        // 可机读的待拍板标记：默认 close，剩余差距清单在案。
        let decision = rec.owner_decision.as_ref().expect("待拍板标记应落卡");
        assert_eq!(decision.default, "close");
        assert_eq!(decision.gaps, vec!["仍差一点".to_string()]);
        assert!(!decision.reason.is_empty());
        assert!(decision.raised_ms > 0);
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
        assert!(apply_verdict(
            &mut rec,
            FinalizeVerdict { done: true, gaps: vec![], owner_gaps: vec![] }
        ));
        assert_eq!(rec.steps[0].status, StepStatus::Skipped);
        assert_eq!(rec.cursor, 0);
        assert!(super::super::todos_all_checked(&rec));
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
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: true, gaps: vec![], owner_gaps: vec![] });
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.owner_decision.is_none());
    }

    /// 没有无事可做声明的普通补差回环，第 4 次仍按原口径强制收尾（done），不被新分支影响。
    #[test]
    fn work_loop_without_no_change_still_force_closes() {
        let mut rec = record();
        for _ in 0..3 {
            apply_verdict(&mut rec, FinalizeVerdict { done: false, gaps: vec!["还差".into()], owner_gaps: vec![] });
        }
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差".into()], owner_gaps: vec![] },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("强制收尾"));
    }

    /// B 分流：提出人决策类 gap 第一轮就落 todo＋owner_decision（待拍板），
    /// 不续派、不转执行器 TODO，不再空转 3-4 轮才收敛。
    #[test]
    fn owner_gaps_route_to_owner_pending_on_first_verdict() {
        let mut rec = record();
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict {
                done: false,
                gaps: vec![],
                owner_gaps: vec!["拍板是否恢复旧门禁".into()],
            },
        );
        assert!(closed, "待拍板即停止续派");
        assert_eq!(rec.status, TaskStatus::Todo);
        assert_eq!(rec.finalize_failures, 1, "不需要空转到第 4 次");
        assert!(rec.steps.is_empty(), "决策类 gap 不转执行器 TODO");
        let decision = rec.owner_decision.as_ref().expect("待拍板标记应落卡");
        assert_eq!(decision.default, "close");
        assert_eq!(decision.gaps, vec!["拍板是否恢复旧门禁".to_string()]);
        assert!(!decision.reason.is_empty());
        assert!(decision.raised_ms > 0);
        assert!(rec.result.contains("待提出人拍板"));
        assert!(rec.result.contains("拍板是否恢复旧门禁"));
    }

    /// B 混合收件人：执行器类 gap 仍落成待跑 TODO（可读工作清单），
    /// 但整卡待拍板不自动续派；拍板继续后从 cursor 接着跑。
    #[test]
    fn mixed_gaps_keep_executor_todos_but_await_owner() {
        let mut rec = record();
        rec.steps.push(TaskStep {
            n: 1,
            title: "第一步".into(),
            status: StepStatus::Done,
            ..Default::default()
        });
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict {
                done: false,
                gaps: vec!["补测试".into()],
                owner_gaps: vec!["部署新二进制".into()],
            },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Todo);
        assert_eq!(rec.steps.len(), 2);
        assert_eq!(rec.steps[1].title, "补测试");
        assert_eq!(rec.steps[1].status, StepStatus::Pending);
        assert_eq!(rec.cursor, 2);
        assert_eq!(
            rec.owner_decision.as_ref().unwrap().gaps,
            vec!["部署新二进制".to_string()]
        );
        assert!(rec.result.contains("部署新二进制"));
        assert!(rec.result.contains("补测试"));
    }

    /// B 分流不改变纯执行器回环的 FORCE_CLOSE_AFTER 语义：
    /// 只有 owner_gaps 为空时才走第 4 次强制收尾。
    #[test]
    fn owner_routing_does_not_touch_executor_force_close() {
        let mut rec = record();
        for _ in 0..3 {
            let closed = apply_verdict(
                &mut rec,
                FinalizeVerdict {
                    done: false,
                    gaps: vec!["还差".into()],
                    owner_gaps: vec![],
                },
            );
            assert!(!closed);
        }
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差".into()], owner_gaps: vec![] },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("强制收尾"));
    }
}