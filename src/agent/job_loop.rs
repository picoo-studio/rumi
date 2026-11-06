//! 任务闭环。copilot 一轮结束只是材料，不是验收。
//!
//! hub 在终态之后读结果里的最后一条机器决定，再追加到原来的 `log/jobs`。
//! 不另开账本，也不靠房间外面的人重发。
//!
//! 契约（框架提示，不写进某个 agent 的职责文件）：
//!
//! ```text
//! RUMI_LOOP {"decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
//! ```
//!
//! - `done` 验收，任务结束。
//! - `continue` 同一条链再开一个 Job，迭代加一。
//! - `handoff` 把 `task` 交给 `to`，房间留「从 X 收到：…」。
//! - `blocked` 停下，把卡点告诉人。
//!
//! 任务收尾只认结构化核对；正文不决定验收，也不触发核对续派。
//! 没开闭环又没有这一行，保持原来的 done / error。
//! 停（`已停止`）和断线取消不进这里。轮数仅记录进度，不作为停止条件。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MARK: &str = "RUMI_LOOP";
// Legacy persisted budget default; no longer an execution limit.
pub(crate) const DEFAULT_MAX: u32 = 4;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Checkpoint {
    pub acceptance: String,
    pub verified: Vec<String>,
    pub pending: Vec<String>,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Input<'a> {
    pub failed: bool,
    pub text: &'a str,
    pub loop_on: bool,
    pub task: bool,
    /// 他人 agent 的 task_result 回传评审；禁止借机编造补查/缺口再派。
    pub review: bool,
    /// 评审信封上的源阶段（blocked/error/done…）；来自派给评审的 task_result。
    pub source_status: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Verdict {
    /// 没有闭环。阶段停在 done / error。
    Pass,
    Accept,
    Continue {
        task: String,
        checkpoint: Checkpoint,
    },
    Handoff {
        to: String,
        task: String,
    },
    Blocked {
        reason: String,
    },
    Error {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    Continue {
        task: String,
        checkpoint: Checkpoint,
    },
    Handoff {
        to: String,
        task: String,
    },
    Done,
    Blocked {
        reason: String,
    },
}

/// Only the first execution may declare a reference plan; it never limits execution.
pub(crate) fn planned_total(
    text: &str,
    iter: u32,
    locked: Option<u32>,
) -> Result<Option<u32>, String> {
    let Ok(Some(value)) = marked_value(text) else {
        return Ok(locked);
    };
    let Some(iteration) = value.get("iteration") else {
        return Ok(locked);
    };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Plan {
        total: u32,
    }
    let plan: Plan = serde_json::from_value(iteration.clone())
        .map_err(|error| format!("迭代计划格式错误：{error}"))?;
    if plan.total == 0 {
        return Err("迭代计划总数必须大于0".into());
    }
    match locked {
        Some(total) if total == plan.total => Ok(locked),
        Some(_) => Err("迭代计划总数已固定，不能修改或扩大".into()),
        None if iter == 1 => Ok(Some(plan.total)),
        None => Err("未知总数不能在续跑时改为计划总数".into()),
    }
}

pub(crate) fn checkpoint(text: &str) -> Result<Option<Checkpoint>, String> {
    let Ok(Some(value)) = marked_value(text) else {
        return Ok(None);
    };
    let Some(value) = value.get("checkpoint") else {
        return Ok(None);
    };
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|error| format!("迭代检查点格式错误：{error}"))
}

#[cfg(test)]
pub(crate) fn acceptance_result(
    text: &str,
) -> Result<Vec<crate::jobs::task::AcceptanceResult>, String> {
    Ok(acceptance_snapshot(text)?.unwrap_or_default())
}

pub(crate) fn acceptance_snapshot(
    text: &str,
) -> Result<Option<Vec<crate::jobs::task::AcceptanceResult>>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    match value.get("acceptance_result") {
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|error| format!("逐条验收结果格式错误：{error}")),
        None => Ok(None),
    }
}

/// The orchestrator owns termination; prose and repeated "continue" cannot override checks.
pub(crate) fn verification_verdict(
    rec: &mut crate::jobs::task::TaskRecord,
    text: &str,
    verdict: Verdict,
) -> Verdict {
    let checks: Vec<&str> = rec
        .acceptance
        .iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect();
    if checks.is_empty() {
        let question = match question(text) {
            Ok(question) => question,
            Err(reason) => return Verdict::Blocked { reason },
        };
        if question.is_some()
            || !rec.pending.is_empty()
            || rec
                .confirmation
                .as_ref()
                .is_some_and(|c| c.answer.is_none())
        {
            return Verdict::Blocked {
                reason: "任务仍有待执行内容或待决问题，不能标记完成".into(),
            };
        }
        return verdict;
    }
    let snapshot = acceptance_snapshot(text);
    let explicit = !matches!(&snapshot, Ok(None));
    let terminal = matches!(verdict, Verdict::Accept | Verdict::Pass)
        || marked_value(text)
            .ok()
            .flatten()
            .is_some_and(|v| field(&v, "decision") == "done");
    let check = terminal
        || explicit
        || !has_marker(text)
        || !rec.acceptance_result.is_empty()
        || rec.verification_repair_attempted;
    if !check {
        return verdict;
    }
    let format_error = match snapshot {
        Ok(Some(results)) => {
            let error = crate::protocol::validate_acceptance_results(&results).err();
            rec.acceptance_result = results;
            error
        }
        Ok(None) => None,
        Err(error) => {
            rec.acceptance_result.clear();
            Some(error)
        }
    };
    if rec.acceptance_result.iter().any(|result| {
        matches!(result.result.as_str(), "fail" | "unverified")
            || (result.result == "pass" && result.evidence.trim().is_empty())
    }) {
        return Verdict::Blocked {
            reason: "核对存在未通过、未验证或缺证据项".into(),
        };
    }
    let error = format_error.or_else(|| crate::jobs::task::completion_error(rec).map(str::to_string));
    if let Some(reason) = error {
        if rec.verification_repair_attempted {
            return Verdict::Blocked {
                reason: format!("核对格式已补报一轮，仍无完整结构化结果：{reason}"),
            };
        }
        rec.verification_repair_attempted = true;
        return Verdict::Continue {
            task: format!(
                "只补一轮核对格式，不重做已验证工作。{reason}。按原验收项逐条提供 \
                acceptance_result，每项固定为 text 原文、result（pass/fail/unverified）、\
                evidence 一句证据；没有实际证据必须写 unverified。\
                不设置人工点完成关口，但结构验收不可省略；仍缺结构化结果将 blocked。"
            ),
            checkpoint: Checkpoint {
                acceptance: "原核对项均有结构化判定和一句证据".into(),
                pending: vec!["补齐唯一一轮结构化核对".into()],
                ..rec.checkpoint.clone()
            },
        };
    }
    Verdict::Accept
}

pub(crate) fn has_marker(text: &str) -> bool {
    text.contains(MARK)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResultNotice {
    Guard {
        #[serde(default)]
        reason: Value,
    },
}

pub(crate) fn guard_reason(text: &str) -> Option<String> {
    let value = marked_value(text)
        .ok()
        .flatten()
        .or_else(|| serde_json::from_str(text).ok())?;
    let ResultNotice::Guard { reason } = serde_json::from_value(value).ok()?;
    Some(
        if let Some(reason) = reason.as_str().filter(|reason| !reason.trim().is_empty()) {
            reason.to_string()
        } else {
            "已忽略守卫结果（kind=guard）".into()
        },
    )
}

pub(crate) fn is_continuation(text: &str) -> bool {
    marked_value(text)
        .ok()
        .flatten()
        .is_some_and(|value| field(&value, "decision") == "continue")
}

pub(crate) fn is_task(text: &str) -> bool {
    marked_value(text)
        .ok()
        .flatten()
        .is_some_and(|value| field(&value, "kind") == "task")
}

pub(crate) fn is_short_conversation(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 8 || text.lines().count() != 1 {
        return false;
    }
    let action = [
        "改", "修", "建", "创建", "生成", "运行", "测试", "执行", "实现", "提交", "删除", "安装",
        "配置", "检查", "排查", "部署", "fix", "build", "run", "test",
    ];
    !action.iter().any(|cue| text.to_lowercase().contains(cue))
}

pub(crate) fn task_id(text: &str) -> Result<String, String> {
    Ok(marked_value(text)?
        .map(|value| field(&value, "task_id"))
        .unwrap_or_default())
}

pub(crate) fn question(text: &str) -> Result<Option<crate::protocol::TaskQuestion>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(value) = value.get("question").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let question: crate::protocol::TaskQuestion = serde_json::from_value(value.clone())
        .map_err(|error| format!("确认问题格式错误：{error}"))?;
    question.validate().map_err(str::to_string)?;
    Ok(Some(question))
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;

    #[test]
    fn confirmation_only_reads_structured_marker_not_body_numbers() {
        assert!(
            question("1. 推荐\n2. 其他\nRUMI_LOOP {\"decision\":\"blocked\"}")
                .unwrap()
                .is_none()
        );
        let parsed = question(r#"RUMI_LOOP {"decision":"blocked","question":{"prompt":"选范围","options":[{"id":"1","label":"仅桌面"}],"allow_input":true}}"#).unwrap().unwrap();
        assert_eq!(parsed.options[0].id, "1");
        assert!(parsed.id.is_empty());
        assert!(question(
            r#"RUMI_LOOP {"decision":"blocked","question":{"prompt":"","allow_input":true}}"#
        )
        .is_err());
    }
}

#[cfg(test)]
mod verification_tests {
    use super::*;
    use crate::jobs::task::TaskRecord;

    fn record() -> TaskRecord {
        TaskRecord {
            acceptance: vec!["修复已实施且回归通过".into()],
            ..Default::default()
        }
    }

    fn report(result: &str) -> String {
        format!(
            "全部都过了\nRUMI_LOOP {}",
            serde_json::json!({
                "decision": "continue", "task": "再确认一次",
                "acceptance_result": [{
                    "text": "修复已实施且回归通过",
                    "result": result,
                    "evidence": "fixture regression: 3 passed",
                }],
            })
        )
    }

    fn again() -> Verdict {
        Verdict::Continue {
            task: "再确认一次".into(),
            checkpoint: Checkpoint::default(),
        }
    }

    #[test]
    fn verification_prose_or_malformed_results_get_only_one_persisted_repair() {
        for text in [
            "全部验收都通过了",
            "已完成",
            "无遗留",
            "四项均过",
            "尚未完成，请确认",
            r#"RUMI_LOOP {"decision":"done","acceptance_result":42}"#,
            r#"RUMI_LOOP {"decision":"done","acceptance_result":[]}"#,
        ] {
            let mut rec = record();
            let verdict = review(&Input {
                failed: false,
                text,
                loop_on: true,
                task: true,
                review: false,
                source_status: None,
            });
            assert!(matches!(
                verification_verdict(&mut rec, text, verdict),
                Verdict::Continue { .. }
            ));
            assert!(rec.verification_repair_attempted);
            let mut restored: TaskRecord =
                serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
            assert!(matches!(
                verification_verdict(&mut restored, text, again()),
                Verdict::Blocked { .. }
            ));
        }
    }

    #[test]
    fn verification_unfinished_work_can_continue_before_reporting_results() {
        let mut rec = record();
        assert_eq!(
            verification_verdict(
                &mut rec,
                r#"RUMI_LOOP {"decision":"continue","task":"实现下一项"}"#,
                again(),
            ),
            again()
        );
        assert!(!rec.verification_repair_attempted);
    }

    #[test]
    fn verification_all_pass_stops_despite_prose_or_continue_and_reuses_plan_results() {
        let mut rec = record();
        assert_eq!(
            verification_verdict(&mut rec, &report("pass"), again()),
            Verdict::Accept
        );
        assert_eq!(
            verification_verdict(&mut rec, "还要再核对一次", again()),
            Verdict::Accept
        );
        rec.checkpoint.pending = vec!["旧检查点不是新增要求".into()];
        assert_eq!(
            verification_verdict(
                &mut rec,
                r#"RUMI_LOOP {"decision":"done"}"#,
                Verdict::Accept
            ),
            Verdict::Accept
        );
        rec.pending.push(Default::default());
        assert!(matches!(
            verification_verdict(&mut rec, &report("pass"), Verdict::Accept),
            Verdict::Blocked { .. }
        ));
    }

    #[test]
    fn verification_table_overrides_prose_and_declared_terminal_decision() {
        for prose in [
            "已完成",
            "无遗留",
            "四项均过",
            "等待用户确认",
            "需要你提供资料",
            "尚未完成，缺少工具",
        ] {
            for decision in ["done", "continue", "blocked", "handoff"] {
                let mut rec = record();
                let mut receipt = marked_value(&report("pass")).unwrap().unwrap();
                receipt["decision"] = serde_json::json!(decision);
                if decision == "blocked" {
                    receipt["reason"] = serde_json::json!("需要你提供资料");
                }
                let text = format!("{prose}\nRUMI_LOOP {receipt}\n{prose}");
                let verdict = review(&Input {
                    failed: false,
                    text: &text,
                    loop_on: true,
                    task: true,
                    review: false,
                    source_status: None,
                });
                assert_eq!(
                    field(&marked_value(&text).unwrap().unwrap(), "decision"),
                    decision,
                );
                if decision == "blocked" {
                    assert!(matches!(verdict, Verdict::Blocked { .. }), "{verdict:?}");
                }
                assert_eq!(
                    verification_verdict(&mut rec, &text, verdict),
                    Verdict::Accept,
                    "{prose}: {decision}",
                );
                assert!(!rec.verification_repair_attempted);
            }
        }
    }

    #[test]
    fn verification_all_pass_keeps_structured_questions_blocked() {
        let mut rec = record();
        let text = report("pass").replace(
            "\"decision\":\"continue\"",
            "\"decision\":\"blocked\",\"question\":{\"prompt\":\"选择范围\",\"allow_input\":true}",
        );
        assert!(matches!(
            verification_verdict(&mut rec, &text, Verdict::Accept),
            Verdict::Blocked { .. },
        ));
        assert_eq!(rec.acceptance_result[0].result, "pass");
    }

    #[test]
    fn verification_fail_unverified_or_missing_evidence_block_without_repair() {
        for result in ["fail", "unverified"] {
            let mut rec = record();
            assert!(matches!(
                verification_verdict(&mut rec, &report(result), again()),
                Verdict::Blocked { .. }
            ));
            assert_eq!(rec.acceptance_result[0].result, result);
            assert!(!rec.verification_repair_attempted);
        }
        let mut rec = record();
        let text = report("pass").replace("fixture regression: 3 passed", "");
        assert!(matches!(
            verification_verdict(&mut rec, &text, Verdict::Accept),
            Verdict::Blocked { .. }
        ));
    }

    #[test]
    fn verification_implementation_report_settles_in_the_same_round() {
        let mut rec = record();
        rec.checkpoint.evidence = vec!["fixture-validation.json".into()];
        let checkpoint = rec.checkpoint.clone();
        assert_eq!(
            verification_verdict(&mut rec, &report("pass"), Verdict::Accept),
            Verdict::Accept
        );
        assert_eq!(rec.checkpoint, checkpoint);
        assert!(!rec.verification_repair_attempted);
    }

    #[test]
    fn verification_skips_structured_gate_when_no_acceptance_items() {
        let mut rec = TaskRecord {
            title: "修复会话收尾".into(),
            goal: "原任务：\n修复会话收尾阻塞".into(),
            original_request: "修复会话收尾阻塞".into(),
            ..Default::default()
        };
        assert_eq!(
            verification_verdict(
                &mut rec,
                "RUMI_LOOP {\"decision\":\"done\"}",
                Verdict::Accept
            ),
            Verdict::Accept
        );
        assert!(rec.acceptance.is_empty());
        assert!(!rec.verification_repair_attempted);

        rec.acceptance.push("  ".into());
        assert_eq!(
            verification_verdict(
                &mut rec,
                "RUMI_LOOP {\"decision\":\"done\"}",
                Verdict::Accept
            ),
            Verdict::Accept
        );
        assert!(!rec.verification_repair_attempted);

        rec.pending.push(Default::default());
        assert!(matches!(
            verification_verdict(
                &mut rec,
                "RUMI_LOOP {\"decision\":\"done\"}",
                Verdict::Accept
            ),
            Verdict::Blocked { .. }
        ));
    }
}

pub(crate) fn review(input: &Input<'_>) -> Verdict {
    let value = marked_value(input.text).ok().flatten();
    let reason = value
        .as_ref()
        .map(|v| field(v, "reason"))
        .unwrap_or_default();
    let ask = if reason.is_empty() {
        public_text(input.text)
    } else {
        reason.clone()
    };
    if input.loop_on && !input.failed && !input.review && needs_user_input(&ask) {
        return Verdict::Blocked { reason: ask };
    }
    match marked(input.text) {
        Err(reason) => recover(&reason),
        Ok(Some(decision)) => {
            // 跑失败却写 done：不可当验收，走技术恢复（外部环境除外）。
            if input.failed && matches!(decision, Decision::Done) {
                let error = if reason.is_empty() {
                    public_text(input.text)
                } else {
                    reason.clone()
                };
                if external_blocker(&error) {
                    return Verdict::Blocked { reason: error };
                }
                return recover(&error);
            }
            if matches!(decision, Decision::Done) {
                if value
                    .as_ref()
                    .is_some_and(|value| value.get("acceptance_result").is_some())
                {
                    return Verdict::Accept;
                }
                let pending = value
                    .as_ref()
                    .and_then(|v| v.get("checkpoint"))
                    .and_then(|c| c.get("pending"))
                    .and_then(Value::as_array)
                    .filter(|pending| !pending.is_empty());
                if let Some(pending) = pending {
                    if let Some(task) = pending.first().and_then(Value::as_str) {
                        if !task.trim().is_empty() {
                            return Verdict::Continue {
                                task: task.to_string(),
                                checkpoint: checkpoint(input.text)
                                    .ok()
                                    .flatten()
                                    .unwrap_or_default(),
                            };
                        }
                    }
                    return if input.task {
                        verification_retry(&public_text(input.text))
                    } else {
                        Verdict::Blocked {
                            reason: public_text(input.text),
                        }
                    };
                }
                if input.loop_on && looks_incomplete(&public_text(input.text)) {
                    return if input.task {
                        verification_retry(&public_text(input.text))
                    } else {
                        Verdict::Blocked {
                            reason: public_text(input.text),
                        }
                    };
                }
                // The task gate checks each agreed acceptance item, not execution steps.
                return Verdict::Accept;
            }
            match decision {
                Decision::Continue { .. } | Decision::Handoff { .. } => {
                    settle_continue(decision, input, &reason)
                }
                Decision::Blocked {
                    reason: ref blocked_reason,
                } => {
                    let public = public_text(input.text);
                    if external_blocker(blocked_reason)
                        || external_blocker(&reason)
                        || external_blocker(&public)
                        || value.as_ref().is_some_and(|v| {
                            matches!(
                                field(v, "blocker_kind").as_str(),
                                "information" | "authorization" | "product" | "external"
                            )
                        })
                    {
                        apply(decision)
                    } else if value.as_ref().is_some_and(|v| {
                        matches!(
                            field(v, "blocker_kind").as_str(),
                            "verification" | "routine"
                        )
                    }) {
                        verification_retry(blocked_reason)
                    } else if value
                        .as_ref()
                        .is_some_and(|v| field(v, "blocker_kind") == "technical")
                        || technical_obstacle(blocked_reason)
                        || technical_obstacle(&reason)
                        || technical_obstacle(&public)
                    {
                        let error = if blocked_reason.trim().is_empty() {
                            if reason.is_empty() {
                                public
                            } else {
                                reason.clone()
                            }
                        } else {
                            blocked_reason.clone()
                        };
                        recover(&error)
                    } else {
                        apply(decision)
                    }
                }
                _ => apply(decision),
            }
        }
        Ok(None) => {
            let technical = (input.failed && (input.loop_on || has_marker(input.text)))
                || value
                    .as_ref()
                    .is_some_and(|v| field(v, "blocker_kind") == "technical")
                || technical_obstacle(&reason)
                || (value
                    .as_ref()
                    .is_some_and(|v| field(v, "decision") == "blocked")
                    && technical_obstacle(&public_text(input.text)));
            if technical {
                let error = if reason.is_empty() {
                    public_text(input.text)
                } else {
                    reason
                };
                if external_blocker(&error) || external_blocker(&public_text(input.text)) {
                    return Verdict::Blocked { reason: error };
                }
                return recover(&error);
            }
            if !input.loop_on {
                Verdict::Pass
            } else if input.failed || looks_incomplete(input.text) {
                apply(Decision::Continue {
                    task: String::new(),
                    checkpoint: Checkpoint::default(),
                })
            } else {
                Verdict::Accept
            }
        }
    }
}

/// 等人给新目标 / 无下一步的 continue 会在房间里重复自答；当成验收停掉。
/// 评审回流若再 handoff/continue「补查缺口」，也会连发近似回复，同样停掉。
fn settle_continue(decision: Decision, input: &Input<'_>, reason: &str) -> Verdict {
    if input.review {
        // 源任务已终态（卡住/失败/验收），评审不得再 continue/handoff 拉开新链。
        if input
            .source_status
            .is_some_and(|s| terminal_failure_status(s))
        {
            return match &decision {
                Decision::Blocked { reason } if !reason.trim().is_empty() => Verdict::Blocked {
                    reason: reason.clone(),
                },
                _ => Verdict::Accept,
            };
        }
        let step = match &decision {
            Decision::Continue { task, .. } | Decision::Handoff { task, .. } => task.trim(),
            _ => "",
        };
        if !step.is_empty() && is_review_followup_noise(step) {
            return Verdict::Accept;
        }
    }
    let Decision::Continue { task, checkpoint } = &decision else {
        return apply(decision);
    };
    let public = public_text(input.text);
    let fallback = "按原任务把没做完的做完。";
    let step = if task.trim().is_empty() {
        fallback.to_string()
    } else {
        task.trim().to_string()
    };
    if external_blocker(reason) || external_blocker(&public) || external_blocker(&step) {
        let why = [reason, public.as_str(), step.as_str()]
            .into_iter()
            .find(|s| external_blocker(s))
            .unwrap_or(reason);
        return Verdict::Blocked {
            reason: if why.trim().is_empty() {
                "外部环境未就绪，停止自动续派".into()
            } else {
                why.trim().to_string()
            },
        };
    }
    if is_idle_wait(&step) {
        return Verdict::Blocked {
            reason: format!("无新证据，只是等待既有任务回执：{step}"),
        };
    }
    if is_user_wait(&step) {
        return Verdict::Accept;
    }
    // 无具体下一步时，才用正文/reason 判断是不是在等人。
    if (task.trim().is_empty() || step == fallback)
        && (is_user_wait(&public) || is_user_wait(reason))
    {
        return Verdict::Accept;
    }
    // continue 必须写出下一步，或正文本身像未完成；否则只是空转复读。
    if task.trim().is_empty()
        && checkpoint == &Checkpoint::default()
        && !input.failed
        && !looks_incomplete(&public)
    {
        return Verdict::Accept;
    }
    // 正文已像答完，task 却只是确认/复述刚答内容 → 停，避免同文再发。
    if !input.failed
        && !looks_incomplete(&public)
        && checkpoint == &Checkpoint::default()
        && is_meta_restatement(&step)
    {
        return Verdict::Accept;
    }
    apply(decision)
}

/// 评审回流后编造的「补查 / 核对缺口 / 确认入口」类下一步；含「实现」字样也不算真改动。
pub(crate) fn is_review_followup_noise(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if is_review_gap_followup(text) {
        return true;
    }
    is_meta_restatement(text)
}

fn is_review_gap_followup(text: &str) -> bool {
    const CUES: &[&str] = &[
        "缺口",
        "补查",
        "再查",
        "继续核对",
        "工程入口",
        "实现缺口",
        "入口与实际",
        "定位真实",
        "真实 bridge",
        "真实实现",
        "真实入口",
        "实际实现",
        "实际入口",
        "Deno 工程",
        "Deno工程",
        "bridge/Deno",
        "bridge 与 Deno",
        "确认入口",
        "核对入口",
        "核对缺口",
        "确认缺口",
    ];
    CUES.iter().any(|cue| text.contains(cue))
}

/// 伪下一步：确认/复述/核对刚给出的答复，而不是改代码、跑测试等真动作。
pub(crate) fn is_meta_restatement(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if looks_like_work_step(text) {
        return false;
    }
    const PHRASES: &[&str] = &[
        "核对刚答",
        "核对刚才",
        "核对刚给",
        "核对回复",
        "核对答复",
        "整理回复",
        "整理答复",
        "整理刚才",
        "再说明一遍",
        "再说一遍",
        "再说明一次",
        "再次说明",
        "再讲一遍",
        "复述",
        "总结刚才",
        "总结回复",
        "总结答复",
    ];
    if PHRASES.iter().any(|cue| text.contains(cue)) {
        return true;
    }
    if text.contains("确认") {
        const OBJECTS: &[&str] = &[
            "能力范围",
            "角色能力",
            "职责边界",
            "工具边界",
            "能力边界",
            "职责范围",
            "工具范围",
            "已知工具",
            "工具与职责",
        ];
        if OBJECTS.iter().any(|object| text.contains(object)) {
            return true;
        }
    }
    false
}

fn looks_like_work_step(text: &str) -> bool {
    const WORK: &[&str] = &[
        "修改",
        "改文件",
        "改代码",
        "修复",
        "补测",
        "补测试",
        "跑测",
        "跑测试",
        "写测",
        "部署",
        "提交",
        "合并",
        "安装",
        "编译",
        "cargo",
        "查日志",
        "读文件",
        "读日志",
        "handoff",
        "交接",
        "实现",
        "落地",
    ];
    WORK.iter().any(|cue| text.contains(cue))
}

pub(crate) fn is_user_wait(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    const CUES: &[&str] = &[
        "等待新目标",
        "等待新任务",
        "等新目标",
        "等新任务",
        "等待用户",
        "等用户",
        "等候指示",
        "等待指示",
        "等待下一步指示",
        "没有待执行",
        "无待执行",
        "没有待办",
        "无待办",
        "没有待执行任务",
        "waiting for new",
        "waiting for user",
        "no pending task",
        "no pending work",
    ];
    let lower = text.to_lowercase();
    CUES.iter()
        .any(|cue| text.contains(cue) || lower.contains(&cue.to_lowercase()))
}

/// 结果在向人索要只有人能给的信息（登录态地址、凭据、决策）：
/// 自动续派换不出这些，直接停给人，不算技术障碍。
pub(crate) fn needs_user_input(text: &str) -> bool {
    const CUES: &[&str] = &[
        "需要用户提供",
        "需要你提供",
        "请用户提供",
        "请你提供",
        "请提供",
        "请发当前",
        "请发我",
        "请在已登录",
        "需要用户介入",
        "需要你介入",
        "需要用户发",
        "需用户提供",
        "未登录",
        "need you to provide",
        "please provide",
        "please send",
    ];
    let lower = text.to_lowercase();
    CUES.iter().any(|cue| lower.contains(&cue.to_lowercase()))
}

pub(crate) fn technical_obstacle(reason: &str) -> bool {
    if external_blocker(reason) {
        return false;
    }
    let lower = reason.to_lowercase();
    [
        "sessionid",
        "tool bridge",
        "工具桥",
        "工具回传",
        "工具等待",
        "tool-wait",
        "tool_wait",
        "超时",
        "timeout",
        "缺运行依赖",
        "缺依赖",
        "依赖缺失",
        "环境缺失",
        "预览环境",
        "缺少运行环境",
        "环境未就绪",
        "environment missing",
        "missing dependency",
        "执行者不在",
        "交接目标无效",
        "交接目标",
        "没上线",
        "未挂载",
        "未就绪",
    ]
    .iter()
    .any(|cue| lower.contains(cue))
}

/// 外人/外部环境才能解开的卡点：自动续派换不出，必须停给人或等环境恢复。
pub(crate) fn external_blocker(text: &str) -> bool {
    let lower = text.to_lowercase();
    if lower.contains("blocker_kind")
        && (lower.contains("\"external\"") || lower.contains("\"environment\""))
    {
        return true;
    }
    const CUES: &[&str] = &[
        "sandbox not running",
        "sandbox 未运行",
        "sandbox未运行",
        "sandbox 没运行",
        "sandbox没运行",
        "唤醒到 running",
        "唤醒 sandbox",
        "唤醒sandbox",
        "工作区的 sandbox",
        "云端 sandbox",
        "环境未运行",
        "需要人工唤醒",
        "等人唤醒",
        "外部依赖未就绪",
        "外部 blocker",
    ];
    CUES.iter().any(|cue| lower.contains(&cue.to_lowercase()))
}

/// 下一步只是干等已派任务/结果回来，没有新动作 → 不得当成有效 continue。
pub(crate) fn is_idle_wait(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || looks_like_work_step(text) {
        return false;
    }
    const CUES: &[&str] = &[
        "等待已发出",
        "等待已派",
        "等待返回",
        "等待回收",
        "等回收",
        "等待结果返回",
        "等待任务返回",
        "等任务返回",
        "等待回执",
        "等回执",
        "waiting for result",
        "waiting for return",
        "wait for result",
        "wait for return",
    ];
    let lower = text.to_lowercase();
    if CUES
        .iter()
        .any(|cue| text.contains(cue) || lower.contains(&cue.to_lowercase()))
    {
        return true;
    }
    let waiting = text.contains("等待") || text.starts_with('等');
    let returning = text.contains("返回") || text.contains("回收") || text.contains("回执");
    waiting && returning
}

/// task_result 评审信封上的源阶段（blocked/error/done…）。
pub(crate) fn task_result_status(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    if value.get("event")?.as_str()? != "task_result" {
        return None;
    }
    let status = value.get("status")?.as_str()?.trim();
    if status.is_empty() {
        None
    } else {
        Some(status.to_string())
    }
}

fn terminal_failure_status(status: &str) -> bool {
    matches!(
        status,
        "blocked" | "error" | "accepted" | "cleared" | "cancelled" | "canceled" | "stopped"
    )
}

pub(crate) fn verification_retry(reason: &str) -> Verdict {
    Verdict::Continue {
        task: format!(
            "按原目标继续实施并自主核验，不设置人工验收关口。当前未满足项：{reason}。\
            恢复原任务的成功标准，补齐实际验证及逐条 acceptance_result；\
            未通过则修复后复验，不得将缺项或无证据标为 pass，也不得等待用户确认完成。\
            若确实缺少无法自行取得的必要信息、新增授权或必须由用户决定的实质取舍，\
            写清具体缺项并 blocked，不按选项数量推断授权。"
        ),
        checkpoint: Checkpoint::default(),
    }
}

fn recover(reason: &str) -> Verdict {
    if external_blocker(reason) {
        return Verdict::Blocked {
            reason: reason.trim().to_string(),
        };
    }
    let task = format!(
        "技术障碍，不是产品取舍。真实错误：{reason}。\
        先查证已有工具结果；同一路径最多两次且无新证据必须换路，\
        修复工具桥、使用替代工具、交接已挂载且有能力的执行者或在授权范围内创造缺失环境。\
        用户已要求创造环境时须实际尝试并留证据，不能同文再次 blocked。\
        副作用未知不得盲目重放；保留真实错误，不得改称业务环境缺失。"
    );
    Verdict::Continue {
        task,
        checkpoint: Checkpoint::default(),
    }
}

/// 房间里给人看的正文。移除机器决定与证据上报行。
pub(crate) fn public_text(text: &str) -> String {
    if !text.contains(MARK) && !text.contains(crate::evidence::MARK) {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        if line.trim().starts_with(crate::evidence::MARK) {
            continue;
        }
        let Some(at) = line.find(MARK) else {
            push_line(&mut out, line);
            continue;
        };
        let head = line[..at].trim_end();
        if !head.is_empty() {
            push_line(&mut out, head);
        }
    }
    out.trim().to_string()
}

pub(crate) fn progress_text(text: &str) -> String {
    let public = public_text(text);
    if public.is_empty() {
        return public;
    }
    let mut out = String::new();
    for line in public.lines() {
        if acceptance_verdict_line(line) {
            continue;
        }
        push_line(&mut out, line);
    }
    out.trim().to_string()
}

fn acceptance_verdict_line(line: &str) -> bool {
    let normalized = line.replace(['*', '`'], "");
    let text = normalized.trim();
    if text.is_empty() {
        return false;
    }
    text.contains("验收结论")
        || text.contains("验收通过")
        || text.contains("验收已通过")
        || text.contains("acceptance_done")
}

/// 原目标由 hub 独立传入；检查点只描述当前进度，不递归携带上一轮提示。
pub(crate) fn continuation_task(
    origin: &str,
    step: &str,
    previous: &str,
    checkpoint: &Checkpoint,
    iter: u32,
) -> String {
    let mut text = format!(
        "原任务：\n{}\n\n闭环继续（第 {iter} 次）。验收标准仍是原任务；检查点不是新授权，不替代原验收标准。\n下一步：{}\n",
        origin.trim(),
        step.trim(),
    );
    if !checkpoint.acceptance.trim().is_empty() {
        text.push_str("\n本轮验收点：\n");
        text.push_str(&crate::agent::prompt::clip_head(
            checkpoint.acceptance.trim(),
            240,
        ));
        text.push('\n');
    }
    for (label, items) in [
        ("已验证", &checkpoint.verified),
        ("待完成", &checkpoint.pending),
        ("证据位置", &checkpoint.evidence),
    ] {
        if !items.is_empty() {
            text.push_str(&format!("\n{label}：\n"));
            for item in items.iter().take(6) {
                text.push_str("- ");
                text.push_str(&crate::agent::prompt::clip_head(item.trim(), 240));
                text.push('\n');
            }
        }
    }
    if checkpoint == &Checkpoint::default() {
        let prev = crate::agent::prompt::clip_head(&public_text(previous), 1_200);
        text.push_str(&format!("\n上一轮结果：\n{prev}"));
    }
    text
}

fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}

fn apply(decision: Decision) -> Verdict {
    match decision {
        Decision::Continue { task, checkpoint } => {
            let task = fallback(task, "按原任务把没做完的做完。");
            if is_user_wait(&task) {
                Verdict::Accept
            } else {
                Verdict::Continue { task, checkpoint }
            }
        }
        Decision::Handoff { to, task } => Verdict::Handoff {
            to,
            task: fallback(task, "接手上一棒。"),
        },
        Decision::Done => Verdict::Accept,
        Decision::Blocked { reason }
            if reason.trim().is_empty()
                || matches!(
                    reason.trim(),
                    "需要人处理" | "环境缺失" | "blocked" | "卡住了" | "需要授权"
                ) =>
        {
            recover("blocked 没有具体产品决策；请先查证并换路，确需选择时写明缺失的决策")
        }
        Decision::Blocked { reason } => Verdict::Blocked { reason },
    }
}

fn fallback(text: String, default: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        default.to_string()
    } else {
        text.to_string()
    }
}

fn looks_incomplete(text: &str) -> bool {
    const CUES: &[&str] = &[
        "未完成",
        "未验收",
        "没有做完",
        "还没做完",
        "待继续",
        "INCOMPLETE",
    ];
    let upper = text.to_uppercase();
    CUES.iter()
        .any(|cue| text.contains(cue) || upper.contains(&cue.to_uppercase()))
}

fn marked_value(text: &str) -> Result<Option<Value>, String> {
    let Some(at) = text.rfind(MARK) else {
        return Ok(None);
    };
    let rest = text[at + MARK.len()..].trim_start();
    let rest = rest.trim_start_matches([':', ' ']);
    if !rest.starts_with('{') {
        return Err("闭环决定解析不了".into());
    }
    let mut de = serde_json::Deserializer::from_str(rest);
    let value = Value::deserialize(&mut de).map_err(|_| "闭环决定解析不了".to_string())?;
    Ok(Some(value))
}

fn marked(text: &str) -> Result<Option<Decision>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let decision = value
        .get("decision")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let task = field(&value, "task");
    let to = field(&value, "to");
    let reason = field(&value, "reason");
    match decision {
        "continue" => {
            let checkpoint = match value.get("checkpoint") {
                Some(value) => serde_json::from_value(value.clone())
                    .map_err(|_| "闭环检查点解析不了".to_string())?,
                None => Checkpoint::default(),
            };
            Ok(Some(Decision::Continue { task, checkpoint }))
        }
        "handoff" if to.is_empty() => Err("交接没有目标".into()),
        "handoff" => Ok(Some(Decision::Handoff { to, task })),
        "done" => Ok(Some(Decision::Done)),
        "blocked" => Ok(Some(Decision::Blocked { reason })),
        _ => Err("闭环决定不认识".into()),
    }
}

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_guard_is_independent_of_notice_wording() {
        assert_eq!(
            guard_reason(r#"{"kind":"guard","reason":"重复派发"}"#),
            Some("重复派发".into())
        );
        assert_eq!(
            guard_reason("通知\nRUMI_LOOP {\"kind\":\"guard\",\"reason\":\"链路已处理\"}"),
            Some("链路已处理".into())
        );
        assert!(guard_reason(r#"{"kind":"guard"}"#).is_some());
        assert!(guard_reason(r#"{"kind":"guard","reason":17}"#).is_some());
    }

    #[test]
    fn guard_like_prose_and_malformed_metadata_are_not_guards() {
        assert_eq!(guard_reason("同一链路不重复调用 agent"), None);
        assert_eq!(guard_reason(r#"{"kind":"task","reason":"重复派发"}"#), None);
        assert_eq!(guard_reason(r#"{"kind":"guard""#), None);
        assert_eq!(guard_reason("RUMI_LOOP {\"decision\":\"done\"}"), None);
    }

    fn input(text: &str, loop_on: bool, failed: bool) -> Input<'_> {
        Input {
            failed,
            text,
            loop_on,
            task: true,
            review: false,
            source_status: None,
        }
    }

    #[test]
    fn itemized_acceptance_is_checked_by_task_gate_not_checkpoint_or_step_prose() {
        let text = r#"部分步骤失败或未完成。
RUMI_LOOP {"decision":"done","acceptance_result":[{"text":"check","result":"pass","evidence":"file:42"}],"checkpoint":{"pending":["旧步骤"]}}"#;
        assert_eq!(review(&input(text, true, false)), Verdict::Accept);
        assert_ne!(review(&input(text, true, true)), Verdict::Accept);
        let results = acceptance_result(text).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].text, "check");
        assert!(
            acceptance_result(r#"RUMI_LOOP {"decision":"done","acceptance_result":42}"#).is_err()
        );
        assert!(acceptance_result(r#"RUMI_LOOP {"decision":"done"}"#)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn iteration_total_is_positive_and_immutable_after_first_round() {
        let plan = |total| {
            format!(
                r#"RUMI_LOOP {{"decision":"continue","task":"实施","iteration":{{"total":{total}}}}}"#
            )
        };
        assert_eq!(planned_total(&plan(40), 1, None), Ok(Some(40)));
        assert_eq!(planned_total(&plan(40), 5, Some(40)), Ok(Some(40)));
        assert_eq!(
            planned_total(r#"RUMI_LOOP {"decision":"continue"}"#, 5, Some(40)),
            Ok(Some(40))
        );
        for total in [0, 39, 41] {
            assert!(planned_total(&plan(total), 5, Some(40)).is_err());
        }
        assert!(planned_total(&plan(0), 1, None).is_err());
        assert!(planned_total(&plan(40), 2, None).is_err());
        for invalid in [
            "null",
            r#"{"total":-1}"#,
            r#"{"total":"6"}"#,
            r#"{"total":1.5}"#,
        ] {
            assert!(planned_total(
                &format!("RUMI_LOOP {{\"decision\":\"continue\",\"iteration\":{invalid}}}"),
                1,
                None
            )
            .is_err());
        }
        // Malformed decisions still use the existing technical recovery path.
        assert_eq!(
            planned_total("RUMI_LOOP invalid", 2, Some(40)),
            Ok(Some(40))
        );
    }

    #[test]
    fn continuation_preserves_checkpoint_and_never_accepts_unfinished_work() {
        let text = r#"未完成
RUMI_LOOP {"decision":"continue","task":"实施下一片","checkpoint":{"acceptance":"验证下一片","pending":["未完成"],"evidence":["check.json"]}}"#;
        let mut planned = input(text, true, false);
        assert!(matches!(review(&planned), Verdict::Continue { .. }));
        assert_eq!(checkpoint(text).unwrap().unwrap().evidence, ["check.json"]);
        assert!(
            checkpoint(r#"RUMI_LOOP {"decision":"continue","checkpoint":{"evidence":42}}"#)
                .is_err()
        );
        planned.text = r#"RUMI_LOOP {"decision":"done"}"#;
        assert_eq!(review(&planned), Verdict::Accept);
        planned.text = r#"RUMI_LOOP {"decision":"done","acceptance_done":true}"#;
        assert_eq!(review(&planned), Verdict::Accept);
    }

    fn review_input<'a>(text: &'a str) -> Input<'a> {
        Input {
            failed: false,
            text,
            loop_on: true,
            task: false,
            review: true,
            source_status: None,
        }
    }

    fn review_of<'a>(text: &'a str, status: &'a str) -> Input<'a> {
        Input {
            failed: false,
            text,
            loop_on: true,
            task: false,
            review: true,
            source_status: Some(status),
        }
    }

    #[test]
    fn asking_the_user_for_info_blocks_instead_of_auto_continuing() {
        for reason in [
            "预览渲染超时；需要用户提供已登录的列表页预览地址",
            "直开浏览器未登录，请发当前列表页的预览地址",
        ] {
            let text = format!("未完成\nRUMI_LOOP {{\"decision\":\"blocked\",\"blocker_kind\":\"technical\",\"reason\":{}}}",
                serde_json::to_string(reason).unwrap());
            assert!(
                matches!(review(&input(&text, true, false)), Verdict::Blocked { .. }),
                "{text}"
            );
        }
    }

    #[test]
    fn unfinished_verification_continues_without_human_acceptance() {
        for text in [
            r#"未验收，仍需回归测试。
RUMI_LOOP {"decision":"done"}"#,
            r#"RUMI_LOOP {"decision":"done","checkpoint":{"pending":[null]}}"#,
            r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"verification","reason":"等待人工验收"}"#,
            r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"routine","reason":"只有一条已授权实施路径，等待确认"}"#,
        ] {
            let Verdict::Continue { task, .. } = review(&input(text, true, false)) else {
                panic!("self-verification must continue: {text}");
            };
            assert!(task.contains("自主核验"));
            assert!(task.contains("不得等待用户确认完成"));
        }
    }

    #[test]
    fn single_option_does_not_bypass_missing_information_or_authorization() {
        for (kind, reason) in [
            ("authorization", "缺生产环境删除权限"),
            ("authorization", "预览环境缺失，安装需新增授权"),
            ("information", "请提供无法自行取得的复现地址"),
            ("product", "请决定是否扩大到核心模块"),
        ] {
            let text = serde_json::json!({
                "decision": "blocked",
                "blocker_kind": kind,
                "reason": reason,
                "question": {
                    "prompt": reason,
                    "options": [{"id": "1", "label": "提供所需条件"}],
                    "allow_input": true,
                },
            });
            let text = format!("RUMI_LOOP {text}");
            assert!(matches!(
                review(&input(&text, true, false)),
                Verdict::Blocked { .. }
            ));
            assert_eq!(question(&text).unwrap().unwrap().options.len(), 1);
        }
    }

    #[test]
    fn technical_blockers_reroute_even_without_a_loop() {
        for reason in [
            "Missing sessionId in session.tools.handlePendingToolCall",
            "运行期工具等待超时",
            "AIDE 预览环境缺失",
            "缺运行依赖",
        ] {
            let text = format!(
                "未完成\nRUMI_LOOP {{\"decision\":\"blocked\",\"reason\":{}}}",
                serde_json::to_string(reason).unwrap()
            );
            let Verdict::Continue { task, .. } = review(&input(&text, false, false)) else {
                panic!("technical blocked must reroute: {text}");
            };
            assert!(task.contains(reason));
            assert!(task.contains("两次") && task.contains("创造缺失环境"));
        }
        let text = "未完成\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"缺预览入口\"}";
        assert!(matches!(
            review(&input(text, false, false)),
            Verdict::Blocked { .. }
        ));
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"technical","reason":"启动器失败"}"#,
                false,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"product","reason":"请决定只改桌面还是同时改核心；推荐只改桌面"}"#,
                false,
                false
            )),
            Verdict::Blocked {
                reason: "请决定只改桌面还是同时改核心；推荐只改桌面".into()
            }
        );
        assert!(matches!(
            review(&input(r#"RUMI_LOOP {"decision":"blocked"}"#, true, false)),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(r#"RUMI_LOOP {"decision":"done"}"#, true, true)),
            Verdict::Continue { .. }
        ));
    }
    #[test]
    fn task_kind_is_explicit_and_does_not_confuse_task_text_with_the_kind() {
        assert!(is_task(
            "结果\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}"
        ));
        assert!(!is_task(
            "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"task\"}"
        ));
        assert!(!is_task(
            "RUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}\n\
             RUMI_LOOP {\"decision\":\"done\"}"
        ));
        assert!(!is_task("RUMI_LOOP invalid"));
    }

    #[test]
    fn missing_acceptance_flag_never_injects_a_continue_task() {
        let verdict = review(&input(
            r#"RUMI_LOOP {"decision":"done","kind":"task"}"#,
            false,
            false,
        ));
        assert_eq!(verdict, Verdict::Accept);
        assert!(!matches!(verdict, Verdict::Continue { task, .. } if task.contains("补齐验收")));
    }

    #[test]
    fn short_chat_is_not_execution_but_short_action_is() {
        assert!(is_short_conversation("yo"));
        assert!(is_short_conversation("你是谁？"));
        assert!(!is_short_conversation("修复bug"));
        assert!(!is_short_conversation("运行测试"));
        assert!(!is_short_conversation("查日志后修复"));
    }

    #[test]
    fn marker_continue_and_handoff() {
        let go = r#"先改了一半。
RUMI_LOOP {"decision":"continue","task":"补上验收","reason":"还没跑测试"}"#;
        assert_eq!(
            review(&input(go, false, false)),
            Verdict::Continue {
                task: "补上验收".into(),
                checkpoint: Checkpoint::default(),
            }
        );
        assert!(public_text(go).contains("先改了一半"));
        assert!(!public_text(go).contains(MARK));
        assert_eq!(public_text(" @保持空格"), " @保持空格");

        let hand = r#"RUMI_LOOP {"decision":"handoff","to":"scribe","task":"把结论写进房间"}"#;
        assert_eq!(
            review(&input(hand, true, false)),
            Verdict::Handoff {
                to: "scribe".into(),
                task: "把结论写进房间".into()
            }
        );

        let again = r#"RUMI_LOOP {"decision":"continue","task":"再试一次"}"#;
        assert_eq!(
            review(&input(again, true, false)),
            Verdict::Continue {
                task: "再试一次".into(),
                checkpoint: Checkpoint::default(),
            }
        );
        assert!(matches!(
            review(&input(r#"RUMI_LOOP {"decision":"continue"}"#, true, true)),
            Verdict::Continue { .. }
        ));
    }

    #[test]
    fn progress_text_removes_acceptance_verdict_lines_for_non_done_stages() {
        let sample =
            "原因与修正已记录。\n**验收结论：通过。**\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"应用新门禁\"}";
        let cleaned = progress_text(sample);
        assert!(cleaned.contains("原因与修正已记录"));
        assert!(!cleaned.contains("验收结论"));
        assert!(!cleaned.contains("通过"));
    }

    #[test]
    fn idle_wait_continue_is_accepted_instead_of_respawning() {
        assert_eq!(
            review(&input(
                "已清空当前任务上下文；这里没有待执行任务。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"等待新目标\",\"reason\":\"当前无待办任务，已清空上下文\"}", true, false,)),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "明白。后续只描述事实。\nRUMI_LOOP {\"decision\":\"continue\",\"reason\":\"按事实表述，避免自我重复\"}", true, false,)),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "已理解，等待新目标。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"按原任务把没做完的做完。\"}", true, false,)),
            Verdict::Accept
        );
        // 仍有明确下一步时继续。
        assert_eq!(
            review(&input(
                "改了一半\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}",
                true,
                false,
            )),
            Verdict::Continue {
                task: "补测试".into(),
                checkpoint: Checkpoint::default(),
            }
        );
    }

    #[test]
    fn meta_restatement_continue_is_accepted_after_complete_answer() {
        let sample = "我这里看到的 max-bridge 角色说明，当前它的“工具/能力边界”主要是：\n\n- MaxIOT MCP 服务与 Deno 工程维护\n- MCP 工具相关：查询迭代列表、接口工具\n\n它不处理：\n- 餐厅模板\n\n也就是说，当前能确认的范围是“MCP + Deno + bridge”。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"确认 max-bridge 角色能力范围\",\"reason\":\"根据当前挂载角色的 duty 说明总结工具边界\"}";
        assert_eq!(review(&input(sample, true, false)), Verdict::Accept);
        assert_eq!(
            review(&input(
                "已列出边界。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"核对刚才回复并再说明一遍\"}", true, false,)),
            Verdict::Accept
        );
        // 真动作的下一步不拦。
        assert_eq!(
            review(&input(
                "边界清楚了。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"确认能力范围后修改 bridge 入口\"}", true, false,)),
            Verdict::Continue {
                task: "确认能力范围后修改 bridge 入口".into(),
                checkpoint: Checkpoint::default(),
            }
        );
        assert_eq!(
            review(&input(
                "还没跑测试\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}",
                true,
                false,
            )),
            Verdict::Continue {
                task: "补测试".into(),
                checkpoint: Checkpoint::default(),
            }
        );
    }

    #[test]
    fn review_of_blocked_source_cannot_continue_or_handoff() {
        let cont = "未完成\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"等待已发出的单轮复测任务返回并回收三项结果\",\"reason\":\"超时/排队\"}";
        assert_eq!(review(&review_of(cont, "blocked")), Verdict::Accept);
        assert_eq!(
            review(&review_of(
                "失败\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"verify\"}",
                "error"
            )),
            Verdict::Accept
        );
        assert!(matches!(
            review(&review_of(
                "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}",
                "done"
            )),
            Verdict::Continue { .. }
        ));
    }

    #[test]
    fn idle_wait_and_external_blocker_stop_continue() {
        let wait = "未完成\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"等待已发出的单轮复测任务返回并回收三项结果\",\"reason\":\"排队中\"}";
        assert!(matches!(
            review(&input(wait, true, false)),
            Verdict::Blocked { .. }
        ));

        let sandbox = "卡在环境\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"再试一次 send\",\"reason\":\"AIDE sandbox not running\"}";
        assert!(matches!(
            review(&input(sandbox, true, false)),
            Verdict::Blocked { reason } if reason.to_lowercase().contains("sandbox")
        ));

        let blocked = r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"external","reason":"sandbox not running，请唤醒后再试"}"#;
        assert_eq!(
            review(&input(blocked, true, false)),
            Verdict::Blocked {
                reason: "sandbox not running，请唤醒后再试".into()
            }
        );

        assert_eq!(
            review(&input("失败：sandbox not running", true, true)),
            Verdict::Blocked {
                reason: "失败：sandbox not running".into()
            }
        );
    }

    #[test]
    fn review_gap_followup_handoff_or_continue_is_accepted() {
        let handoff = "已交接给 max-bridge，继续核对 MaxIOT bridge 与 Deno 工程入口。\nRUMI_LOOP {\"decision\":\"handoff\",\"task\":\"确认 MaxIOT bridge/Deno 工程入口与实际实现缺口\",\"to\":\"max-bridge\",\"reason\":\"上一轮已确认 tool 清单，下一步定位真实入口\"}";
        assert_eq!(review(&review_input(handoff)), Verdict::Accept);
        let cont =
            "需要再查。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补查 Deno 工程入口缺口\"}";
        assert_eq!(review(&review_input(cont)), Verdict::Accept);
        // 非评审链路：同类 handoff 仍放行（由编排决定）。
        assert_eq!(
            review(&input(handoff, true, false)),
            Verdict::Handoff {
                to: "max-bridge".into(),
                task: "确认 MaxIOT bridge/Deno 工程入口与实际实现缺口".into(),
            }
        );
        // 评审里真实验收续派仍放行。
        assert_eq!(
            review(&review_input(
                "needs verification\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"verify\"}"
            )),
            Verdict::Handoff {
                to: "coder".into(),
                task: "verify".into(),
            }
        );
        assert_eq!(
            review(&review_input(
                "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}"
            )),
            Verdict::Continue {
                task: "check evidence".into(),
                checkpoint: Checkpoint::default(),
            }
        );
    }

    #[test]
    fn done_blocked_and_unmarked_cases() {
        assert_eq!(
            review(&input(
                "改好了\nRUMI_LOOP {\"decision\":\"done\"}",
                false,
                false
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "未完成，但是\nRUMI_LOOP {\"decision\":\"done\",\"reason\":\"其实好了\"}",
                false,
                false
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","reason":"缺生产库权限"}"#,
                false,
                false
            )),
            Verdict::Blocked {
                reason: "缺生产库权限".into()
            }
        );
        assert_eq!(review(&input("改好了", true, false)), Verdict::Accept);
        assert_eq!(review(&input("改好了", false, false)), Verdict::Pass);
        assert!(matches!(
            review(&input("编译失败", true, true)),
            Verdict::Continue { .. }
        ));
        assert_eq!(review(&input("编译失败", false, true)), Verdict::Pass);
        assert!(matches!(
            review(&input("登录还没做完", true, false)),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input("RUMI_LOOP 不是 json", true, false)),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"handoff","task":"写一下"}"#,
                true,
                false
            )),
            Verdict::Continue { .. }
        ));
    }

    #[test]
    fn continuation_keeps_the_original_task() {
        let text = continuation_task(
            "修登录",
            "补测试",
            "改了一半\nRUMI_LOOP {\"decision\":\"continue\"}",
            &Checkpoint::default(),
            2,
        );
        assert!(text.contains("原任务：\n修登录"), "{text}");
        assert!(text.contains("第 2 次"), "{text}");
        assert!(text.contains("补测试"), "{text}");
        assert!(text.contains("改了一半"), "{text}");
        assert!(!text.contains(MARK), "{text}");
    }

    #[test]
    fn checkpoint_is_optional_bounded_and_invalid_shapes_block() {
        let text = r#"RUMI_LOOP {"decision":"continue","task":"远端复验","checkpoint":{"acceptance":"远端读回与已验证产物一致","verified":["本地测试通过"],"pending":["远端读回"],"evidence":["run/42.json"]}}"#;
        let Verdict::Continue { task, checkpoint } = review(&input(text, true, false)) else {
            panic!("expected continuation");
        };
        let next = continuation_task("原成功标准", &task, "不复制长结果", &checkpoint, 2);
        assert!(
            next.contains("本轮验收点：\n远端读回与已验证产物一致"),
            "{next}"
        );
        assert!(next.contains("已验证：\n- 本地测试通过"), "{next}");
        assert!(next.contains("待完成：\n- 远端读回"), "{next}");
        assert!(next.contains("证据位置：\n- run/42.json"), "{next}");
        assert!(!next.contains("不复制长结果"), "{next}");
        assert!(!next.contains("上一轮结果"), "{next}");

        let checkpoint = Checkpoint {
            acceptance: "验".repeat(300),
            evidence: (0..10).map(|_| "x".repeat(300)).collect(),
            ..Checkpoint::default()
        };
        let bounded = continuation_task("目标", "继续", "", &checkpoint, 3);
        assert_eq!(bounded.matches("- ").count(), 6);
        assert!(!bounded.contains(&"x".repeat(241)), "{bounded}");
        assert!(!bounded.contains(&"验".repeat(241)), "{bounded}");

        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"continue","checkpoint":{"verified":"并非数组"}}"#,
                true,
                false,
            )),
            Verdict::Continue { .. }
        ));
    }
}
