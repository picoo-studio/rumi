//! 轻量闭环兼容层：保留必要解析接口，避免在此处做复杂“自动续跑决策”。

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    let value = serde_json::from_str::<Value>(text.trim()).ok()?;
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
    let _ = text;
    false
}

pub(crate) fn task_id(text: &str) -> Result<String, String> {
    let _ = text;
    Ok(String::new())
}

pub(crate) fn question(text: &str) -> Result<Option<rumi_core::protocol::TaskQuestion>, String> {
    let _ = text;
    Ok(None)
}

pub(crate) fn answers_confirmation(text: &str) -> Result<Option<ConfirmationFulfillment>, String> {
    let _ = text;
    Ok(None)
}

pub(crate) fn acceptance_results(
    text: &str,
) -> Result<Option<Vec<rumi_core::protocol::AcceptanceResult>>, String> {
    let _ = text;
    Ok(None)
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
    if input.failed {
        Verdict::Blocked {
            reason: "执行任务失败".into(),
        }
    } else if has_explicit_conclusion(input.text) {
        Verdict::Accept
    } else {
        Verdict::Pass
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
    text.to_string()
}

pub(crate) fn continuation_task(
    origin: &str,
    step: &str,
    previous: &str,
    checkpoint: &Checkpoint,
) -> String {
    let _ = previous;
    let task_id = origin;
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

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}
