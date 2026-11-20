//! 任务闭环。copilot 一轮结束只是材料，不是验收。
//!
//! hub 在终态之后读结果里的最后一条机器决定，再追加到原来的 `log/jobs`。
//! 不另开账本，也不靠房间外面的人重发。
//!
//! 契约（框架提示，不写进某个 agent 的职责文件）：
//!
//! ```text
//! RUMI_LOOP {"kind":"task","decision":"continue|handoff|done|blocked","task":"...","to":"...","reason":"..."}
//! ```
//!
//! - `done` 验收，任务结束。
//!   - 必须带 `kind:"task"`，且正文要有可见、非空泛的结论。
//! - `continue` 同一条链再开一个 Job，迭代加一。
//! - `handoff` 把 `task` 交给 `to`，房间留「从 X 收到：…」。
//! - `blocked` 停下，把卡点告诉人。
//!
//! 开了闭环却没有这一行时：失败，或正文像没做完，就继续；否则当作验收。
//! 没开闭环又没有这一行，保持原来的 done / error。
//! 停（`已停止`）和断线取消不进这里。继续到 `max` 次仍要继续，就改成卡住。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MARK: &str = "RUMI_LOOP";
pub(crate) const DEFAULT_MAX: u32 = 4;
pub(crate) const MAX_CAP: u32 = 32;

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
    pub iter: u32,
    pub max: u32,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct ConfirmationFulfillment {
    pub task_id: String,
    pub question_id: String,
    pub version: String,
    pub choice: Option<String>,
    pub text: String,
    pub evidence: String,
}

pub(crate) fn clamp_max(n: u32) -> u32 {
    n.clamp(1, MAX_CAP)
}

pub(crate) fn has_marker(text: &str) -> bool {
    text.contains(MARK)
}

pub(crate) fn progress_query_reference(text: &str) -> Option<&str> {
    let text = text
        .trim()
        .trim_end_matches(['?', '？', '。', '!', '！'])
        .trim();
    if text.chars().count() > 120 || text.contains(['\n', '\r', '，', ',', '；', ';']) {
        return None;
    }
    let reference = [
        "现在怎么样了",
        "怎么样了",
        "怎么样",
        "进度如何了",
        "进度如何",
        "进度怎样",
        "到哪一步了",
        "完成了吗",
        "做完了吗",
        "什么进度",
        "的进度",
    ]
    .into_iter()
    .find_map(|suffix| text.strip_suffix(suffix))?
    .trim()
    .trim_end_matches('的')
    .trim();
    let reference = reference.strip_prefix("任务 ").unwrap_or(reference).trim();
    let reference = reference
        .trim_matches(['`', '"', '「', '」', '“', '”'])
        .trim();
    (!reference.is_empty()).then_some(reference)
}

pub(crate) fn progress_text(text: &str) -> String {
    let public = public_text(text);
    public
        .lines()
        .filter(|line| {
            let normalized = line.replace(['*', '`'], "");
            !["验收结论", "验收通过", "验收已通过", "acceptance_done"]
                .iter()
                .any(|verdict| normalized.contains(verdict))
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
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

pub(crate) fn is_task(text: &str) -> bool {
    marked_value(text)
        .ok()
        .flatten()
        .is_some_and(|value| field(&value, "kind") == "task")
}

pub(crate) fn task_id(text: &str) -> Result<String, String> {
    Ok(marked_value(text)?
        .map(|value| field(&value, "task_id"))
        .unwrap_or_default())
}

pub(crate) fn aide_wait_request(
    text: &str,
) -> Result<Option<(super::aide_poll::Request, Value)>, String> {
    let Some(marker) = marked_value(text)? else {
        return Ok(None);
    };
    if field(&marker, "decision") != "continue" || field(&marker, "kind") != "task" {
        return Ok(None);
    }
    let Some(request) = marker.get("aide_wait") else {
        return Ok(None);
    };
    Ok(Some((
        super::aide_poll::Request::parse(request.clone())?,
        marker,
    )))
}

pub(crate) fn question(text: &str) -> Result<Option<crate::protocol::TaskQuestion>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(value) = value.get("question").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let question: crate::protocol::TaskQuestion = serde_json::from_value(value.clone())
        .map_err(|error| format!("确认问题解析失败：{error}"))?;
    question.validate().map_err(str::to_string)?;
    Ok(Some(question))
}

pub(crate) fn answers_confirmation(text: &str) -> Result<Option<ConfirmationFulfillment>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(value) = value
        .get("answers_confirmation")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let payload: ConfirmationFulfillment = serde_json::from_value(value.clone())
        .map_err(|error| format!("answers_confirmation 解析失败：{error}"))?;
    if payload.task_id.trim().is_empty()
        || payload.question_id.trim().is_empty()
        || payload.version.trim().is_empty()
        || payload.evidence.trim().is_empty()
    {
        return Err("answers_confirmation 缺少 task_id/question_id/version/evidence".into());
    }
    Ok(Some(payload))
}

/// 完成标记里的 acceptance_result：兑现原确认前用来校验兑现方自身验收。
pub(crate) fn acceptance_results(
    text: &str,
) -> Result<Option<Vec<crate::protocol::AcceptanceResult>>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(results) = value.get("acceptance_result").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let results: Vec<crate::protocol::AcceptanceResult> =
        serde_json::from_value(results.clone())
            .map_err(|error| format!("验收回报解析失败：{error}"))?;
    crate::protocol::validate_acceptance_results(&results)?;
    Ok(Some(results))
}

pub(crate) fn resume_task(job: &crate::jobs::JobRecord, update: &str) -> String {
    format!(
        "未完成 task（{}）：\n{}\n\n上次结果或卡点：\n{}\n\n来自 {} 的新消息：\n{}\n\n\
         优先重评这项未完成任务。新消息是条件更新，不代表已经验收。\
         先确认它是否补齐卡点；条件具备就继续执行并按原任务验收，\
         仍缺条件或新消息与任务无关则保持 blocked，不盲目重跑，不把新消息的答复当作原任务验收。\
         用户明确停止或改方向时遵从当前消息。原验收标准不能被摘要或本次答复替代。",
        job.id,
        crate::agent::prompt::clip_head(&job.task, 6_000),
        crate::agent::prompt::clip_head(&job.result, 1_200),
        job.from,
        update,
    )
}

pub(crate) fn review(input: &Input<'_>) -> Verdict {
    let max = clamp_max(input.max);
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
            if let Some(tool) = legacy_aide_tool_in_decision(&decision) {
                return recover(&format!(
                    "已拒绝 MCP 工具 {tool}；AIDE 已切流到 rumi 原生工具（rumi aide create/send/show/answer/stop）"
                ));
            }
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
                let marker_kind = value.as_ref().map(|v| field(v, "kind")).unwrap_or_default();
                if marker_kind != "task" {
                    return recover("完成态缺少明确 kind；RUMI_LOOP 必须包含 kind=\"task\"");
                }
                if !has_explicit_conclusion(input.text) {
                    return recover("完成态缺少明确结论；请在正文写出可交付结论");
                }
            }
            if input.review {
                return match decision {
                    Decision::Continue { .. } | Decision::Handoff { .. } => Verdict::Blocked {
                        reason: "停止自动续跑：执行器结果已回写；如需二次推进请手动继续。".into(),
                    },
                    Decision::Done => Verdict::Pass,
                    _ => apply(decision, input.iter, max),
                };
            }
            match decision {
                Decision::Continue { .. } | Decision::Handoff { .. } => {
                    settle_continue(decision, input, max, &reason)
                }
                Decision::Blocked {
                    reason: ref blocked_reason,
                } => {
                    let public = public_text(input.text);
                    if external_blocker(blocked_reason)
                        || external_blocker(&reason)
                        || external_blocker(&public)
                        || value.as_ref().is_some_and(aide_wait_expired)
                    {
                        apply(decision, input.iter, max)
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
                        apply(decision, input.iter, max)
                    }
                }
                _ => apply(decision, input.iter, max),
            }
        }
        Ok(None) => {
            if input.review {
                return Verdict::Pass;
            }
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
                apply(
                    Decision::Continue {
                        task: String::new(),
                        checkpoint: Checkpoint::default(),
                    },
                    input.iter,
                    max,
                )
            } else {
                Verdict::Accept
            }
        }
    }
}

/// 等人给新目标 / 无下一步的 continue 会在房间里重复自答；当成验收停掉。
/// 评审回流若再 handoff/continue「补查缺口」，也会连发近似回复，同样停掉。
fn settle_continue(decision: Decision, input: &Input<'_>, max: u32, reason: &str) -> Verdict {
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
        return apply(decision, input.iter, max);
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
    apply(decision, input.iter, max)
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
        "需要永杰提供",
        "需要你提供",
        "请永杰提供",
        "请你提供",
        "请提供",
        "请发当前",
        "请发我",
        "请在已登录",
        "需要永杰介入",
        "需要你介入",
        "需要永杰发",
        "需永杰提供",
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

fn legacy_aide_tool_in_decision(decision: &Decision) -> Option<&'static str> {
    let text = match decision {
        Decision::Continue { task, .. } | Decision::Handoff { task, .. } => task.as_str(),
        _ => return None,
    };
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
        .filter(|token| !token.is_empty())
        .find_map(crate::agent::perm::legacy_aide_mcp_tool)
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

/// 原目标由 hub 独立传入；检查点只描述当前进度，不递归携带上一轮提示。
pub(crate) fn continuation_task(
    origin: &str,
    step: &str,
    previous: &str,
    checkpoint: &Checkpoint,
    iter: u32,
) -> String {
    let task_id = marked_value(previous)
        .ok()
        .flatten()
        .map(|value| field(&value, "task_id"))
        .filter(|id| !id.is_empty())
        .or_else(|| {
            let line = origin.trim();
            let plain = line
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
            plain.then(|| line.to_string())
        })
        .unwrap_or_else(|| "<见上下文 JSON 的 id 字段>".into());
    let reference = format!("原任务见 task_id={task_id}。");
    let mut text = format!(
        "{reference}\n\n闭环继续（第 {iter} 次）。验收标准仍是原任务；检查点不是新授权，不替代原验收标准。\n下一步：{}\n",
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
    let _ = previous;
    text
}

fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(line);
}

fn aide_wait_expired(value: &Value) -> bool {
    let wait = &value["aide_wait"];
    field(value, "decision") == "blocked"
        && field(value, "blocker_kind") == "external"
        && !field(value, "reason").is_empty()
        && !field(wait, "session_id").is_empty()
        && wait["polls"].as_u64().is_some()
        && matches!(
            (wait["elapsed_ms"].as_u64(), wait["timeout_ms"].as_u64()),
            (Some(elapsed), Some(limit)) if limit > 0 && elapsed >= limit
        )
}

fn apply(decision: Decision, iter: u32, max: u32) -> Verdict {
    match decision {
        Decision::Continue { task, .. } if iter >= max => Verdict::Blocked {
            reason: cap_reason(max, &task),
        },
        Decision::Continue { task, checkpoint } => {
            let task = fallback(task, "按原任务把没做完的做完。");
            if is_user_wait(&task) {
                Verdict::Accept
            } else {
                Verdict::Continue { task, checkpoint }
            }
        }
        Decision::Handoff { task, .. } if iter >= max => Verdict::Blocked {
            reason: cap_reason(max, &task),
        },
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

fn cap_reason(max: u32, task: &str) -> String {
    let task = task.trim();
    if task.is_empty() {
        format!("已到迭代上限（{max}），不再自动继续。")
    } else {
        format!("已到迭代上限（{max}），不再自动继续。还想做：{task}")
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
    text.lines().map(str::trim).any(|line| {
        if line.is_empty() || is_non_pending_incomplete_line(line) {
            return false;
        }
        let upper = line.to_uppercase();
        CUES.iter()
            .any(|cue| line.contains(cue) || upper.contains(&cue.to_uppercase()))
    })
}

pub(crate) fn has_explicit_conclusion(text: &str) -> bool {
    let public = public_text(text);
    public
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !is_trivial_conclusion(line))
}

fn is_trivial_conclusion(text: &str) -> bool {
    if is_empty_template_line(text) {
        return true;
    }
    let normalized = text
        .trim()
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    *c,
                    '。' | '.' | '!' | '！' | '，' | ',' | '；' | ';' | '：' | ':' | '、'
                )
        })
        .collect::<String>()
        .to_lowercase();
    matches!(
        normalized.as_str(),
        "完成" | "已完成" | "done" | "ok" | "改好了" | "搞定了" | "搞定" | "已处理"
    )
}

fn is_non_pending_incomplete_line(line: &str) -> bool {
    split_empty_template_value(line).is_some_and(|(key, _)| {
        key.contains("未完成") || key.contains("remaining") || key.contains("incomplete")
    })
}

fn is_empty_template_line(line: &str) -> bool {
    split_empty_template_value(line).is_some_and(|(key, _)| {
        [
            "未完成",
            "待完成",
            "remaining",
            "incomplete",
            "next",
            "下一步",
            "nextstep",
        ]
        .iter()
        .any(|cue| key.contains(cue))
    })
}

fn split_empty_template_value(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let (key, value) = line
        .split_once('：')
        .or_else(|| line.split_once(':'))
        .or_else(|| line.split_once('='))
        .or_else(|| line.split_once('＝'))?;
    let normalized_key = key
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase();
    let normalized_value = value
        .trim()
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '。' | '.' | '，' | ',' | '；' | ';' | '、')
        })
        .to_lowercase();
    let empty = matches!(
        normalized_value.as_str(),
        "无" | "none" | "n/a" | "na" | "nil" | "暂无" | "0"
    ) || normalized_value.starts_with("无（")
        || normalized_value.starts_with("无(")
        || normalized_value.starts_with("none(");
    empty.then_some((normalized_key, normalized_value))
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
    fn progress_query_reference_requires_only_a_short_status_question() {
        for (text, reference) in [
            ("merge-fiction-1 怎么样了", "merge-fiction-1"),
            ("「星砂归档」的进度？", "星砂归档"),
            ("任务 cloud-fiction-2 完成了吗？", "cloud-fiction-2"),
        ] {
            assert_eq!(progress_query_reference(text), Some(reference), "{text}");
        }
        for text in [
            "怎么样了",
            "星砂归档怎么样了，继续修复",
            "继续星砂归档",
            "星砂归档\n怎么样了",
        ] {
            assert!(progress_query_reference(text).is_none(), "{text}");
        }
    }

    #[test]
    fn progress_text_hides_machine_metadata_and_acceptance_verdicts() {
        assert_eq!(
            progress_text(
                "当前：执行 cargo check\n**验收结论：通过**\n验收已通过\nacceptance_done\nRUMI_LOOP {\"decision\":\"done\"}"
            ),
            "当前：执行 cargo check"
        );
        assert!(progress_text("验收通过").is_empty());
    }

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

    fn input(text: &str, loop_on: bool, iter: u32, max: u32, failed: bool) -> Input<'_> {
        Input {
            failed,
            text,
            loop_on,
            iter,
            max,
            review: false,
            source_status: None,
        }
    }

    fn review_input<'a>(text: &'a str) -> Input<'a> {
        Input {
            failed: false,
            text,
            loop_on: true,
            iter: 1,
            max: 4,
            review: true,
            source_status: None,
        }
    }

    fn review_of<'a>(text: &'a str, status: &'a str) -> Input<'a> {
        Input {
            failed: false,
            text,
            loop_on: true,
            iter: 1,
            max: 4,
            review: true,
            source_status: Some(status),
        }
    }

    #[test]
    fn asking_the_user_for_info_blocks_instead_of_auto_continuing() {
        for reason in [
            "预览渲染超时；需要永杰提供已登录的列表页预览地址",
            "直开浏览器未登录，请发当前列表页的预览地址",
        ] {
            let text = format!("未完成\nRUMI_LOOP {{\"decision\":\"blocked\",\"blocker_kind\":\"technical\",\"reason\":{}}}",
                serde_json::to_string(reason).unwrap());
            for iter in [1, 2, 3] {
                assert!(
                    matches!(
                        review(&input(&text, true, iter, 4, false)),
                        Verdict::Blocked { .. }
                    ),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn aide_poll_expired_wait_blocks_instead_of_technical_retry() {
        let mut marker = serde_json::json!({
            "kind": "task", "decision": "blocked", "blocker_kind": "external",
            "reason": "AIDE wait timed out without a confirmed reply",
            "aide_wait": {
                "session_id": "fictional-session", "polls": 3,
                "elapsed_ms": 1000, "timeout_ms": 1000
            }
        });
        let text = format!("会话尚无有效回复\nRUMI_LOOP {marker}");
        assert!(matches!(
            review(&input(&text, true, 1, 4, false)),
            Verdict::Blocked { .. }
        ));
        marker["aide_wait"]["elapsed_ms"] = serde_json::json!(999);
        assert!(!aide_wait_expired(&marker));
        marker["aide_wait"]["timeout_ms"] = serde_json::json!(0);
        assert!(!aide_wait_expired(&marker));
    }

    #[test]
    fn aide_poll_request_only_intercepts_explicit_task_continuations() {
        let mut marker = serde_json::json!({
            "kind":"task", "decision":"continue", "aide_wait":{
                "session_id":"fictional-session", "server":"fictional-bridge",
                "since":42, "timeout_ms":100, "intervals_ms":[1, 2, 4]
            }
        });
        let text = |marker: &Value| format!("AIDE 等待\nRUMI_LOOP {marker}");
        assert!(aide_wait_request(&text(&marker)).unwrap().is_some());
        marker["decision"] = serde_json::json!("done");
        assert!(aide_wait_request(&text(&marker)).unwrap().is_none());
        marker["decision"] = serde_json::json!("continue");
        marker["aide_wait"]["intervals_ms"] = serde_json::json!([]);
        assert!(aide_wait_request(&text(&marker)).is_err());
    }

    #[test]
    fn technical_blockers_reroute_without_creating_user_decisions_at_the_iteration_limit() {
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
            for iter in [1, 2, 3, 4, 5] {
                let Verdict::Continue { task, .. } = review(&input(&text, false, iter, 4, false))
                else {
                    panic!("technical blocked must reroute: {text}");
                };
                assert!(task.contains(reason));
                assert!(task.contains("两次") && task.contains("创造缺失环境"));
            }
        }
        let text = "未完成\nRUMI_LOOP {\"decision\":\"blocked\",\"reason\":\"缺预览入口\"}";
        for iter in [1, 2, 3] {
            assert!(matches!(
                review(&input(text, false, iter, 4, false)),
                Verdict::Blocked { .. }
            ));
        }
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"technical","reason":"启动器失败"}"#,
                false,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"product","reason":"请决定只改桌面还是同时改核心；推荐只改桌面"}"#,
                false,
                1,
                4,
                false
            )),
            Verdict::Blocked {
                reason: "请决定只改桌面还是同时改核心；推荐只改桌面".into()
            }
        );
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked"}"#,
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(r#"RUMI_LOOP {"decision":"done"}"#, true, 1, 4, true)),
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
    fn answers_confirmation_requires_structured_ids_and_evidence() {
        let text = r#"ok
RUMI_LOOP {"kind":"task","decision":"done","answers_confirmation":{"task_id":"t1","question_id":"q1","version":"v1","choice":"scope-local","text":"仅本地","evidence":"job://x-1#acceptance"}}"#;
        assert_eq!(
            answers_confirmation(text).unwrap(),
            Some(ConfirmationFulfillment {
                task_id: "t1".into(),
                question_id: "q1".into(),
                version: "v1".into(),
                choice: Some("scope-local".into()),
                text: "仅本地".into(),
                evidence: "job://x-1#acceptance".into(),
            })
        );
        assert!(answers_confirmation(
            r#"RUMI_LOOP {"kind":"task","decision":"done","answers_confirmation":{"task_id":"t1","question_id":"q1","version":"","evidence":"job://x-1"}}"#
        )
        .is_err());
        assert_eq!(
            answers_confirmation(r#"RUMI_LOOP {"kind":"task","decision":"done"}"#).unwrap(),
            None
        );
    }

    #[test]
    fn marker_continue_handoff_and_cap() {
        let go = r#"先改了一半。
RUMI_LOOP {"decision":"continue","task":"补上验收","reason":"还没跑测试"}"#;
        assert_eq!(
            review(&input(go, false, 1, 4, false)),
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
            review(&input(hand, true, 3, 4, false)),
            Verdict::Handoff {
                to: "scribe".into(),
                task: "把结论写进房间".into()
            }
        );

        let again = r#"RUMI_LOOP {"decision":"continue","task":"再试一次"}"#;
        assert_eq!(
            review(&input(again, true, 4, 4, false)),
            Verdict::Blocked {
                reason: "已到迭代上限（4），不再自动继续。还想做：再试一次".into()
            }
        );
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"continue"}"#,
                true,
                2,
                2,
                true
            )),
            Verdict::Blocked { reason } if reason.contains("已到迭代上限")
        ));
    }

    #[test]
    fn idle_wait_continue_is_accepted_instead_of_respawning() {
        assert_eq!(
            review(&input(
                "已清空当前任务上下文；这里没有待执行任务。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"等待新目标\",\"reason\":\"当前无待办任务，已清空上下文\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "明白。后续只描述事实。\nRUMI_LOOP {\"decision\":\"continue\",\"reason\":\"按事实表述，避免自我重复\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                "已理解，等待新目标。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"按原任务把没做完的做完。\"}",
                true,
                2,
                4,
                false,
            )),
            Verdict::Accept
        );
        // 仍有明确下一步时继续。
        assert_eq!(
            review(&input(
                "改了一半\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}",
                true,
                1,
                4,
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
        assert_eq!(review(&input(sample, true, 1, 4, false)), Verdict::Accept);
        assert_eq!(
            review(&input(
                "已列出边界。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"核对刚才回复并再说明一遍\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Accept
        );
        // 真动作的下一步不拦。
        assert_eq!(
            review(&input(
                "边界清楚了。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"确认能力范围后修改 bridge 入口\"}",
                true,
                1,
                4,
                false,
            )),
            Verdict::Continue {
                task: "确认能力范围后修改 bridge 入口".into(),
                checkpoint: Checkpoint::default(),
            }
        );
        assert_eq!(
            review(&input(
                "还没跑测试\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补测试\"}",
                true,
                1,
                4,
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
        assert!(matches!(
            review(&review_of(cont, "blocked")),
            Verdict::Blocked { reason } if reason.contains("手动继续")
        ));
        assert_eq!(
            review(&review_of(
                "失败\nRUMI_LOOP {\"decision\":\"handoff\",\"to\":\"coder\",\"task\":\"verify\"}",
                "error"
            )),
            Verdict::Blocked {
                reason: "停止自动续跑：执行器结果已回写；如需二次推进请手动继续。".into()
            }
        );
        assert_eq!(
            review(&review_of(
                "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}",
                "done"
            )),
            Verdict::Blocked {
                reason: "停止自动续跑：执行器结果已回写；如需二次推进请手动继续。".into()
            }
        );
    }

    #[test]
    fn idle_wait_and_external_blocker_stop_continue() {
        let wait = "未完成\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"等待已发出的单轮复测任务返回并回收三项结果\",\"reason\":\"排队中\"}";
        assert!(matches!(
            review(&input(wait, true, 1, 4, false)),
            Verdict::Blocked { .. }
        ));

        let sandbox = "卡在环境\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"再试一次 send\",\"reason\":\"AIDE sandbox not running\"}";
        assert!(matches!(
            review(&input(sandbox, true, 1, 4, false)),
            Verdict::Blocked { reason } if reason.to_lowercase().contains("sandbox")
        ));

        let blocked = r#"RUMI_LOOP {"decision":"blocked","blocker_kind":"external","reason":"sandbox not running，请唤醒后再试"}"#;
        assert_eq!(
            review(&input(blocked, true, 1, 4, false)),
            Verdict::Blocked {
                reason: "sandbox not running，请唤醒后再试".into()
            }
        );

        assert_eq!(
            review(&input("失败：sandbox not running", true, 1, 4, true)),
            Verdict::Blocked {
                reason: "失败：sandbox not running".into()
            }
        );
    }

    #[test]
    fn review_gap_followup_handoff_or_continue_is_accepted() {
        let handoff = "已交接给 max-bridge，继续核对 MaxIOT bridge 与 Deno 工程入口。\nRUMI_LOOP {\"decision\":\"handoff\",\"task\":\"确认 MaxIOT bridge/Deno 工程入口与实际实现缺口\",\"to\":\"max-bridge\",\"reason\":\"上一轮已确认 tool 清单，下一步定位真实入口\"}";
        assert!(matches!(
            review(&review_input(handoff)),
            Verdict::Blocked { reason } if reason.contains("手动继续")
        ));
        let cont =
            "需要再查。\nRUMI_LOOP {\"decision\":\"continue\",\"task\":\"补查 Deno 工程入口缺口\"}";
        assert!(matches!(
            review(&review_input(cont)),
            Verdict::Blocked { reason } if reason.contains("手动继续")
        ));
        // 非评审链路：同类 handoff 仍放行（由编排决定）。
        assert_eq!(
            review(&input(handoff, true, 1, 4, false)),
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
            Verdict::Blocked {
                reason: "停止自动续跑：执行器结果已回写；如需二次推进请手动继续。".into(),
            }
        );
        assert_eq!(
            review(&review_input(
                "RUMI_LOOP {\"decision\":\"continue\",\"task\":\"check evidence\"}"
            )),
            Verdict::Blocked {
                reason: "停止自动续跑：执行器结果已回写；如需二次推进请手动继续。".into(),
            }
        );
    }

    #[test]
    fn review_done_or_unmarked_result_does_not_auto_accept() {
        assert_eq!(
            review(&review_input(
                "结论已给出\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}"
            )),
            Verdict::Pass
        );
        assert_eq!(review(&review_input("执行器返回完成日志")), Verdict::Pass);
    }

    #[test]
    fn continue_or_handoff_using_legacy_aide_mcp_tools_is_rejected() {
        for text in [
            r#"RUMI_LOOP {"decision":"continue","task":"改用 max-bridge-get_aide_session 继续拉增量"}"#,
            r#"RUMI_LOOP {"decision":"handoff","to":"worker","task":"调用 create_aide_session 并发送消息"}"#,
        ] {
            let Verdict::Continue { task, .. } = review(&input(text, true, 1, 4, false)) else {
                panic!("legacy MCP tool usage must reroute: {text}");
            };
            assert!(task.contains("已拒绝 MCP 工具"), "{task}");
            assert!(
                task.contains("rumi aide create/send/show/answer/stop"),
                "{task}"
            );
        }
    }

    #[test]
    fn done_blocked_and_unmarked_cases() {
        assert!(matches!(
            review(&input(
                "改好了\nRUMI_LOOP {\"decision\":\"done\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(
                "完成\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert_eq!(
            review(&input(
                "已修复：任务流在 done 前会校验 kind 与结论，避免无结论完成态。\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Accept
        );
        assert_eq!(
            review(&input(
                r#"RUMI_LOOP {"decision":"blocked","reason":"缺生产库权限"}"#,
                false,
                1,
                4,
                false
            )),
            Verdict::Blocked {
                reason: "缺生产库权限".into()
            }
        );
        assert_eq!(review(&input("改好了", true, 1, 4, false)), Verdict::Accept);
        assert_eq!(review(&input("改好了", false, 1, 4, false)), Verdict::Pass);
        assert!(matches!(
            review(&input("编译失败", true, 1, 4, true)),
            Verdict::Continue { .. }
        ));
        assert_eq!(review(&input("编译失败", false, 1, 4, true)), Verdict::Pass);
        assert!(matches!(
            review(&input("登录还没做完", true, 1, 4, false)),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input("RUMI_LOOP 不是 json", true, 1, 4, false)),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(
                r#"RUMI_LOOP {"decision":"handoff","task":"写一下"}"#,
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
    }

    #[test]
    fn done_requires_kind_task_and_nontrivial_conclusion() {
        assert!(matches!(
            review(&input(
                "结论已写\nRUMI_LOOP {\"decision\":\"done\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert!(matches!(
            review(&input(
                "OK\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Continue { .. }
        ));
        assert_eq!(
            review(&input(
                "结论：证据提示已移除“当前版本不可验证，需重取”，并加上完成态结构校验。\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}",
                true,
                1,
                4,
                false
            )),
            Verdict::Accept
        );
    }

    #[test]
    fn done_with_delivery_receipt_closes_and_hollow_done_stays_blocked() {
        let explicit = "RUMI_RUNNER_OK\n- `pwd`：`/Users/briefguo/Documents/GitHub/rumi`\n- `git rev-parse --show-toplevel`：`/Users/briefguo/Documents/GitHub/rumi`\n未完成事项：无\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}";
        assert_eq!(review(&input(explicit, true, 1, 4, false)), Verdict::Accept);
        let hollow =
            "未完成事项：无\n下一步：无\nRUMI_LOOP {\"decision\":\"done\",\"kind\":\"task\"}";
        assert!(matches!(
            review(&input(hollow, true, 1, 4, false)),
            Verdict::Continue { .. }
        ));
    }

    #[test]
    fn incomplete_cue_ignores_none_templates() {
        assert!(!looks_incomplete("未完成事项：无"));
        assert!(!looks_incomplete("remaining: none"));
        assert!(looks_incomplete("未完成事项：补跑一轮"));
    }

    #[test]
    fn continuation_keeps_the_original_task() {
        let text = continuation_task(
            "修登录",
            "补测试",
            "改了一半\nRUMI_LOOP {\"decision\":\"continue\",\"task_id\":\"fiction-task\"}",
            &Checkpoint::default(),
            2,
        );
        assert!(text.contains("原任务见 task_id=fiction-task"), "{text}");
        assert!(!text.contains("原任务：\n修登录"), "{text}");
        assert!(text.contains("第 2 次"), "{text}");
        assert!(text.contains("补测试"), "{text}");
        assert!(!text.contains("改了一半"), "{text}");
        assert!(!text.contains(MARK), "{text}");
    }

    #[test]
    fn checkpoint_is_optional_bounded_and_invalid_shapes_block() {
        let text = r#"RUMI_LOOP {"decision":"continue","task":"远端复验","checkpoint":{"acceptance":"远端读回与已验证产物一致","verified":["本地测试通过"],"pending":["远端读回"],"evidence":["run/42.json"]}}"#;
        let Verdict::Continue { task, checkpoint } = review(&input(text, true, 1, 4, false)) else {
            panic!("expected continuation");
        };
        let next = continuation_task(
            "原成功标准",
            &task,
            "不复制长结果\nRUMI_LOOP {\"decision\":\"continue\",\"task_id\":\"fiction-task\"}",
            &checkpoint,
            2,
        );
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
                1,
                4,
                false,
            )),
            Verdict::Continue { .. }
        ));
    }
}
