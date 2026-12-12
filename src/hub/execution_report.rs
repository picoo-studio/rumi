//! 任务与 Cron 共用的执行结果解析；状态和验收由各自的收口决定。

use serde_json::Value;

pub(super) fn guard_reason(text: &str) -> Option<String> {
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

pub(super) fn not_executed_report(text: &str) -> Option<Result<String, &'static str>> {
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
