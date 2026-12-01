//! Rig 循环的可观测性：房间步骤、轮次日志，以及工具返回截断。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, OutcomeAction, OutcomeEvent,
};
use rig_core::completion::CompletionResponse;
use rig_core::effect::EffectKind;
use rig_core::message::AssistantContent;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::archive::Rec;
use crate::agent::llm::Ev;
use rumi_core::protocol::{now_ms, ExecutionState};

/// 回给模型的工具输出上限（字符）。超过则截断，避免把整段结果送进下一次补全。
pub(crate) const TOOL_RESULT_MAX_CHARS: usize = 48 * 1024;
/// 写进轮次日志的失败原因上限（字符）。正文已经过脱敏。
const LOG_REASON_MAX_CHARS: usize = 240;
/// 工具事件目标摘要上限（低于 dispatch_log 的 96 字符校验上限）。
const TOOL_TARGET_MAX_CHARS: usize = 80;

struct Pending {
    started: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Completion { turn: usize, input_bytes: usize },
    Tool { turn: usize, arg_bytes: usize },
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

                let mut entry = json!({
                    "type": "rig.tool",
                    "phase": "end",
                    "turn": turn,
                    "tool": name,
                    "arg_bytes": arg_bytes,
                    "output_bytes": original_bytes,
                    "truncated": truncated,
                    "elapsed_ms": elapsed_ms,
                    "success": !failed,
                });
                if failed {
                    // 失败时留下脱敏后的报错和参数字段名（不含参数值），事后能直接定位原因。
                    entry["error"] = json!(clip_chars(
                        sanitize_log_text(&raw).trim(),
                        TOOL_FAILURE_LOG_MAX_CHARS
                    ));
                    entry["arg_keys"] = json!(tool_arg_keys(args));
                    let action = tool_arg_action(args);
                    entry["sig"] = json!(crate::dispatch_log::health::failure_sig(
                        &name,
                        &action,
                        entry["error"].as_str().unwrap_or_default(),
                    ));
                    if !action.is_empty() {
                        entry["action"] = json!(action);
                    }
                }
                self.log_event(entry);

                let result = tool_event_result(failed, truncated, elapsed_ms);
                let action = tool_action_name(&name);
                let target = tool_event_target(&name, args);
                self.emit(Ev::ToolEvent {
                    action: action.clone(),
                    target,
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
                let (success, http_status, error, usage, thinking_note) = match event.outcome {
                    Ok(answered) => {
                        let response = event.completion();
                        let usage = response.map(|response| {
                            json!({
                                "input_tokens": response.usage.input_tokens,
                                "output_tokens": response.usage.output_tokens,
                                "total_tokens": response.usage.total_tokens,
                            })
                        });
                        let thinking_note =
                            response.and_then(|response| completion_thinking_note(turn, response));
                        let _ = answered;
                        (true, None, None, usage, thinking_note)
                    }
                    Err(report) => (
                        false,
                        report.http_status,
                        Some(sanitize_log_text(&clip_chars(
                            &report.message,
                            LOG_REASON_MAX_CHARS,
                        ))),
                        None,
                        None,
                    ),
                };
                if let Some(note) = &thinking_note {
                    self.emit(Ev::Milestone(note.clone())).await;
                }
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
                    "thinking_note": thinking_note,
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
    let _ = turn;
    "正在思考中".into()
}

pub(crate) fn tool_action_name(name: &str) -> String {
    match normalized_tool_name(name).as_str() {
        "rumi_aide" => "查询/操作 AIDE".into(),
        "rumi_bot" => "管理 Bot".into(),
        "rumi_cron" => "管理定时".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_note" => "管理笔记".into(),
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
        "rumi_bot" => "管理 Bot".into(),
        "rumi_cron" => "管理定时".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_note" => "管理笔记".into(),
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

/// 从单轮模型返回中提取脱敏后的推理/思路摘要，写入进行中任务的步骤明细。
pub(crate) fn completion_thinking_note(
    turn: usize,
    response: &CompletionResponse,
) -> Option<String> {
    let mut reasoning_parts = Vec::new();
    let mut prose_parts = Vec::new();
    let mut tools = Vec::new();

    for item in &response.choice {
        match item {
            AssistantContent::Reasoning(reasoning) if !reasoning.redacted => {
                let text = reasoning.text.trim();
                if !text.is_empty() {
                    reasoning_parts.push(text.to_string());
                }
            }
            AssistantContent::Text(text) => {
                let (thinks, prose) = extract_think_blocks(&text.text);
                reasoning_parts.extend(thinks);
                if !prose.is_empty() {
                    prose_parts.push(prose);
                }
            }
            AssistantContent::ToolCall(call) => {
                let label = tool_action_name(&call.function.name);
                if !tools.contains(&label) {
                    tools.push(label);
                }
            }
            _ => {}
        }
    }

    let has_tools = !tools.is_empty();
    let (kind, raw_body) = if !reasoning_parts.is_empty() {
        let mut combined = reasoning_parts.join("\n");
        if has_tools && !prose_parts.is_empty() {
            let prose = prose_parts.join("\n");
            if !combined.contains(&prose) {
                combined.push('\n');
                combined.push_str(&prose);
            }
        }
        ("推理", combined)
    } else if has_tools && !prose_parts.is_empty() {
        ("思路", prose_parts.join("\n"))
    } else {
        return None;
    };

    let body = format_thinking_body(&raw_body);
    if body.is_empty() {
        return None;
    }
    let turn_label = turn.max(1);
    let header = if has_tools {
        let shown: Vec<&str> = tools.iter().take(3).map(String::as_str).collect();
        let suffix = if tools.len() > 3 {
            format!(" 等 {} 项", tools.len())
        } else {
            String::new()
        };
        format!("第 {turn_label} 轮{kind} → {}{suffix}", shown.join("、"))
    } else {
        format!("第 {turn_label} 轮{kind}")
    };
    Some(format!("{header}\n{body}"))
}

fn extract_think_blocks(text: &str) -> (Vec<String>, String) {
    let mut thinks = Vec::new();
    let mut prose = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<think>") else {
            prose.push_str(rest);
            break;
        };
        prose.push_str(&rest[..start]);
        let after = &rest[start + "<think>".len()..];
        let Some(end) = after.find("</think>") else {
            let trimmed = after.trim();
            if !trimmed.is_empty() {
                thinks.push(trimmed.to_string());
            }
            break;
        };
        let block = after[..end].trim();
        if !block.is_empty() {
            thinks.push(block.to_string());
        }
        rest = &after[end + "</think>".len()..];
    }
    (thinks, prose.trim().to_string())
}

fn format_thinking_body(raw: &str) -> String {
    sanitize_log_text(raw)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

const TOOL_FAILURE_LOG_MAX_CHARS: usize = 300;

/// 工具入参的顶层字段名；不是 JSON 对象时标出类型，便于区分“参数缺失”和“JSON 坏了”。
fn tool_arg_keys(args: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(args) {
        Ok(Value::Object(map)) => map.keys().cloned().collect(),
        Ok(_) => vec!["<非对象>".into()],
        Err(_) => vec!["<不是合法 JSON>".into()],
    }
}

/// 工具入参里的 action 字段（多动作工具的子命令），用于失败签名；没有则为空。
fn tool_arg_action(args: &str) -> String {
    serde_json::from_str::<Value>(args)
        .ok()
        .and_then(|value| {
            value
                .get("action")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .map(|action| clip_chars(action.trim(), 40))
        .unwrap_or_default()
}

/// 从工具入参 JSON 中提取脱敏后的短目标，写入任务事件标题以便追溯。
pub(crate) fn tool_event_target(name: &str, args: &str) -> String {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(args) else {
        return String::new();
    };
    let field = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|key| {
            map.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(ToString::to_string)
        })
    };
    let raw = match normalized_tool_name(name).as_str() {
        "read" | "write" | "edit" | "list" => field(&["path", "file_path", "dir"]),
        "search" => match (field(&["pattern", "query"]), field(&["path", "paths"])) {
            (Some(pat), Some(path)) => Some(format!("{pat} ({path})")),
            (Some(pat), None) => Some(pat),
            (None, Some(path)) => Some(path),
            (None, None) => None,
        },
        "shell" => field(&["command", "cmd"]),
        "rumi_aide" => {
            join_action_target(field(&["action"]), field(&["session_id", "title", "query"]))
        }
        "rumi_task" => join_action_target(field(&["action"]), field(&["task_id", "id"])),
        "rumi_note" => join_action_target(
            field(&["action"]),
            field(&["name", "new_name", "target", "path"]),
        ),
        "rumi_cron" | "rumi_bot" | "rumi_devices" | "rumi_reach" => {
            join_action_target(field(&["action"]), field(&["id", "name", "device"]))
        }
        "rumi_plan" => field(&["title", "summary"]),
        _ => field(&[
            "action",
            "path",
            "file_path",
            "pattern",
            "query",
            "command",
            "name",
            "id",
        ]),
    };
    let Some(raw) = raw else {
        return String::new();
    };
    let clean = sanitize_log_text(&raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    clip_chars(clean.trim(), TOOL_TARGET_MAX_CHARS)
}

fn join_action_target(action: Option<String>, target: Option<String>) -> Option<String> {
    match (action, target) {
        (Some(a), Some(t)) => Some(format!("{a} {t}")),
        (Some(a), None) => Some(a),
        (None, Some(t)) => Some(t),
        (None, None) => None,
    }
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

    fn mock_completion(choice: Value) -> CompletionResponse {
        serde_json::from_value(json!({
            "choice": choice,
            "usage": { "input_tokens": 10, "output_tokens": 20, "total_tokens": 30 },
            "origin": { "api": "openai", "provider": "openai", "model": "fictional" },
            "raw": null
        }))
        .expect("valid mock completion response")
    }

    #[test]
    fn completion_thinking_note_captures_reasoning_and_planned_tools() {
        let resp = mock_completion(json!([
            { "type": "reasoning", "text": "先核对配置路径，token=secret-123\n再查日志定位根因" },
            {
                "type": "toolcall",
                "id": { "provider": "call_1" },
                "function": { "name": "search", "arguments": { "pattern": "foo" } }
            }
        ]));
        let note = completion_thinking_note(2, &resp).expect("should emit thinking note");
        assert!(note.starts_with("第 2 轮推理 → 检索代码\n"));
        assert!(note.contains("先核对配置路径，token=[REDACTED]"));
        assert!(note.contains("再查日志定位根因"));
        assert!(!note.contains("secret-123"));
    }

    #[test]
    fn completion_thinking_note_keeps_full_long_reasoning() {
        let long_reasoning = (1..=15)
            .map(|i| format!("第 {i} 条推理分析：{}", "内容".repeat(30)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(long_reasoning.chars().count() > 800);
        let resp = mock_completion(json!([
            { "type": "reasoning", "text": long_reasoning }
        ]));
        let note = completion_thinking_note(1, &resp).expect("should emit full note");
        assert!(note.contains("第 1 条推理分析："));
        assert!(note.contains("第 15 条推理分析："));
        assert!(!note.ends_with('…'));
    }

    #[test]
    fn completion_thinking_note_handles_think_tags_and_skips_plain_final_answer() {
        let with_think = mock_completion(json!([
            { "type": "text", "text": "<think>对比 A/B 两种方案，选 A</think>\n最终结论" }
        ]));
        let note = completion_thinking_note(3, &with_think).expect("should extract think block");
        assert_eq!(note, "第 3 轮推理\n对比 A/B 两种方案，选 A");

        let plain_final = mock_completion(json!([
            { "type": "text", "text": "最终结论" }
        ]));
        assert!(completion_thinking_note(3, &plain_final).is_none());
    }

    #[test]
    fn tool_event_target_extracts_sanitized_targets() {
        assert_eq!(
            tool_event_target("read", r#"{"path":"src/agent/rig_hook.rs"}"#),
            "src/agent/rig_hook.rs"
        );
        assert_eq!(
            tool_event_target("search", r#"{"pattern":"on_outcome","path":"src/agent"}"#),
            "on_outcome (src/agent)"
        );
        assert_eq!(
            tool_event_target(
                "rumi_task",
                r#"{"action":"show","task_id":"1a2262ffa71-105"}"#
            ),
            "show 1a2262ffa71-105"
        );
        let shell_target = tool_event_target(
            "shell",
            r#"{"command":"curl -H token=abc https://example.test/x"}"#,
        );
        assert!(!shell_target.contains("abc"));
        assert!(shell_target.contains("[REDACTED]"));
        assert!(shell_target.contains("[url]"));
    }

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
        assert_eq!(tool_display_name("rumi_bot"), "管理 Bot（rumi_bot）");
        assert_eq!(
            tool_display_name("rumi_devices"),
            "查询设备（rumi_devices）"
        );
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
        assert_eq!(completion_status_text(1), "正在思考中");
        assert_eq!(completion_status_text(2), "正在思考中");
    }

    #[test]
    fn completion_status_text_uses_action_style_phrase() {
        assert_eq!(completion_status_text(1), "正在思考中");
        assert_eq!(completion_status_text(2), "正在思考中");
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
