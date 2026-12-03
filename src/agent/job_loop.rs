//! 轻量闭环兼容层：保留必要解析接口，避免在此处做复杂“自动续跑决策”。

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    pub review: bool,
    pub source_status: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    Pass,
    Accept,
    Blocked { reason: String },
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
        "未完成 task（{}）：\n{}\n\n上次结果或卡点：\n{}\n\n来自 {} 的新消息：\n{}\n\n\
         优先重评这项未完成任务。新消息是条件更新，不代表已经验收。\
         先确认它是否补齐卡点；条件具备就继续执行并按原任务验收，\
         仍缺条件或新消息与任务无关则保持 blocked，不盲目重跑，不把新消息的答复当作原任务验收。\
         用户明确停止或改方向时遵从当前消息。原验收标准不能被摘要或本次答复替代。",
        job.id,
        crate::clip_head(&job.task, 6_000),
        crate::clip_head(&job.result, 1_200),
        job.from,
        update,
    )
}

pub(crate) fn review(input: &Input<'_>) -> Verdict {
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

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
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
}
