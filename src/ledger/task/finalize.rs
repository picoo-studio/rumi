//! 卡的一次收尾判断（见 P-Rumi-任务机制极简化设计）。
//!
//! TODO 全部勾完后，Hub 发起一次独立推理调用，对照目标判断是否完成，
//! 模型只回 `{"done": bool, "gaps": [...]}`。这里放纯逻辑：解析判定、
//! 组装输入、把判定落回卡上。异步调用与重派由 Hub 负责。
//!
//! - done：写 result 并置 done。
//! - 有 gaps：转成新 TODO 回到 doing，不算失败。
//! - 防死循环：连续第 4 次仍判未完成时强制收尾，剩余差距写进 result；
//!   若执行器连续声明无事可做（self_check.no_change），则收敛到待提出人拍板（todo），
//!   停止自动续派，不静默停在 doing。

use rumi_core::protocol::{StepStatus, TaskStep};

use super::record::{OwnerDecision, TaskRecord, TaskStatus};

/// 连续判未完成达到这个次数就强制收尾，剩余差距写进 result。
pub const FORCE_CLOSE_AFTER: u32 = 4;

/// 一次收尾判定的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeVerdict {
    pub done: bool,
    pub gaps: Vec<String>,
}

/// 收尾推理的系统提示：只输出严格 JSON，不复用勾选步骤的那次输出。
pub fn system_prompt() -> &'static str {
    "你是任务收尾裁判。对照任务目标判断它是否真正完成。\
     TODO 里 status=no_change 表示执行器核对后判断不需改动，附 reason/evidence；\
     你要独立复核：依据可核对（文件:行/测试名/命令输出）且理由成立才算完成，\
     依据不足或理由不成立就判 gap。self_check 是执行器交付前自验的结构化结果，\
     基线以其中实测的 baseline_passed 为准，不要采信历史报告里的测试总数。\
     只输出一个 JSON 对象，不要任何解释或代码围栏：\
     {\"done\": true 或 false, \"gaps\": [\"还差什么\", ...]}。\
     完成时 done=true 且 gaps 为空；未完成时 done=false，\
     并在 gaps 里逐条列出还需补做的具体事项（每条一句话）。"
}

/// 组装收尾推理的输入：目标、原始请求、追加要求、TODO 清单（含无需改动登记）、
/// 当前结果与交付前自验的结构化字段。
pub fn build_input(rec: &TaskRecord) -> String {
    let todos: Vec<serde_json::Value> = rec
        .steps
        .iter()
        .map(|step| {
            serde_json::json!({
                "n": step.n,
                "title": step.title,
                "status": step.status,
                "summary": step.summary,
                "no_change": step.no_change,
            })
        })
        .collect();
    let requirements: Vec<&str> = rec
        .requirement_updates
        .iter()
        .map(|update| update.text.as_str())
        .collect();
    serde_json::json!({
        "goal": rec.goal,
        "original_request": rec.original_request,
        "requirement_updates": requirements,
        "todos": todos,
        "result": rec.result,
        "self_check": rec.self_check,
    })
    .to_string()
}

/// 从模型输出里解析判定。容忍代码围栏与前后杂讯：取第一个 `{` 到最后一个 `}`。
/// 缺少布尔 `done` 视为无效返回 None。gaps 去空白、去空条、去重。
pub fn parse_verdict(text: &str) -> Option<FinalizeVerdict> {
    let value = parse_json_object(text)?;
    let done = value.get("done")?.as_bool()?;
    let mut gaps: Vec<String> = Vec::new();
    if let Some(items) = value.get("gaps").and_then(|v| v.as_array()) {
        for item in items {
            let line = match item {
                serde_json::Value::String(text) => text.trim().to_string(),
                other => other.to_string().trim().to_string(),
            };
            if line.is_empty() || gaps.contains(&line) {
                continue;
            }
            gaps.push(line);
        }
    }
    Some(FinalizeVerdict { done, gaps })
}

fn parse_json_object(text: &str) -> Option<serde_json::Value> {
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if value.is_object() {
            return Some(value);
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    let slice = &trimmed[start..=end];
    let value = serde_json::from_str::<serde_json::Value>(slice).ok()?;
    value.is_object().then_some(value)
}

/// 把判定落回卡上。返回 true 表示已收尾（done），false 表示带新 TODO 回到 doing。
pub fn apply_verdict(rec: &mut TaskRecord, verdict: FinalizeVerdict) -> bool {
    if verdict.done {
        rec.status = TaskStatus::Done;
        rec.finalize_failures = 0;
        rec.owner_decision = None;
        append_result(rec, "收尾：已完成。");
        return true;
    }
    rec.finalize_failures = rec.finalize_failures.saturating_add(1);
    let gaps = if verdict.gaps.is_empty() {
        vec!["收尾判断未完成，但未给出具体差距".to_string()]
    } else {
        verdict.gaps
    };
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
        rec.status = TaskStatus::Done;
        rec.owner_decision = None;
        let mut note = String::from("收尾：连续 4 次判未完成，强制收尾。剩余差距：");
        for gap in &gaps {
            note.push_str("\n- ");
            note.push_str(gap);
        }
        append_result(rec, &note);
        return true;
    }
    let mut next_n = rec.steps.iter().map(|step| step.n).max().unwrap_or(0) + 1;
    for gap in &gaps {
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
    rec.status = TaskStatus::Doing;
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
    false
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
    fn parses_plain_json() {
        let verdict = parse_verdict(r#"{"done":true,"gaps":[]}"#).unwrap();
        assert!(verdict.done);
        assert!(verdict.gaps.is_empty());
    }

    #[test]
    fn parses_fenced_json_with_prose() {
        let text = "判断如下：\n```json\n{\"done\":false,\"gaps\":[\"补测试\",\" 补测试 \",\"\",\"改文档\"]}\n```\n完毕";
        let verdict = parse_verdict(text).unwrap();
        assert!(!verdict.done);
        assert_eq!(verdict.gaps, vec!["补测试".to_string(), "改文档".to_string()]);
    }

    #[test]
    fn missing_done_is_invalid() {
        assert!(parse_verdict(r#"{"gaps":[]}"#).is_none());
        assert!(parse_verdict("not json").is_none());
    }

    #[test]
    fn done_closes_and_writes_result() {
        let mut rec = record();
        rec.result = "本轮：做完了 X".into();
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: true, gaps: vec![] });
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
            FinalizeVerdict { done: false, gaps: vec!["补测试".into(), "改文档".into()] },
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
                FinalizeVerdict { done: false, gaps: vec!["还差一点".into()] },
            );
            assert!(!closed);
            assert_eq!(rec.status, TaskStatus::Doing);
        }
        assert_eq!(rec.finalize_failures, 3);
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差一点".into()] },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("强制收尾"));
        assert!(rec.result.contains("仍差一点"));
    }

    #[test]
    fn empty_gaps_not_done_uses_fallback() {
        let mut rec = record();
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: false, gaps: vec![] });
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
                FinalizeVerdict { done: false, gaps: vec!["还差一点".into()] },
            );
            assert!(!closed);
            assert_eq!(rec.status, TaskStatus::Doing);
        }
        assert_eq!(rec.finalize_failures, 3);
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差一点".into()] },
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
        let closed = apply_verdict(&mut rec, FinalizeVerdict { done: true, gaps: vec![] });
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.owner_decision.is_none());
    }

    /// 没有无事可做声明的普通补差回环，第 4 次仍按原口径强制收尾（done），不被新分支影响。
    #[test]
    fn work_loop_without_no_change_still_force_closes() {
        let mut rec = record();
        for _ in 0..3 {
            apply_verdict(&mut rec, FinalizeVerdict { done: false, gaps: vec!["还差".into()] });
        }
        let closed = apply_verdict(
            &mut rec,
            FinalizeVerdict { done: false, gaps: vec!["仍差".into()] },
        );
        assert!(closed);
        assert_eq!(rec.status, TaskStatus::Done);
        assert!(rec.result.contains("强制收尾"));
    }

    /// 收尾推理输入带上每条 TODO 的无需改动登记与交付前自验结构化字段，供独立复核读取。
    #[test]
    fn build_input_carries_no_change_and_self_check() {
        let mut rec = record();
        rec.steps.push(TaskStep {
            n: 1,
            title: "核对死锁测试".into(),
            status: StepStatus::NoChange,
            no_change: Some(rumi_core::protocol::NoChangeNote {
                reason: "测试已存在".into(),
                evidence: "relay_record_tests.rs:2440".into(),
            }),
            ..Default::default()
        });
        rec.self_check = Some(crate::ledger::task::DeliverySelfCheck {
            tests_passed: 684,
            baseline_passed: 683,
            diff_note: "+1 新增测试，零回归".into(),
            ..Default::default()
        });
        let input = build_input(&rec);
        assert!(input.contains("no_change"));
        assert!(input.contains("relay_record_tests.rs:2440"));
        assert!(input.contains("baseline_passed"));
        assert!(input.contains("683"));
        assert!(input.contains("+1 新增测试，零回归"));
    }
}