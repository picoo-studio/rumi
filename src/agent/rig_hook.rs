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

/// 回给模型的单条工具输出上限（字符）。16K 是实测口径：日志里工具输出中位 11.3KB、
/// 超限占 14%，只有结构复杂的畸形输出才走到下面的结构化瘦身。
pub(crate) const TOOL_RESULT_MAX_CHARS: usize = 16 * 1024;
/// 结构化裁剪时单个字符串字段的保留上限（字符）。
const TOOL_RESULT_FIELD_MAX_CHARS: usize = 400;
/// 留给「已裁剪」提示的字符数。
const TOOL_RESULT_NOTICE_CHARS: usize = 200;
/// 极端结构退化时的二次压缩上限。
const TOOL_RESULT_FIELD_FLOOR_CHARS: usize = 80;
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
                // 只落 section，不再同时写一条 event：同一份 payload（含整段 thinking_note）
                // 曾每轮写两遍，日志体积与排查噪声都翻倍。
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
    // 先试结构化裁剪：输出仍是合法 JSON，模型能解析，不会因残缺 JSON 重试。
    if let Some(clipped) = shrink_json(text, max_chars) {
        return (clipped, true);
    }
    (shrink_text(text, max_chars), true)
}

fn encoded_chars(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.chars().count())
        .unwrap_or(0)
}

/// 保持 JSON 合法：先把长字符串字段压短，再从最大的数组尾部丢元素，最后打标记。
fn shrink_json(text: &str, max_chars: usize) -> Option<String> {
    let mut value: Value = serde_json::from_str(text.trim()).ok()?;
    let original_bytes = text.len();
    clip_strings(&mut value, TOOL_RESULT_FIELD_MAX_CHARS);
    let mut dropped = 0usize;
    while encoded_chars(&value) + TOOL_RESULT_NOTICE_CHARS > max_chars {
        if dropped >= 4096 || !drop_largest_array_tail(&mut value, 4) {
            break;
        }
        dropped += 1;
    }
    if encoded_chars(&value) + TOOL_RESULT_NOTICE_CHARS > max_chars {
        clip_strings(&mut value, TOOL_RESULT_FIELD_FLOOR_CHARS);
    }
    mark_clipped(&mut value, original_bytes, dropped);
    let out = serde_json::to_string(&value).ok()?;
    (out.chars().count() <= max_chars + TOOL_RESULT_NOTICE_CHARS).then_some(out)
}

fn clip_strings(value: &mut Value, max_chars: usize) {
    match value {
        Value::String(text) => {
            let count = text.chars().count();
            if count > max_chars {
                let kept: String = text.chars().take(max_chars).collect();
                *text = format!("{kept}…（+{} 字）", count - max_chars);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| clip_strings(item, max_chars)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| clip_strings(item, max_chars)),
        _ => {}
    }
}

/// 从最大的数组头部丢一个元素；只在对象/数组里向下找，深度有限避免病态结构。
/// 事件类数组按时间升序，丢头部等于丢最旧的一条。
fn drop_largest_array_tail(value: &mut Value, depth: usize) -> bool {
    match value {
        Value::Array(items) => {
            if items.len() <= 1 {
                return false;
            }
            items.remove(0);
            true
        }
        Value::Object(map) if depth > 0 => {
            let direct = map
                .iter()
                .filter(|(_, value)| {
                    value.is_array() && value.as_array().is_some_and(|a| a.len() > 1)
                })
                .max_by_key(|(_, value)| encoded_chars(value))
                .map(|(key, _)| key.clone());
            if let Some(key) = direct {
                return drop_largest_array_tail(map.get_mut(&key).unwrap(), depth - 1);
            }
            let nested: Vec<String> = map
                .iter()
                .filter(|(_, value)| value.is_object())
                .map(|(key, _)| key.clone())
                .collect();
            nested
                .into_iter()
                .any(|key| drop_largest_array_tail(map.get_mut(&key).unwrap(), depth - 1))
        }
        _ => false,
    }
}

fn mark_clipped(value: &mut Value, original_bytes: usize, dropped: usize) {
    let note = "结果已按结构裁剪，内容不完整；需要全文请缩小范围重查，或用 since/last_seq 续读。";
    match value {
        Value::Array(items) => {
            let items = std::mem::take(items);
            *value = json!({
                "truncated": true,
                "original_bytes": original_bytes,
                "dropped_elements": dropped,
                "truncated_note": note,
                "items": items,
            });
        }
        Value::Object(map) => {
            map.insert("truncated".into(), json!(true));
            map.insert("original_bytes".into(), json!(original_bytes));
            if dropped > 0 {
                map.insert("dropped_elements".into(), json!(dropped));
            }
            map.insert("truncated_note".into(), json!(note));
        }
        _ => {}
    }
}

/// 非 JSON 文本的回退：保留首段与尾段、省略中间，两端都按行边界收，不切出半行。
/// 尾部必须留：`cargo test` 的 `test result:` 汇总行、错误总数这类结论都在结尾。
fn shrink_text(text: &str, max_chars: usize) -> String {
    let budget = max_chars.saturating_sub(TOOL_RESULT_NOTICE_CHARS);
    let tail_budget = budget / 3;
    let head_budget = budget - tail_budget;
    let head_end = floor_char_boundary(text, head_budget);
    let head = match text[..head_end].rfind('\n') {
        Some(pos) if pos > head_end / 2 => &text[..pos],
        _ => &text[..head_end],
    };
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_budget));
    let tail = &text[tail_start..];
    let tail = match tail.find('\n') {
        Some(pos) if pos + 1 < tail.len() / 2 => &tail[pos + 1..],
        _ => tail,
    };
    format!(
        "{head}\n…（已裁剪：原始 {} 字节，非结构化文本保留首尾、中间省略。请缩小范围重查，或用 since/last_seq 续读。）\n{tail}",
        text.len()
    )
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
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

    /// 裁剪逻辑的测试固定用一个小的上限，跟生产上限解耦。
    const TEST_TOOL_RESULT_MAX_CHARS: usize = 16 * 1024;

    #[test]
    fn tool_result_cap_stays_at_16k() {
        assert_eq!(TOOL_RESULT_MAX_CHARS, 16 * 1024);
        let text: String = "fictional-".repeat(4000);
        assert!(text.chars().count() > TOOL_RESULT_MAX_CHARS);
        let (clipped, truncated) = clip_tool_result(&text, TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        assert!(clipped.chars().count() <= TOOL_RESULT_MAX_CHARS + TOOL_RESULT_NOTICE_CHARS);
    }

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
        let (clipped, truncated) = clip_tool_result(text, TEST_TOOL_RESULT_MAX_CHARS);
        assert_eq!(clipped, text);
        assert!(!truncated);
    }

    #[test]
    fn clip_tool_result_notes_original_bytes() {
        let text = "fictional-line\n".repeat(80);
        let (clipped, truncated) = clip_tool_result(&text, 400);
        assert!(truncated);
        assert!(clipped.contains("已裁剪"));
        assert!(clipped.contains(&format!("原始 {} 字节", text.len())));
        assert!(clipped.contains("since/last_seq"));
        assert!(clipped.starts_with("fictional-line\n"));
        assert!(clipped.chars().count() < text.chars().count());
    }

    #[test]
    fn clip_tool_result_keeps_json_valid_when_array_is_huge() {
        let rows: Vec<Value> = (0..200)
            .map(|i| json!({"ts": i, "type": "ai_message", "text": "fictional-row".repeat(20)}))
            .collect();
        let text = json!({"messages": rows, "total": 200}).to_string();
        assert!(text.chars().count() > 40_000);
        let (clipped, truncated) = clip_tool_result(&text, TEST_TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        let parsed: Value =
            serde_json::from_str(&clipped).expect("clipped output must stay valid JSON");
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["original_bytes"], text.len());
        assert!(parsed["dropped_elements"].as_u64().unwrap() > 0);
        assert!(parsed["truncated_note"]
            .as_str()
            .unwrap()
            .contains("since/last_seq"));
        assert!(parsed["messages"].as_array().unwrap().len() < 200);
        assert!(clipped.chars().count() < TEST_TOOL_RESULT_MAX_CHARS + 400);
    }

    #[test]
    fn clip_tool_result_shrinks_long_string_fields_keeping_structure() {
        let text = json!({
            "content": [{"type": "text", "text": "fictional-body".repeat(2000)}],
            "isError": false
        })
        .to_string();
        let (clipped, truncated) = clip_tool_result(&text, TEST_TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        let parsed: Value =
            serde_json::from_str(&clipped).expect("clipped output must stay valid JSON");
        assert_eq!(parsed["isError"], false);
        assert_eq!(parsed["content"][0]["type"], "text");
        let body = parsed["content"][0]["text"].as_str().unwrap();
        assert!(body.chars().count() < 700);
        assert!(body.ends_with("字）"));
        assert!(clipped.chars().count() <= TEST_TOOL_RESULT_MAX_CHARS + TOOL_RESULT_NOTICE_CHARS);
    }

    #[test]
    fn clip_tool_result_does_not_cut_plain_text_mid_line() {
        let text = (0..200)
            .map(|i| format!("fictional-line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (clipped, truncated) = clip_tool_result(&text, 600);
        assert!(truncated);
        let head = clipped.split("\n…（已裁剪").next().unwrap();
        for line in head.lines() {
            assert!(line.starts_with("fictional-line-"), "partial line: {line}");
        }
        assert!(clipped.contains("since/last_seq"));
    }

    #[test]
    fn shrink_text_keeps_tail_marker() {
        let body: String = (1..=4000).map(|i| format!("{i} ")).collect();
        let text = format!("{body}| TAIL-MARKER-END");
        assert!(text.chars().count() > TEST_TOOL_RESULT_MAX_CHARS);
        let (clipped, truncated) = clip_tool_result(&text, TEST_TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        assert!(clipped.contains("TAIL-MARKER-END"), "tail lost: {clipped}");
        assert!(clipped.starts_with("1 2 3 "));
        assert!(clipped.chars().count() <= TEST_TOOL_RESULT_MAX_CHARS);
    }

    #[test]
    fn shrink_text_keeps_cargo_test_summary_line() {
        let mut text = String::new();
        for i in 0..700 {
            text.push_str(&format!("test model::case_{i} ... ok\n"));
        }
        text.push_str("failures:\n");
        for i in 0..45 {
            text.push_str(&format!("    model::case_{i}\n"));
        }
        text.push_str("\ntest result: FAILED. 220 passed; 45 failed; 0 ignored\n");
        assert!(text.chars().count() > TEST_TOOL_RESULT_MAX_CHARS);
        let (clipped, truncated) = clip_tool_result(&text, TEST_TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        assert!(
            clipped.contains("test result: FAILED. 220 passed; 45 failed"),
            "summary lost: {clipped}"
        );
        assert!(clipped.contains("test model::case_0 ... ok"));
        assert!(clipped.chars().count() <= TEST_TOOL_RESULT_MAX_CHARS);
    }

    #[test]
    fn shrink_text_tail_starts_on_a_line_boundary() {
        let text = (0..1200)
            .map(|i| format!("fictional-line-{i}-padding"))
            .collect::<Vec<_>>()
            .join("\n");
        let (clipped, truncated) = clip_tool_result(&text, TEST_TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        let tail = clipped.rsplit_once('\n').unwrap().1;
        assert!(
            tail.starts_with("fictional-line-"),
            "partial tail line: {tail}"
        );
        assert!(tail.contains("fictional-line-1199"));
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
