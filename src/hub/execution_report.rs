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
