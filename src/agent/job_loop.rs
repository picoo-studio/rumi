//! 执行结果的轻量展示与状态判断。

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
pub(crate) enum Verdict {
    Pass,
    Accept,
    Blocked { reason: String },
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

pub(crate) const NOT_EXECUTED_INSTRUCTION: &str = r#"若任务明确要求先核对前置条件，而实际核对确认条件不成立且未开始修改，只返回一个 JSON 对象（不加代码围栏）：{"kind":"not_executed","reason":"哪条条件未满足","evidence":"实际查询范围、条件和结果"}。这不是交付或验收通过。未确认条件或已经修改时不要使用。"#;

pub(crate) fn not_executed_report(text: &str) -> Option<Result<String, &'static str>> {
    let text = text.trim();
    let body = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|body| body.strip_suffix("```"))
        .unwrap_or(text);
    let value: Value = serde_json::from_str(body).ok()?;
    if value["kind"] != "not_executed" {
        return None;
    }
    let field = |key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    Some(match (field("reason"), field("evidence")) {
        (Some(reason), Some(evidence))
            if value.as_object().is_some_and(|object| object.len() == 3)
                && reason.len() <= 2048
                && evidence.len() <= 8192 =>
        {
            Ok(format!("未执行：{reason}\n核对证据：{evidence}"))
        }
        _ => Err("未执行回执须包含非空的 reason 和 evidence，且不得附带其他字段"),
    })
}

pub(crate) fn verdict(failed: bool, text: &str) -> Verdict {
    if failed {
        Verdict::Blocked {
            reason: "执行任务失败".into(),
        }
    } else if has_explicit_conclusion(text) {
        Verdict::Accept
    } else {
        Verdict::Pass
    }
}

pub(crate) fn has_explicit_conclusion(text: &str) -> bool {
    !text.trim().is_empty()
}
