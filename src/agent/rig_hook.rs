//! Rig 循环的可观测性：房间步骤、轮次日志，以及工具返回截断。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, OutcomeAction, OutcomeEvent,
};
use rig_core::effect::EffectKind;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::archive::Rec;
use crate::agent::llm::Ev;
use rumi_core::protocol::{now_ms, ExecutionState};

/// 回给模型的工具输出上限（字符）。超过则截断，避免把整段结果送进下一次补全。
pub(crate) const TOOL_RESULT_MAX_CHARS: usize = 48 * 1024;
/// 写进轮次日志的失败原因上限（字符）。正文已经过脱敏。
const LOG_REASON_MAX_CHARS: usize = 240;

struct Pending {
    started: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Completion {
        turn: usize,
        input_bytes: usize,
    },
    Tool {
        turn: usize,
        arg_bytes: usize,
    },
}

pub(crate) struct ObservabilityHook {
    tx: mpsc::Sender<Ev>,
    rec: Option<Arc<Rec>>,
    pending: Mutex<HashMap<u64, Pending>>,
    inflight_tools: Mutex<HashMap<u64, String>>,
}

impl ObservabilityHook {
    pub(crate) fn new(tx: mpsc::Sender<Ev>, rec: Option<Arc<Rec>>) -> Self {
        Self {
            tx,
            rec,
            pending: Mutex::new(HashMap::new()),
            inflight_tools: Mutex::new(HashMap::new()),
        }
    }

    fn log_event(&self, payload: Value) {
        let Some(rec) = &self.rec else {
            return;
        };
        rec.event(&payload.to_string());
    }

    fn log_section(&self, name: &str, payload: &Value) {
        let Some(rec) = &self.rec else {
            return;
        };
        rec.section(name, &payload.to_string());
    }

    async fn emit(&self, ev: Ev) {
        let _ = self.tx.send(ev).await;
    }
}

impl AgentHook for ObservabilityHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let prompt_bytes = encoded_len(&event.prompt);
        let history_bytes: usize = event
            .history
            .iter()
            .map(|message| encoded_len(message))
            .sum();
        self.log_event(json!({
            "type": "rig.completion",
            "phase": "prepare",
            "turn": event.turn,
            "history_messages": event.history.len(),
            "prompt_bytes": prompt_bytes,
            "history_bytes": history_bytes,
            "input_bytes": prompt_bytes.saturating_add(history_bytes),
        }));
        CompletionCallAction::Continue
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        match event.kind {
            EffectKind::Completion { request, .. } => {
                let input_bytes = encoded_len(request);
                self.pending.lock().unwrap().insert(
                    event.id.as_u64(),
                    Pending {
                        started: Instant::now(),
                        kind: PendingKind::Completion {
                            turn: event.turn,
                            input_bytes,
                        },
                    },
                );
                self.log_event(json!({
                    "type": "rig.completion",
                    "phase": "start",
                    "turn": event.turn,
                    "input_bytes": input_bytes,
                }));
                self.emit(Ev::Status(completion_status_text(event.turn)))
                    .await;
                self.emit(Ev::Execution(ExecutionState::Running)).await;
            }
            EffectKind::ToolCall { name, args } => {
                let arg_bytes = args.len();
                self.pending.lock().unwrap().insert(
                    event.id.as_u64(),
                    Pending {
                        started: Instant::now(),
                        kind: PendingKind::Tool {
                            turn: event.turn,
                            arg_bytes,
                        },
                    },
                );
                self.inflight_tools
                    .lock()
                    .unwrap()
                    .insert(event.id.as_u64(), name.clone());
                self.log_event(json!({
                    "type": "rig.tool",
                    "phase": "start",
                    "turn": event.turn,
                    "tool": name,
                    "arg_bytes": arg_bytes,
                }));
                self.emit(Ev::Status(format!("正在{}", tool_display_name(&name))))
                    .await;
                self.emit(Ev::Execution(ExecutionState::ToolWait {
                    tool: name.clone(),
                    started_ms: now_ms(),
                }))
                .await;
            }
            _ => {}
        }
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        let pending = self.pending.lock().unwrap().remove(&event.id.as_u64());
        let elapsed_ms = pending
            .as_ref()
            .map(|pending| pending.started.elapsed().as_millis() as u64)
            .unwrap_or(0);

        match event.kind {
            EffectKind::ToolCall { name, args } => {
                self.inflight_tools
                    .lock()
                    .unwrap()
                    .remove(&event.id.as_u64());
                let arg_bytes = pending
                    .as_ref()
                    .map(|pending| match &pending.kind {
                        PendingKind::Tool { arg_bytes, .. } => *arg_bytes,
                        _ => args.len(),
                    })
                    .unwrap_or_else(|| args.len());
                let turn = pending
                    .as_ref()
                    .map(|pending| match &pending.kind {
                        PendingKind::Tool { turn, .. } => *turn,
                        _ => event.turn,
                    })
                    .unwrap_or(event.turn);

                let failed = event.outcome.is_err()
                    || event.tool_result().is_some_and(|result| result.is_error());
                let raw = tool_output_text(event);
                let original_bytes = raw.len();
                let (clipped, truncated) = clip_tool_result(&raw, TOOL_RESULT_MAX_CHARS);

                self.log_event(json!({
                    "type": "rig.tool",
                    "phase": "end",
                    "turn": turn,
                    "tool": name,
                    "arg_bytes": arg_bytes,
                    "output_bytes": original_bytes,
                    "truncated": truncated,
                    "elapsed_ms": elapsed_ms,
                    "success": !failed,
                }));

                let result = tool_event_result(failed, truncated, elapsed_ms);
                let action = tool_action_name(&name);
                self.emit(Ev::ToolEvent {
                    action: action.clone(),
                    target: String::new(),
                    result: result.clone(),
                })
                .await;
                self.emit(Ev::Status(tool_completion_status(&action, &result)))
                    .await;
                let active_tool = self.inflight_tools.lock().unwrap().values().min().cloned();
                if let Some(name) = active_tool {
                    self.emit(Ev::Status(format!("正在{}", tool_display_name(&name))))
                        .await;
                } else {
                    self.emit(Ev::Execution(ExecutionState::Running)).await;
                    self.emit(Ev::Status("正在整理结果中".into())).await;
                }

                if truncated {
                    OutcomeAction::rewrite_tool_result(&event, clipped)
                } else {
                    OutcomeAction::Proceed
                }
            }
            EffectKind::Completion { .. } => {
                let input_bytes = pending.as_ref().and_then(|pending| match pending.kind {
                    PendingKind::Completion { input_bytes, .. } => Some(input_bytes),
                    _ => None,
                });
                let turn = pending
                    .as_ref()
                    .and_then(|pending| match pending.kind {
                        PendingKind::Completion { turn, .. } => Some(turn),
                        _ => None,
                    })
                    .unwrap_or(event.turn);
                let (success, http_status, error, usage) = match event.outcome {
                    Ok(answered) => {
                        let usage = event.completion().map(|response| {
                            json!({
                                "input_tokens": response.usage.input_tokens,
                                "output_tokens": response.usage.output_tokens,
                                "total_tokens": response.usage.total_tokens,
                            })
                        });
                        let _ = answered;
                        (true, None, None, usage)
                    }
                    Err(report) => (
                        false,
                        report.http_status,
                        Some(sanitize_log_text(&clip_chars(
                            &report.message,
                            LOG_REASON_MAX_CHARS,
                        ))),
                        None,
                    ),
                };
                let payload = json!({
                    "type": "rig.completion",
                    "phase": "end",
                    "turn": turn,
                    "input_bytes": input_bytes,
                    "elapsed_ms": elapsed_ms,
                    "success": success,
                    "http_status": http_status,
                    "error": error,
                    "usage": usage,
                });
                self.log_event(payload.clone());
                self.log_section("rig_completion", &payload);
                OutcomeAction::Proceed
            }
            _ => OutcomeAction::Proceed,
        }
    }
}

fn encoded_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(0)
}

fn tool_output_text(event: OutcomeEvent<'_>) -> String {
    if let Some(result) = event.tool_result() {
        return result.output().render();
    }
    if let Err(report) = event.outcome {
        return report.message.clone();
    }
    String::new()
}

pub(crate) fn clip_tool_result(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false);
    }
    let kept: String = text.chars().take(max_chars).collect();
    let notice = format!(
        "\n…（已截断：原始 {} 字节，已保留前 {} 字。请分段读取，或用 since/last_seq 续读。）",
        text.len(),
        max_chars
    );
    (format!("{kept}{notice}"), true)
}

pub(crate) fn tool_event_result(failed: bool, truncated: bool, elapsed_ms: u64) -> String {
    match (failed, truncated) {
        (true, _) => format!("失败（{}ms）", elapsed_ms.max(1)),
        (false, true) => format!("完成（已截断，{}ms）", elapsed_ms.max(1)),
        (false, false) => format!("完成（{}ms）", elapsed_ms.max(1)),
    }
}

pub(crate) fn completion_status_text(turn: usize) -> String {
    if turn <= 1 {
        "正在思考中".into()
    } else {
        format!("第 {turn} 轮思考中")
    }
}

pub(crate) fn tool_action_name(name: &str) -> String {
    match normalized_tool_name(name).as_str() {
        "rumi_aide" => "查询/操作 AIDE".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_assign" => "派发任务".into(),
        "rumi_reach" => "到达设备".into(),
        "rumi_task" => "管理任务".into(),
        "rumi_plan" => "更新计划".into(),
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
        "search" => "检索代码".into(),
        "list" => "列出文件".into(),
        "shell" => "执行命令".into(),
        _ => {
            let shown = one_line_tool_name(name);
            if shown.is_empty() {
                "调用".into()
            } else {
                shown
            }
        }
    }
}

pub(crate) fn tool_display_name(name: &str) -> String {
    let action: String = match normalized_tool_name(name).as_str() {
        "rumi_aide" => "查询/操作 AIDE".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_assign" => "派发任务".into(),
        "rumi_reach" => "到达设备".into(),
        "rumi_task" => "管理任务".into(),
        "rumi_plan" => "更新计划".into(),
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
        "search" => "检索代码".into(),
        "list" => "列出文件".into(),
        "shell" => "执行命令".into(),
        _ => {
            return crate::agent::llm::safe_tool_name(name)
                .map_or_else(|| "调用工具".into(), |shown| format!("调用工具 {shown}"));
        }
    };
    match crate::agent::llm::safe_tool_name(name) {
        Some(name) => format!("{action}（{name}）"),
        None => action,
    }
}

pub(crate) fn tool_completion_status(action: &str, result: &str) -> String {
    format!("{action} · {result}")
}

fn one_line_tool_name(name: &str) -> String {
    name.lines().next().unwrap_or("").trim().to_string()
}

fn normalized_tool_name(name: &str) -> String {
    let trimmed = one_line_tool_name(name);
    trimmed
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(trimmed.as_str())
        .to_ascii_lowercase()
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 轮次日志只保留脱敏后的短文本：去掉 URL、认证头和常见密钥形态。
pub(crate) fn sanitize_log_text(text: &str) -> String {
    text.lines()
        .map(sanitize_log_line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn sanitize_log_line(line: &str) -> String {
    let trimmed = line.trim_start().to_ascii_lowercase();
    const HEADER_PREFIXES: &[&str] = &[
        "authorization:",
        "proxy-authorization:",
        "cookie:",
        "set-cookie:",
        "x-api-key:",
        "api-key:",
        "x-rumi-token:",
        "x-auth-secret:",
        "token:",
    ];
    if HEADER_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        let name = line.split(':').next().unwrap_or("header");
        return format!("{name}: [REDACTED]");
    }
    let mut text = redact_urls(line);
    text = redact_kv(&text, "api_key=");
    text = redact_kv(&text, "apikey=");
    text = redact_kv(&text, "token=");
    text = redact_kv(&text, "password=");
    text = redact_kv(&text, "secret=");
    text = redact_kv(&text, "magic_link=");
    text = redact_prefix(&text, "Bearer ");
    text = redact_prefix(&text, "bearer ");
    text = redact_prefix(&text, "sk-");
    text = redact_prefix(&text, "ghp_");
    text = redact_prefix(&text, "github_pat_");
    text = redact_prefix(&text, "xoxb-");
    text = redact_prefix(&text, "xoxp-");
    text
}

fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(len) = url_prefix_len(&text[i..]) {
            out.push_str("[url]");
            i += len;
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn url_prefix_len(rest: &str) -> Option<usize> {
    const SCHEMES: &[&str] = &["https://", "http://", "wss://", "ws://"];
    let lower = rest.to_ascii_lowercase();
    let scheme = SCHEMES.iter().find(|scheme| lower.starts_with(*scheme))?;
    let mut end = scheme.len();
    for (offset, ch) in rest[scheme.len()..].char_indices() {
        if ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '>') {
            end = scheme.len() + offset;
            break;
        }
        end = scheme.len() + offset + ch.len_utf8();
    }
    Some(end)
}

fn redact_kv(text: &str, key: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let key_lower = key.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(pos) = lower[search..].find(&key_lower) {
        let start = search + pos;
        out.push_str(&text[last..start + key.len()]);
        out.push_str("[REDACTED]");
        let value_start = start + key.len();
        let mut end = text.len();
        for (offset, ch) in text[value_start..].char_indices() {
            if ch.is_ascii_whitespace() || matches!(ch, '&' | '"' | '\'' | ',' | ';') {
                end = value_start + offset;
                break;
            }
        }
        last = end;
        search = end;
    }
    out.push_str(&text[last..]);
    out
}

fn redact_prefix(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(pos) = text[search..].find(prefix) {
        let start = search + pos;
        out.push_str(&text[last..start + prefix.len()]);
        out.push_str("[REDACTED]");
        let value_start = start + prefix.len();
        let mut end = text.len();
        for (offset, ch) in text[value_start..].char_indices() {
            if ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ',' | ';') {
                end = value_start + offset;
                break;
            }
        }
        last = end;
        search = end;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clip_tool_result_keeps_short_text() {
        let text = "fictional-short-output";
        let (clipped, truncated) = clip_tool_result(text, TOOL_RESULT_MAX_CHARS);
        assert_eq!(clipped, text);
        assert!(!truncated);
    }

    #[test]
    fn clip_tool_result_notes_original_bytes() {
        let text = "fictional-".repeat(80);
        let (clipped, truncated) = clip_tool_result(&text, 32);
        assert!(truncated);
        assert!(clipped.contains("已截断"));
        assert!(clipped.contains(&format!("原始 {} 字节", text.len())));
        assert!(clipped.contains("since/last_seq"));
        let kept: String = text.chars().take(32).collect();
        assert!(clipped.starts_with(&kept));
        assert!(clipped.chars().count() > 32);
    }

    #[test]
    fn tool_event_result_is_short_status() {
        assert_eq!(tool_event_result(false, false, 12), "完成（12ms）");
        assert_eq!(tool_event_result(false, true, 9), "完成（已截断，9ms）");
        assert_eq!(tool_event_result(true, true, 0), "失败（1ms）");
    }

    #[test]
    fn tool_display_name_maps_builtin_rumi_tools() {
        assert_eq!(
            tool_display_name("rumi_aide"),
            "查询/操作 AIDE（rumi_aide）"
        );
        assert_eq!(
            tool_display_name("rumi_devices"),
            "查询设备（rumi_devices）"
        );
        assert_eq!(tool_display_name("rumi_assign"), "派发任务（rumi_assign）");
        assert_eq!(tool_display_name("rumi_reach"), "到达设备（rumi_reach）");
        assert_eq!(tool_display_name("rumi_task"), "管理任务（rumi_task）");
        assert_eq!(tool_display_name("rumi_plan"), "更新计划（rumi_plan）");
        assert_eq!(tool_display_name("custom_tool"), "调用工具 custom_tool");
        assert_eq!(tool_display_name("read"), "读取文件（read）");
        assert_eq!(tool_display_name("search"), "检索代码（search）");
        assert_eq!(tool_display_name("bad\nsecret"), "调用工具");
        assert_eq!(
            tool_completion_status("查询设备状态", "完成（12ms）"),
            "查询设备状态 · 完成（12ms）"
        );
    }

    #[test]
    fn completion_status_text_shows_round_number_after_first_round() {
        assert_eq!(completion_status_text(1), "正在思考中");
        assert_eq!(completion_status_text(2), "第 2 轮思考中");
    }

    #[test]
    fn sanitize_log_text_strips_secrets_and_urls() {
        let raw = "\
authorization: fictional-header-value
token=fictional-token-value
Bearer fictional-bearer-value
sk-fictional-key
see https://aide.example.test/session?magic_link=fictional-link and ws://hub.example.test/path
magic_link=fictional-link";
        let clean = sanitize_log_text(raw);
        assert!(!clean.contains("fictional-header-value"));
        assert!(!clean.contains("fictional-token-value"));
        assert!(!clean.contains("fictional-bearer-value"));
        assert!(!clean.contains("fictional-key"));
        assert!(!clean.contains("fictional-link"));
        assert!(!clean.to_ascii_lowercase().contains("https://"));
        assert!(!clean.to_ascii_lowercase().contains("ws://"));
        assert!(clean.contains("[REDACTED]"));
        assert!(clean.contains("[url]"));
    }

    #[test]
    fn turn_log_records_sizes_not_bodies() {
        let dir = crate::test_util::scratch();
        let rec = crate::agent::archive::open_turn(
            &dir,
            "fictional-turn-1",
            "fictional-asker",
            "fictional prompt",
        )
        .unwrap();
        rec.event(
            &json!({
                "type": "rig.tool",
                "phase": "end",
                "turn": 1,
                "tool": "fictional-tool",
                "arg_bytes": 12,
                "output_bytes": 48000,
                "truncated": true,
                "elapsed_ms": 15,
                "success": true,
            })
            .to_string(),
        );
        rec.section(
            "rig_completion",
            &json!({
                "type": "rig.completion",
                "phase": "end",
                "turn": 1,
                "input_bytes": 2048,
                "elapsed_ms": 30,
                "success": false,
                "http_status": 413,
                "error": sanitize_log_text("413 at https://gateway.example.test/v1"),
            })
            .to_string(),
        );
        let text = std::fs::read_to_string(rec.turn_path()).unwrap();
        assert!(text.contains("\"tool\":\"fictional-tool\""));
        assert!(text.contains("\"output_bytes\":48000"));
        assert!(text.contains("\"truncated\":true"));
        assert!(text.contains("\"http_status\":413"));
        assert!(text.contains("--- rig_completion"));
        assert!(!text.contains("https://"));
        assert!(!text.contains("secret-body"));
        assert!(!text.contains("authorization"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
