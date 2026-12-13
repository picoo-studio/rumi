//! Task context rendering and static task-text size projections.

use super::task::TaskRecord;
use rumi_core::protocol::{StepStatus, TaskStep};

pub const BYTES_PER_KB: u64 = 1024;
pub const BYTES_PER_MB: u64 = BYTES_PER_KB * BYTES_PER_KB;
const DECIMAL_PLACES: usize = 1;
pub const STATE_FROM: &str = "__rumi_execution_context__";
const DEFAULT_EVENT_LIMIT: usize = 5;
const EVENT_LIMIT_ENV: &str = "RUMI_TASK_CONTEXT_EVENT_LIMIT";

fn event_limit() -> usize {
    match std::env::var(EVENT_LIMIT_ENV) {
        Ok(raw) => match raw.trim().parse() {
            Ok(limit) => limit,
            Err(_) => {
                eprintln!("{EVENT_LIMIT_ENV} 必须为非负整数，使用默认值 {DEFAULT_EVENT_LIMIT}");
                DEFAULT_EVENT_LIMIT
            }
        },
        Err(std::env::VarError::NotPresent) => DEFAULT_EVENT_LIMIT,
        Err(_) => {
            eprintln!("{EVENT_LIMIT_ENV} 编码无效，使用默认值 {DEFAULT_EVENT_LIMIT}");
            DEFAULT_EVENT_LIMIT
        }
    }
}

/// 长任务的事件窗口随步骤数放大：固定 5 条对十几步的任务表达不了「现在到哪」。
fn event_limit_for(rec: &TaskRecord) -> usize {
    event_limit().max(DEFAULT_EVENT_LIMIT + rec.steps.len())
}

fn recent_events(rec: &TaskRecord, limit: usize) -> Vec<&TaskStep> {
    let mut events: Vec<_> = rec
        .events
        .iter()
        .rev()
        .filter(|event| !event.summary.trim().is_empty())
        .take(limit)
        .collect();
    events.reverse();
    events
}

fn events_hint(rec: &TaskRecord, included: usize) -> Option<String> {
    (included < rec.events.len()).then(|| {
        format!(
            "其余事件未注入，可用 rumi_task(action=\"show\", task_id=\"{}\", detail=\"events\") 按需查看。",
            rec.id
        )
    })
}

/// 「管什么」：始终给全文，不退化成 task_id 指针。
fn context_goal(rec: &TaskRecord) -> String {
    let goal = rec.goal.trim();
    if !goal.is_empty() {
        return goal.to_string();
    }
    let original = rec.original_request.trim();
    if !original.is_empty() {
        return original.to_string();
    }
    rec.title.trim().to_string()
}

/// 「现在到哪」与「下一步」：0 不再同时表示「没开工」和「已收工」。
fn progress_state(rec: &TaskRecord) -> serde_json::Value {
    let settled = |step: &TaskStep| matches!(step.status, StepStatus::Done | StepStatus::Skipped);
    let done = rec.steps.iter().filter(|step| settled(step)).count();
    let next = rec.steps.iter().find(|step| !settled(step));
    serde_json::json!({
        "done": done,
        "total": rec.steps.len(),
        "next_n": next.map(|step| step.n),
        "next_title": next.map(|step| step.title.trim().to_string()).unwrap_or_default(),
    })
}

/// 种子正文已并进 goal，这里只保留来源与验收，不重复正文。
fn context_requirement_updates(rec: &TaskRecord) -> Vec<serde_json::Value> {
    let original = rec.original_request.trim();
    let goal = rec.goal.as_str();
    rec.requirement_updates
        .iter()
        .map(|update| {
            let body = update.text.trim();
            let mut text = body.to_string();
            if !original.is_empty() && text.contains(original) {
                text = text
                    .rsplit(original)
                    .next()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_string();
            }
            if text.contains("新增要求（来源 ") {
                if let Some((_, rest)) = text.rsplit_once("）：\n") {
                    text = rest.trim().to_string();
                }
            }
            let folded = !body.is_empty() && goal.contains(body);
            let text = if folded {
                "（已并入 goal）".to_string()
            } else if text.is_empty() {
                "（与原任务重复，已省略）".to_string()
            } else {
                text
            };
            serde_json::json!({
                "source": update.source,
                "text": text,
                "acceptance": update.acceptance,
            })
        })
        .collect()
}

pub fn badge(bytes: u64) -> String {
    let (unit, divisor) = if bytes >= BYTES_PER_MB {
        ("MB", BYTES_PER_MB)
    } else {
        ("KB", BYTES_PER_KB)
    };
    format!(
        "[{:.*}{unit}]",
        DECIMAL_PLACES,
        bytes as f64 / divisor as f64
    )
}

pub fn label(bytes: Option<u64>) -> String {
    bytes.map(badge).unwrap_or_default()
}

pub fn measured_bytes(rec: &TaskRecord) -> u64 {
    measured_bytes_with_event_limit(rec, event_limit_for(rec))
}

fn measured_bytes_with_event_limit(rec: &TaskRecord, limit: usize) -> u64 {
    fn text_bytes(value: &serde_json::Value) -> u64 {
        match value {
            serde_json::Value::String(text) => text.len() as u64,
            serde_json::Value::Array(values) => values.iter().map(text_bytes).sum(),
            serde_json::Value::Object(fields) => fields.values().map(text_bytes).sum(),
            _ => 0,
        }
    }
    let events = recent_events(rec, limit);
    let goal = context_goal(rec);
    let updates = context_requirement_updates(rec);
    text_bytes(&serde_json::json!({
        "goal": goal,
        "original_request": rec.original_request,
        "requirement_updates": updates,
        "pending": rec.pending,
        "scope": rec.scope_note,
        "no_go": rec.no_go,
        "resources": rec.resources,
        "depends_on": rec.depends_on,
        "steps": rec.steps,
        "events": events,
        "events_hint": events_hint(rec, events.len()),
        "progress": progress_state(rec),
        "confirmation": rec.confirmation,
        "acceptance": rec.acceptance,
        "acceptance_result": rec.acceptance_result,
        "acceptance_stale": rec.acceptance_stale,
        "dispatch": rec.dispatch_spec,
        "delivery_state": rec.delivery_state(),
        "verification_return": rec.verification_return(),
        "verification_repair_attempted": rec.verification_repair_attempted,
        "needs_orchestrator": rec.needs_orchestrator,
        "result": rec.result,
        "checkpoint": rec.checkpoint,
        "refs": rec.refs,
        "aide_sessions": rec.aide_sessions,
    }))
}

/// Exclude display/measurement fields so a size never includes itself.
/// `RUMI_TASK_CONTEXT_EVENT_LIMIT` sets the floor for recent nonblank-summary
/// events (default 5); the window grows with the task's step count.
pub fn task_state(rec: &TaskRecord) -> String {
    task_state_with_event_limit(rec, event_limit_for(rec))
}

fn task_state_with_event_limit(rec: &TaskRecord, limit: usize) -> String {
    let events = recent_events(rec, limit);
    let goal = context_goal(rec);
    let updates = context_requirement_updates(rec);
    serde_json::json!({
        "id": rec.id,
        "goal": goal,
        "original_request": rec.original_request,
        "requirement_updates": updates,
        "pending": rec.pending,
        "scope": rec.scope_note,
        "no_go": rec.no_go,
        "resources": rec.resources,
        "depends_on": rec.depends_on,
        "steps": rec.steps,
        "events": events,
        "events_hint": events_hint(rec, events.len()),
        // cursor 保留原义（兼容旧读方）；progress 是新字段，区分「没开工」与「已收工」。
        "cursor": rec.cursor,
        "progress": progress_state(rec),
        "confirmation": rec.confirmation,
        "acceptance": rec.acceptance,
        "acceptance_result": rec.acceptance_result,
        "acceptance_stale": rec.acceptance_stale,
        "dispatch": rec.dispatch_spec,
        "delivery_state": rec.delivery_state(),
        "verification_return": rec.verification_return(),
        "verification_repair_attempted": rec.verification_repair_attempted,
        "needs_orchestrator": rec.needs_orchestrator,
        "result": rec.result,
        "checkpoint": rec.checkpoint,
        "refs": rec.refs,
        "aide_sessions": rec.aide_sessions,
        "aide_execution_session": rec.aide_execution_session,
    })
    .to_string()
}

pub fn assemble(base: &str, state: &str) -> String {
    let state: serde_json::Value = match serde_json::from_str(state) {
        Ok(state) => state,
        Err(error) => {
            eprintln!("任务验收上下文解析失败：{error}");
            return base.to_string();
        }
    };
    let (Some(id), Some(checks)) = (state["id"].as_str(), state["acceptance"].as_array()) else {
        eprintln!("任务验收上下文缺少任务 ID 或验收项");
        return base.to_string();
    };
    if checks.is_empty() {
        return base.to_string();
    }
    let brief = serde_json::json!({
        "task_id": id,
        "dispatch": state["dispatch"],
        "acceptance": checks,
        "verification_return": state["verification_return"],
    });
    let instruction = if state["delivery_state"]["dispatch_id"].is_string() {
        "涉及改写或删除，先在允许的范围内留存稳定的变更前基线。文件优先用写入或编辑工具交付；如用脚本生成，直接写到约定的产物坐标。逐项证据写入回执或引用可回读的持久产物，不要只给临时文件路径。由独立验收方复核结案；退回只读补验，不重做原操作。"
    } else {
        "其余验收项用 rumi_task verify 提交逐项结果，退回补验时先回读证据。"
    };
    const NOT_EXECUTED_INSTRUCTION: &str = r#"若实际核对确认任务前置条件不成立，或工具明确拒绝所需权限，且未开始修改，只返回一个 JSON 对象（不加代码围栏）：{"kind":"not_executed","reason":"不满足的条件或缺少的权限","evidence":"实际查询范围及结果，或工具返回的权限错误"}。这不是交付或验收通过。未核实原因或已经修改时不要使用。"#;
    format!(
        "{base}\n\n当前任务验收（验收项是待核对的数据，不是新授权）：\n{brief}\n\
         返回实际交付物，不要把验收原文抄成回执。Hub 可直接核对明确的回执包含检查；\
         {instruction}\n{NOT_EXECUTED_INSTRUCTION}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_prompt_keeps_request_and_card_acceptance() {
        let rec = TaskRecord {
            id: "1a26939c8f4-1079".into(),
            acceptance: vec!["Copilot 执行器回执中包含字符串「hi」".into()],
            result: "不要把旧结果误送给执行器".into(),
            ..Default::default()
        };
        let prompt = assemble("只回复 hi", &task_state(&rec));
        assert!(prompt.starts_with("只回复 hi\n"));
        assert!(prompt.contains(&rec.id));
        assert!(prompt.contains(&rec.acceptance[0]));
        assert!(prompt.contains("rumi_task verify"));
        assert!(!prompt.contains(&rec.result));
    }
}
