//! `/口径`：项目决策与口径卡的列表、查看、确认、撤销入口。
//!
//! 读写都走 Hub 现有的 Note 路由（action=decision_*），不直接改本地盘；
//! 模型工具只能提出草案，生效与撤销只能由这里的用户命令发出。

use rumi_core::protocol::ClientMsg;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::UiState;

const PREFIX: &str = "tui-decision-";

fn clip(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = flat.chars().take(max_chars).collect();
    if flat.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn send(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>, action: &str, args: Value, ack: &str) {
    let Some(net) = net else {
        ui.toast = "还没连上 Hub，口径暂不可用".into();
        return;
    };
    let id = format!("{PREFIX}{}", rumi_core::protocol::nid());
    let sent = net.try_send(ClientMsg::Note {
        id,
        action: action.into(),
        args,
    });
    if sent.is_err() {
        ui.toast = "口径请求没发出去，稍后再试".into();
    } else {
        ui.toast = ack.into();
    }
}

/// `/口径`、`/口径 确认 <id>`、`/口径 撤销 <id>`、`/口径 查看 <id>`。
pub(super) fn command(ui: &mut UiState, arg: &str, net: Option<&mpsc::Sender<ClientMsg>>) {
    let mut parts = arg.split_whitespace();
    let action = parts.next().unwrap_or("");
    let id = parts.next().unwrap_or("");
    if parts.next().is_some() {
        ui.toast = "用法：/口径 | /口径 确认 <id> | /口径 撤销 <id> | /口径 查看 <id>".into();
        return;
    }
    match action {
        "" | "列表" | "list" => send(
            ui,
            net,
            "decision_list",
            json!({"action": "decision_list", "status": "all"}),
            "正在读取口径账…",
        ),
        "查看" | "show" | "看" => {
            if id.is_empty() {
                ui.toast = "用法：/口径 查看 <口径卡 id>".into();
            } else {
                send(
                    ui,
                    net,
                    "decision_show",
                    json!({"action": "decision_show", "id": id}),
                    "正在读取口径卡…",
                );
            }
        }
        "确认" | "confirm" => {
            if id.is_empty() {
                ui.toast = "用法：/口径 确认 <口径卡 id>".into();
            } else {
                let who = ui.name.clone();
                send(
                    ui,
                    net,
                    "decision_confirm",
                    json!({"action": "decision_confirm", "id": id, "confirmed_by": who}),
                    "正在确认口径卡…",
                );
            }
        }
        "撤销" | "retract" => {
            if id.is_empty() {
                ui.toast = "用法：/口径 撤销 <口径卡 id>".into();
            } else {
                send(
                    ui,
                    net,
                    "decision_retract",
                    json!({"action": "decision_retract", "id": id}),
                    "正在撤销口径卡…",
                );
            }
        }
        _ => {
            ui.toast = "用法：/口径 | /口径 确认 <id> | /口径 撤销 <id> | /口径 查看 <id>".into();
        }
    }
}

fn status_label(status: &str) -> &'static str {
    match status {
        "draft" => "草案",
        "active" => "生效",
        "superseded" => "已替代",
        "retracted" => "已撤销",
        _ => "口径",
    }
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "goal" => "目标",
        "metric" => "指标",
        "rule" => "规则",
        _ => "口径",
    }
}

fn affected_lines(value: &Value, out: &mut String) {
    let tasks = value
        .get("affected_tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let crons = value
        .get("affected_crons")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if tasks.is_empty() && crons.is_empty() {
        return;
    }
    out.push_str("\n仍钉着旧版、需要核对更新：");
    for task in tasks {
        out.push_str(&format!(
            "\n- 任务 {}「{}」（{}）",
            task.get("id").and_then(Value::as_str).unwrap_or(""),
            task.get("title").and_then(Value::as_str).unwrap_or(""),
            task.get("status").and_then(Value::as_str).unwrap_or("")
        ));
    }
    let paused: Vec<&str> = value
        .get("paused_crons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for cron in crons {
        let id = cron.get("id").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!(
            "\n- 定时任务 {}「{}」{}",
            id,
            cron.get("name").and_then(Value::as_str).unwrap_or(""),
            if paused.contains(&id) { "（已自动暂停）" } else { "" }
        ));
    }
}

fn detail(decision: &Value) -> String {
    let status = decision.get("status").and_then(Value::as_str).unwrap_or("");
    let kind = decision.get("kind").and_then(Value::as_str).unwrap_or("");
    let mut out = format!(
        "[{}] {}（v{}）\n{} · {} · {}\n{}\n依据：{}",
        status_label(status),
        decision.get("id").and_then(Value::as_str).unwrap_or(""),
        decision.get("revision").and_then(Value::as_u64).unwrap_or(0),
        decision.get("scope").and_then(Value::as_str).unwrap_or(""),
        kind_label(kind),
        decision.get("title").and_then(Value::as_str).unwrap_or(""),
        decision.get("statement").and_then(Value::as_str).unwrap_or(""),
        decision.get("evidence").and_then(Value::as_str).unwrap_or("")
    );
    let supersedes = decision.get("supersedes").and_then(Value::as_str).unwrap_or("");
    if !supersedes.is_empty() {
        out.push_str(&format!("\n替代：{supersedes}"));
    }
    let superseded_by = decision.get("superseded_by").and_then(Value::as_str).unwrap_or("");
    if !superseded_by.is_empty() {
        out.push_str(&format!("\n已被替代为：{superseded_by}"));
    }
    if status == "draft" {
        out.push_str(&format!(
            "\n确认生效：/口径 确认 {}",
            decision.get("id").and_then(Value::as_str).unwrap_or("")
        ));
    }
    out
}

fn render_list(value: &Value) -> String {
    let items = value
        .get("decisions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if items.is_empty() {
        return "口径账还是空的。用户明确拍板项目目标、规则或指标定义后，可让我提出草案，再用 /口径 确认。".into();
    }
    let mut out = format!("项目口径账（{} 张）", items.len());
    for decision in items {
        let status = decision.get("status").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!(
            "\n\n[{}] {}（v{}） {} · {} · {}",
            status_label(status),
            decision.get("id").and_then(Value::as_str).unwrap_or(""),
            decision.get("revision").and_then(Value::as_u64).unwrap_or(0),
            decision.get("scope").and_then(Value::as_str).unwrap_or(""),
            kind_label(decision.get("kind").and_then(Value::as_str).unwrap_or("")),
            decision.get("title").and_then(Value::as_str).unwrap_or("")
        ));
        out.push_str(&format!(
            "\n  {}",
            clip(decision.get("statement").and_then(Value::as_str).unwrap_or(""), 240)
        ));
        if status == "draft" {
            out.push_str(&format!(
                "\n  确认：/口径 确认 {}",
                decision.get("id").and_then(Value::as_str).unwrap_or("")
            ));
        }
    }
    out
}

/// 处理 `/口径` 请求的 NoteResult；字节对齐由调用方按请求前缀分流。
pub(super) fn apply_result(ui: &mut UiState, _id: &str, result: Option<Value>, error: Option<String>) {
    let text = if let Some(message) = error {
        format!("口径操作失败：{message}")
    } else {
        let Some(value) = result else {
            return;
        };
        if value.get("decisions").and_then(Value::as_array).is_some() {
            render_list(&value)
        } else if let Some(decision) = value.get("decision") {
            let mut out = value
                .get("note")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| detail(decision));
            if value.get("note").is_some() {
                out.push('\n');
                out.push_str(&detail(decision));
            }
            affected_lines(&value, &mut out);
            out
        } else {
            value
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or("口径操作完成")
                .to_string()
        }
    };
    ui.bubbles.push(super::reconnect::sys_bubble(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_marks_drafts_and_shows_confirm_command() {
        let value = json!({"decisions":[
            {"id":"dc-1","revision":1,"scope":"餐饮","kind":"metric","title":"有效用例","statement":"分母按 197","evidence":"用户原话","status":"draft"},
            {"id":"dc-2","revision":2,"scope":"global","kind":"goal","title":"以覆盖为准","statement":"Issue 只监控","evidence":"会议","status":"active"}
        ]});
        let text = render_list(&value);
        assert!(text.contains("[草案] dc-1"));
        assert!(text.contains("/口径 确认 dc-1"));
        assert!(text.contains("[生效] dc-2"));
        assert!(!text.contains("/口径 确认 dc-2"));
    }

    #[test]
    fn confirm_detail_lists_superseded_dependents() {
        let value = json!({
            "note":"口径卡 dc-2 已生效（v2），替代 dc-1；旧版任务/定时任务需核对更新",
            "decision":{"id":"dc-2","revision":2,"scope":"餐饮","kind":"metric","title":"有效用例","statement":"分母按 197","evidence":"用户原话","status":"active","supersedes":"dc-1"},
            "affected_tasks":[{"id":"t-1","title":"跑全量","status":"doing"}],
            "affected_crons":[{"id":"c-1","name":"每日巡检"}],
            "paused_crons":["c-1"]
        });
        let mut out = value["note"].as_str().unwrap().to_string();
        out.push('\n'); out.push_str(&detail(&value["decision"])); affected_lines(&value, &mut out);
        assert!(out.contains("替代：dc-1"));
        assert!(out.contains("任务 t-1「跑全量」（doing）"));
        assert!(out.contains("定时任务 c-1「每日巡检」（已自动暂停）"));
    }

    #[test]
    fn empty_ledger_has_a_useful_hint() {
        let text = render_list(&json!({"decisions":[]}));
        assert!(text.contains("口径账还是空的"));
        assert!(text.contains("/口径 确认"));
    }
}
