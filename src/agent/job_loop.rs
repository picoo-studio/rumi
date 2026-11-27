//! 轻量闭环兼容层：保留必要解析接口，避免在此处做复杂“自动续跑决策”。

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const MARK: &str = "RUMI_LOOP";
pub(crate) const CONTINUATION_BUDGET: u32 = 32;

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
    pub review: bool,
    pub source_status: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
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

pub(crate) fn continuation_allowed(completed: u32) -> bool {
    completed < CONTINUATION_BUDGET
}

pub(crate) fn has_marker(text: &str) -> bool {
    text.contains(MARK)
}

pub(crate) fn progress_query_reference(text: &str) -> Option<&str> {
    let text = text
        .trim()
        .trim_end_matches(['?', '？', '。', '!', '！'])
        .trim();
    let reference = ["现在怎么样了", "进度如何了", "到哪一步了", "完成了吗"]
        .into_iter()
        .find_map(|suffix| text.strip_suffix(suffix))?
        .trim()
        .trim_end_matches('的')
        .trim();
    (!reference.is_empty()).then_some(reference)
}

pub(crate) fn progress_text(text: &str) -> String {
    public_text(text)
}

pub(crate) fn guard_reason(text: &str) -> Option<String> {
    let value = marked_value(text)
        .ok()
        .flatten()
        .or_else(|| serde_json::from_str(text).ok())?;
    if value.get("kind")?.as_str()? != "guard" {
        return None;
    }
    let reason = value
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("已忽略守卫结果（kind=guard）");
    Some(reason.to_string())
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

pub(crate) fn question(text: &str) -> Result<Option<rumi_core::protocol::TaskQuestion>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(value) = value.get("question").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let question: rumi_core::protocol::TaskQuestion = serde_json::from_value(value.clone())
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

pub(crate) fn acceptance_results(
    text: &str,
) -> Result<Option<Vec<rumi_core::protocol::AcceptanceResult>>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let Some(results) = value.get("acceptance_result").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let results: Vec<rumi_core::protocol::AcceptanceResult> =
        serde_json::from_value(results.clone())
            .map_err(|error| format!("验收回报解析失败：{error}"))?;
    rumi_core::protocol::validate_acceptance_results(&results)?;
    Ok(Some(results))
}

pub(crate) fn resume_task(job: &crate::dispatch_log::JobRecord, update: &str) -> String {
    format!(
        "未完成 task（{}）：\n{}\n\n上次结果或卡点：\n{}\n\n来自 {} 的新消息：\n{}",
        job.id,
        crate::agent::prompt::clip_head(&job.task, 6_000),
        crate::agent::prompt::clip_head(&job.result, 1_200),
        job.from,
        update,
    )
}

pub(crate) fn review(input: &Input<'_>) -> Verdict {
    if !input.loop_on {
        return Verdict::Pass;
    }
    let Ok(marked) = marked(input.text) else {
        return Verdict::Blocked {
            reason: "闭环决定解析不了".into(),
        };
    };
    match marked {
        Some(Decision::Continue { task, checkpoint }) => {
            let task = if task.trim().is_empty() {
                "按原任务把没做完的做完。".into()
            } else {
                task.trim().to_string()
            };
            Verdict::Continue { task, checkpoint }
        }
        Some(Decision::Handoff { to, task }) => Verdict::Handoff {
            to,
            task: if task.trim().is_empty() {
                "接手上一棒。".into()
            } else {
                task.trim().to_string()
            },
        },
        Some(Decision::Done) => {
            if has_explicit_conclusion(input.text) {
                Verdict::Accept
            } else {
                Verdict::Blocked {
                    reason: "完成态缺少明确结论".into(),
                }
            }
        }
        Some(Decision::Blocked { reason }) => Verdict::Blocked {
            reason: if reason.trim().is_empty() {
                "任务阻塞".into()
            } else {
                reason.trim().to_string()
            },
        },
        None => Verdict::Pass,
    }
}

pub(crate) fn is_review_followup_noise(_text: &str) -> bool {
    false
}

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

pub(crate) fn has_explicit_conclusion(text: &str) -> bool {
    !public_text(text).trim().is_empty()
}

pub(crate) fn public_text(text: &str) -> String {
    if !text.contains(MARK) {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        let Some(at) = line.find(MARK) else {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
            continue;
        };
        let head = line[..at].trim_end();
        if !head.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(head);
        }
    }
    out.trim().to_string()
}

pub(crate) fn continuation_task(
    origin: &str,
    step: &str,
    previous: &str,
    checkpoint: &Checkpoint,
) -> String {
    let task_id = marked_value(previous)
        .ok()
        .flatten()
        .map(|value| field(&value, "task_id"))
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| origin.to_string());
    let mut text = format!("原任务见 task_id={task_id}。\n下一步：{}\n", step.trim());
    if !checkpoint.acceptance.trim().is_empty() {
        text.push_str("\n下一步验收点：\n");
        text.push_str(&crate::agent::prompt::clip_head(
            checkpoint.acceptance.trim(),
            240,
        ));
        text.push('\n');
    }
    text
}

fn marked(text: &str) -> Result<Option<Decision>, String> {
    let Some(value) = marked_value(text)? else {
        return Ok(None);
    };
    let decision = field(&value, "decision");
    let task = field(&value, "task");
    let to = field(&value, "to");
    let reason = field(&value, "reason");
    match decision.as_str() {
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

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}
