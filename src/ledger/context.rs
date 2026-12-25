//! Task context rendering and static task-text size projections.

use std::path::Path;

use super::task::TaskRecord;
use rumi_core::protocol::{StepStatus, TaskStep};

pub const BYTES_PER_KB: u64 = 1024;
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
fn context_goal(rec: &TaskRecord) -> &str {
    let goal = rec.goal.trim();
    if !goal.is_empty() {
        return goal;
    }
    let original = rec.original_request.trim();
    if !original.is_empty() {
        return original;
    }
    rec.title.trim()
}

/// 「现在到哪」与「下一步」：0 不再同时表示「没开工」和「已收工」。
fn progress_state(rec: &TaskRecord) -> serde_json::Value {
    let settled = |step: &TaskStep| {
        matches!(
            step.status,
            StepStatus::Done | StepStatus::Skipped | StepStatus::NoChange
        )
    };
    let done = rec.steps.iter().filter(|step| settled(step)).count();
    let next = rec.steps.iter().find(|step| !settled(step));
    serde_json::json!({
        "done": done,
        "total": rec.steps.len(),
        "next_n": next.map(|step| step.n),
        "next_title": next.map(|step| step.title.trim()).unwrap_or_default(),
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
            let mut text = body;
            if !original.is_empty() {
                if let Some((_, rest)) = text.rsplit_once(original) {
                    text = rest.trim();
                }
            }
            if text.contains("新增要求（来源 ") {
                if let Some((_, rest)) = text.rsplit_once("）：\n") {
                    text = rest.trim();
                }
            }
            let folded = !body.is_empty() && goal.contains(body);
            let text = if folded {
                "（已并入 goal）"
            } else if text.is_empty() {
                "（与原任务重复，已省略）"
            } else {
                text
            };
            serde_json::json!({
                "source": update.source,
                "text": text,
            })
        })
        .collect()
}

pub fn measured_bytes(rec: &TaskRecord) -> u64 {
    fn text_bytes(value: &serde_json::Value) -> u64 {
        match value {
            serde_json::Value::String(text) => text.len() as u64,
            serde_json::Value::Array(values) => values.iter().map(text_bytes).sum(),
            serde_json::Value::Object(fields) => fields.values().map(text_bytes).sum(),
            _ => 0,
        }
    }
    text_bytes(&context_fields(rec, event_limit_for(rec)))
}

fn context_fields(rec: &TaskRecord, limit: usize) -> serde_json::Value {
    let events = recent_events(rec, limit);
    serde_json::json!({
        "goal": context_goal(rec),
        "original_request": rec.original_request,
        "requirement_updates": context_requirement_updates(rec),
        "pending": rec.pending,
        "deferred": rec.deferred,
        "scope": rec.scope_note,
        "no_go": rec.no_go,
        "resources": rec.resources,
        "depends_on": rec.depends_on,
        "decisions": rec.decisions,
        "steps": rec.steps,
        "events": events,
        "events_hint": events_hint(rec, events.len()),
        "progress": progress_state(rec),
        "dispatch": rec.dispatch_spec,
        "delivery_state": rec.delivery_state(),
        "result": rec.result,
        "refs": rec.refs,
    })
}

/// Exclude display/measurement fields so a size never includes itself.
/// `RUMI_TASK_CONTEXT_EVENT_LIMIT` sets the floor for recent nonblank-summary
/// events (default 5); the window grows with the task's step count.
pub fn task_state(rec: &TaskRecord) -> String {
    let mut fields = context_fields(rec, event_limit_for(rec));
    fields["id"] = serde_json::json!(rec.id);
    // cursor 保留原义（兼容旧读方）；progress 区分「没开工」与「已收工」。
    fields["cursor"] = serde_json::json!(rec.cursor);
    fields.to_string()
}

/// 拼装任务 prompt：brief 之外带上 `cwd` 所在仓库根的 `AGENTS.md` 正文
/// （不在代码仓库里的卡不注入，由 `repo_policy::agents_md` 判定）。
pub(crate) fn assemble(base: &str, state: &serde_json::Value, cwd: &Path) -> String {
    let input_body = state["input_body"].as_str().unwrap_or("");
    let Some(id) = state["id"].as_str() else {
        return with_input_body(base, input_body);
    };
    let brief = serde_json::json!({
        "task_id": id,
        "dispatch": state["dispatch"],
        "input_body": input_body,
    });
    let agents = crate::repo_policy::agents_md(cwd);
    crate::prompts::task::task_acceptance_assemble(
        base,
        &brief,
        state["delivery_state"]["dispatch_id"].is_string(),
        agents.as_deref(),
    )
}

/// 交接输入正文（dispatch.input.reference 的实际内容）：诊断→修复时直接带正文，
/// 不只给路径。无正文时原样返回。
fn with_input_body(base: &str, input_body: &str) -> String {
    if input_body.trim().is_empty() {
        return base.to_string();
    }
    format!("{base}\n\n输入正文（dispatch.input.reference 的实际内容）：\n{input_body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::task::RequirementUpdate;

    #[test]
    fn context_size_counts_prompt_fields_but_not_compatibility_metadata() {
        let mut rec = TaskRecord {
            id: "card-a".into(),
            original_request: "检查回执".into(),
            goal: "检查回执\n保留全文".into(),
            requirement_updates: vec![
                RequirementUpdate {
                    text: "检查回执\n检查回执\n新增要求（来源 用户）：\n核对页码".into(),
                    ..Default::default()
                },
                RequirementUpdate {
                    text: "保留全文".into(),
                    ..Default::default()
                },
                RequirementUpdate {
                    text: "重复提醒：检查回执".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let bytes = measured_bytes(&rec);
        rec.id = "card-with-longer-id".into();
        rec.cursor = 3;
        assert_eq!(measured_bytes(&rec), bytes);

        let state: serde_json::Value = serde_json::from_str(&task_state(&rec)).unwrap();
        assert_eq!(state["id"], rec.id);
        assert_eq!(state["cursor"], 3);
        assert_eq!(state["requirement_updates"][0]["text"], "核对页码");
        assert_eq!(state["requirement_updates"][1]["text"], "（已并入 goal）");
        assert_eq!(
            state["requirement_updates"][2]["text"],
            "（与原任务重复，已省略）"
        );
    }

    /// 拼装链路把仓库根 AGENTS.md 原文带进提示词；不在仓库里则不带。
    #[test]
    fn assemble_injects_repo_agents_md_body_only_inside_a_repo() {
        let state = serde_json::json!({
            "id": "card-a",
            "dispatch": null,
            "input_body": "",
            "delivery_state": {"dispatch_id": null},
        });
        let repo = std::env::temp_dir().join(format!("rumi-context-agents-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let body = "# 仓库入口\n- 状态权威只有一本账。\n";
        std::fs::write(repo.join("AGENTS.md"), body).unwrap();

        let prompt = assemble("基础", &state, &repo);
        assert!(prompt.contains("仓库根 AGENTS.md（原文）："), "{prompt}");
        assert!(prompt.contains(body.trim_end()), "{prompt}");

        let outside = std::env::temp_dir().join(format!("rumi-context-norepo-{}", rumi_core::protocol::nid()));
        std::fs::create_dir_all(&outside).unwrap();
        let prompt = assemble("基础", &state, &outside);
        assert!(!prompt.contains("仓库根 AGENTS.md（原文）："), "{prompt}");

        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }
}
