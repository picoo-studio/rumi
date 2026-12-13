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
use rig_core::message::{AssistantContent, DocumentSourceKind, MimeType, ToolResultContent};
use rig_core::tool::ToolOutput;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::archive::Rec;
use crate::agent::llm::{Ev, ReviewReceipt, ReviewTool};
use crate::security::log_redaction::tool_log as sanitize_log_text;
use rumi_core::protocol::{now_ms, ExecutionState};

pub(super) const HANDOFF_STOP: &str = "rumi-session-handoff";

/// 回给模型的单条工具输出上限（字符）。1M 口径：单张 30 万字节级 PNG 的 base64 就有
/// 40 万字符，16K 会把它切成不可读；1M 容得下单图，只有真正畸形的超大输出才走到
/// 下面的结构化瘦身。
pub(crate) const TOOL_RESULT_MAX_CHARS: usize = 1_000_000;
/// 结构化裁剪时单个字符串字段的保留上限（字符）。
const TOOL_RESULT_FIELD_MAX_CHARS: usize = 400;
/// 留给「已裁剪」提示的字符数。
const TOOL_RESULT_NOTICE_CHARS: usize = 200;
/// 极端结构退化时的二次压缩上限。
const TOOL_RESULT_FIELD_FLOOR_CHARS: usize = 80;
/// 写进轮次日志的失败原因上限（字符）。正文已经过脱敏。
const LOG_REASON_MAX_CHARS: usize = 240;
/// 工具事件目标摘要上限（低于 ledger 的 96 字符校验上限）。
const TOOL_TARGET_MAX_CHARS: usize = 80;

struct Pending {
    started: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Completion { turn: usize, input_bytes: usize },
    Tool { turn: usize, arg_bytes: usize },
}

#[derive(Default)]
pub(super) struct HandoffBatch {
    pub(super) ids: Vec<String>,
    requested: bool,
    needs_reply: bool,
}

impl HandoffBatch {
    pub(super) fn require_reply(&mut self) {
        self.needs_reply = true;
    }
}

pub(super) struct ObservabilityHook {
    tx: mpsc::Sender<Ev>,
    rec: Option<Arc<Rec>>,
    /// 只有任务 lane 的 `rumi_plan` 会发 `Ev::Plan` 让 hub 写卡。
    plan_to_hub: bool,
    receipt_review: bool,
    handoff: Option<Arc<Mutex<HandoffBatch>>>,
    pending: Mutex<HashMap<u64, Pending>>,
    inflight_tools: Mutex<HashMap<u64, String>>,
}

impl ObservabilityHook {
    pub(super) fn new(
        tx: mpsc::Sender<Ev>,
        rec: Option<Arc<Rec>>,
        plan_to_hub: bool,
        receipt_review: bool,
        handoff: Option<Arc<Mutex<HandoffBatch>>>,
    ) -> Self {
        Self {
            tx,
            rec,
            plan_to_hub,
            receipt_review,
            handoff,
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
        if let Some(handoff) = &self.handoff {
            let mut batch = handoff.lock().unwrap();
            if batch.requested && !batch.needs_reply {
                batch.ids.sort_unstable();
                batch.ids.dedup();
                return CompletionCallAction::Stop(HANDOFF_STOP.into());
            }
            *batch = HandoffBatch::default();
        }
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
                // `rumi_plan` 的成功只回到模型手里时，hub 永远收不到计划：卡上的 steps 是
                // hub 侧 `ClientMsg::Plan` 的单向映射（`ledger::task::on_plan_update`），
                // 所以任务 lane 在这里补一次事件。参数与工具本身同口径；解析失败按模型写错
                // 处理，不回执、不改工具结果。
                if self.plan_to_hub {
                    if let Some(update) = plan_update_for(&name, args, failed) {
                        self.emit(Ev::Plan(update)).await;
                    }
                }
                let output = event.tool_result().map(|result| result.output());
                let raw = tool_output_text(event);
                if let Some(handoff) = &self.handoff {
                    let candidate = (!failed && super::tools::task::is_task_tool(name))
                        .then(|| super::tools::task::handoff_candidate(args, &raw))
                        .flatten();
                    let mut batch = handoff.lock().unwrap();
                    match candidate {
                        Some((id, requested)) => {
                            batch.ids.push(id);
                            batch.requested |= requested;
                        }
                        None => batch.require_reply(),
                    }
                }
                let original_bytes = raw.len();
                // 图片块不进文本渲染与裁剪：`render()` 会把图片化成 base64 文本，超过上限
                // 再整条换成这段文本，模型就再也看不到图。含图片的返回整条放行，只有同一
                // 结果里的文本／JSON 块照旧按上限裁剪。
                let images = output.map(image_log).unwrap_or_default();
                let (mut rewritten, truncated) = match output {
                    Some(output) if !images.is_empty() => {
                        match clip_text_blocks(output, TOOL_RESULT_MAX_CHARS) {
                            Some(clipped) => (Some(clipped), true),
                            None => (None, false),
                        }
                    }
                    _ => {
                        let (clipped, truncated) = clip_tool_result(&raw, TOOL_RESULT_MAX_CHARS);
                        (truncated.then(|| ToolOutput::text(clipped)), truncated)
                    }
                };

                let mut entry = json!({
                    "type": "rig.tool",
                    "phase": "end",
                    "at_ms": rumi_core::protocol::now_ms(),
                    "turn": turn,
                    "tool": name,
                    "arg_bytes": arg_bytes,
                    "output_bytes": original_bytes,
                    "truncated": truncated,
                    "elapsed_ms": elapsed_ms,
                    "success": !failed,
                });
                if !images.is_empty() {
                    // 日志只留 media_type 与字节数，base64 不进轮次日志。
                    entry["images"] = json!(images);
                }
                if failed {
                    // 失败时留下脱敏后的报错和参数字段名（不含参数值），事后能直接定位原因。
                    entry["error"] = json!(clip_chars(
                        sanitize_log_text(&raw).trim(),
                        TOOL_FAILURE_LOG_MAX_CHARS
                    ));
                    entry["arg_keys"] = json!(tool_arg_keys(args));
                    let action = tool_arg_action(args);
                    entry["sig"] = json!(crate::health::failure_sig(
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
                let target = if !failed
                    && super::tools::task::is_task_tool(&name)
                    && tool_arg_action(args).eq_ignore_ascii_case("create")
                {
                    super::tools::task::created_id(&raw).map_or_else(
                        || tool_event_target(&name, args),
                        |id| format!("create {id}"),
                    )
                } else {
                    tool_event_target(&name, args)
                };
                self.emit(Ev::ToolEvent {
                    action: action.clone(),
                    target,
                    result: result.clone(),
                })
                .await;
                if self.receipt_review && !failed && !truncated && output.is_some() {
                    if let Some(receipt) = review_receipt(name, args, &raw) {
                        rewritten = Some(ToolOutput::text(
                            json!({
                                "receipt_id": &receipt.id,
                                "output": raw,
                            })
                            .to_string(),
                        ));
                        self.emit(Ev::ReviewReceipt(receipt)).await;
                    }
                }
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

                match rewritten {
                    Some(output) => OutcomeAction::rewrite_tool_output(&event, output),
                    None => OutcomeAction::Proceed,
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
                        if let Some(summary) = response.and_then(public_tool_summary) {
                            self.emit(Ev::SessionSummary(summary)).await;
                        }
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

/// 这一条工具结果要不要作为计划发给 hub。
///
/// 参数解析不出来按模型写错处理，不回执、不改工具结果。
fn plan_update_for(
    name: &str,
    args: &str,
    failed: bool,
) -> Option<crate::agent::tools::plan::PlanUpdate> {
    if failed || name != "rumi_plan" {
        return None;
    }
    let args = serde_json::from_str::<Value>(args).ok()?;
    crate::agent::tools::plan::parse(&args).ok()
}

fn review_receipt(name: &str, args: &str, output: &str) -> Option<ReviewReceipt> {
    let tool = match name {
        "read" => ReviewTool::Read,
        "search" => ReviewTool::Search,
        _ => return None,
    };
    let args: Value = serde_json::from_str(args).ok()?;
    let path = match args.get("path") {
        Some(Value::Null) | None if tool == ReviewTool::Search => ".",
        Some(path) => path.as_str()?,
        None => return None,
    };
    let path = super::tools::absolute_from_tool_path(path)
        .unwrap_or_else(|| crate::agent::llm::cwd().join(path))
        .canonicalize()
        .ok()?;
    Some(ReviewReceipt {
        id: rumi_core::protocol::nid(),
        tool,
        path,
        search_pattern: args["pattern"].as_str().map(str::to_string),
        unfiltered_no_matches: tool == ReviewTool::Search
            && args.get("glob").is_none_or(Value::is_null)
            && args["hidden"] == true
            && args["pattern"]
                .as_str()
                .is_some_and(|pattern| !pattern.is_empty())
            && output.trim() == "No matches.",
    })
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

/// 工具返回里的图片块摘要：日志只记 media_type 与字节数，base64 不进日志。
fn image_log(output: &ToolOutput) -> Vec<Value> {
    output
        .as_content()
        .iter()
        .filter_map(|block| match block {
            ToolResultContent::Image(image) => Some(json!({
                "media_type": image
                    .media_type
                    .as_ref()
                    .map(MimeType::to_mime_type)
                    .unwrap_or("image/*"),
                "bytes": image_bytes(&image.data),
            })),
            _ => None,
        })
        .collect()
}

/// 图片源换算成原始字节数：base64 每 4 字符 3 字节，尾部 `=` 是补位。
fn image_bytes(source: &DocumentSourceKind) -> usize {
    match source {
        DocumentSourceKind::Base64(text) => {
            let padding = text.chars().rev().take_while(|ch| *ch == '=').count();
            (text.len() / 4 * 3).saturating_sub(padding.min(2))
        }
        DocumentSourceKind::Raw(bytes) => bytes.len(),
        _ => 0,
    }
}

/// 含图片的返回：图片块原样保留，文本／JSON 块照旧按上限裁剪（共用一份字符预算）。
/// 文本部分没超限时返回 `None`，整条结果直接放行，一个字都不动。
fn clip_text_blocks(output: &ToolOutput, max_chars: usize) -> Option<ToolOutput> {
    let text_chars: usize = output
        .as_content()
        .iter()
        .map(|block| match block {
            ToolResultContent::Text(text) => text.text.chars().count(),
            ToolResultContent::Json { value } => value.to_string().chars().count(),
            ToolResultContent::Image(_) => 0,
        })
        .sum();
    if text_chars <= max_chars {
        return None;
    }
    let mut budget = max_chars;
    let mut blocks = Vec::with_capacity(output.as_content().len());
    for block in output.as_content() {
        match block {
            ToolResultContent::Image(_) => blocks.push(block.clone()),
            ToolResultContent::Text(text) => {
                let (clipped, truncated) = clip_tool_result(&text.text, budget);
                budget = budget.saturating_sub(clipped.chars().count());
                if truncated {
                    blocks.push(ToolResultContent::text(clipped));
                } else {
                    blocks.push(block.clone());
                }
            }
            ToolResultContent::Json { value } => {
                let (clipped, truncated) = clip_tool_result(&value.to_string(), budget);
                budget = budget.saturating_sub(clipped.chars().count());
                if truncated {
                    blocks.push(ToolResultContent::text(clipped));
                } else {
                    blocks.push(block.clone());
                }
            }
        }
    }
    ToolOutput::content(blocks).ok()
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
        // 图片 payload 整块跳过：base64 按字符切一刀就还原不出图，让它去顶整条返回上限。
        Value::Object(map) if is_image_payload(map) => {}
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| clip_strings(item, max_chars)),
        _ => {}
    }
}

/// 图片 payload 判定：`{"type":"base64","value":…}` 的 base64 源，或带
/// `media_type: image/*` 的图片对象（rig 的 `read` 读图就是这两种形状）。
fn is_image_payload(map: &serde_json::Map<String, Value>) -> bool {
    if map.get("type").and_then(Value::as_str) == Some("base64") {
        return map.get("value").is_some_and(Value::is_string);
    }
    map.get("media_type")
        .and_then(Value::as_str)
        .is_some_and(|media| media.starts_with("image/"))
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
        name if super::tools::task::is_task_tool(name) => "管理任务".into(),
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
        name if super::tools::task::is_task_tool(name) => "管理任务".into(),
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

fn public_tool_summary(response: &CompletionResponse) -> Option<String> {
    if !response
        .choice
        .iter()
        .any(|item| matches!(item, AssistantContent::ToolCall(_)))
    {
        return None;
    }
    let prose = response
        .choice
        .iter()
        .filter_map(|item| match item {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    super::llm::session_summary(&prose)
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
        name if super::tools::task::is_task_tool(name) => {
            join_action_target(field(&["action"]), field(&["task_id", "id"]))
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use rig_core::message::ImageMediaType;

    /// 读 PNG 的真实形状：文本块 + 图片块，base64 落在 `data.value`。
    fn image_result_json(base64_len: usize, sibling_len: usize) -> String {
        json!([
            {"type": "text", "text": "/tmp/a.png: a PNG image of 295 KB"},
            {
                "type": "image",
                "data": {"type": "base64", "value": "A".repeat(base64_len)},
                "media_type": "image/png",
            },
            {"type": "json", "value": {"echo": "B".repeat(sibling_len)}},
        ])
        .to_string()
    }

    /// 上限容得下图、容不下兄弟字段：结构化裁剪照跑，但图片 base64 一个字都不能少。
    #[test]
    fn image_base64_survives_structural_clip() {
        let base64_len = 401_942;
        let text = image_result_json(base64_len, 200_000);
        let max_chars = 405_000;
        assert!(text.chars().count() > max_chars);

        let (clipped, truncated) = clip_tool_result(&text, max_chars);
        assert!(truncated);
        let value: Value = serde_json::from_str(&clipped).expect("裁剪后仍是合法 JSON");
        let item = &value["items"][1];
        let kept = item["data"]["value"].as_str().expect("base64 仍是字符串");
        assert_eq!(kept.chars().count(), base64_len, "图片 base64 被切断了");
        assert!(!kept.contains("…（+"), "图片 base64 带了截断标记");
        assert_eq!(value["truncated"], json!(true));
        assert!(
            value["items"][2]["value"]["echo"]
                .as_str()
                .is_some_and(|echo| echo.contains("…（+")),
            "兄弟长字段应照旧被压短"
        );
    }

    /// 任务 lane 的 `rumi_plan` 成功要变成一条计划事件；失败、别的工具、坏参数都不发。
    #[test]
    fn plan_call_becomes_plan_event() {
        let args = json!({
            "goal": "把追问接上",
            "items": [
                {"id": "s1", "title": "第一步", "status": "pending"},
                {"id": "s2", "title": "第二步", "status": "pending"},
            ],
        })
        .to_string();
        let update = plan_update_for("rumi_plan", &args, false).expect("成功调用该发计划");
        assert_eq!(update.items.len(), 2);
        assert_eq!(
            update.meta.as_ref().map(|meta| meta.goal.as_str()),
            Some("把追问接上")
        );
        assert!(
            plan_update_for("rumi_plan", &args, true).is_none(),
            "工具失败不该发计划"
        );
        assert!(
            plan_update_for("rumi_task", &args, false).is_none(),
            "别的工具不该发计划"
        );
        assert!(
            plan_update_for("rumi_plan", "{ not json", false).is_none(),
            "参数解析不出来不该发计划"
        );
    }

    /// 含图片的返回：图片块原样进上下文，只有同一结果里的文本部分按上限裁剪。
    #[test]
    fn image_block_passes_through_text_clip() {
        // 301284 B 的 PNG 真实 base64 长度（= ceil(301284/3)*4），与 `read` 实测一致。
        let base64 = "A".repeat(401_712);
        let output = ToolOutput::content(vec![
            ToolResultContent::text("/tmp/a.png: a PNG image of 295 KB"),
            ToolResultContent::image_base64(base64.clone(), Some(ImageMediaType::PNG), None),
            ToolResultContent::text("长".repeat(1_200_000)),
        ])
        .unwrap();

        let clipped = clip_text_blocks(&output, TOOL_RESULT_MAX_CHARS).expect("文本部分超限要裁剪");
        let blocks = clipped.as_content();
        let image = blocks
            .iter()
            .find_map(|block| match block {
                ToolResultContent::Image(image) => Some(image),
                _ => None,
            })
            .expect("图片块必须还在");
        assert_eq!(image.media_type, Some(ImageMediaType::PNG));
        assert_eq!(
            image.data,
            DocumentSourceKind::Base64(base64),
            "图片 base64 被切断了"
        );
        assert_eq!(image_log(&clipped)[0]["bytes"], json!(301_284));
        let text: String = blocks
            .iter()
            .filter_map(|block| block.as_text().map(str::to_string))
            .collect();
        assert!(text.contains("…（已裁剪"), "文本部分应照旧裁剪并留提示");
        assert!(!text.contains("…（+"), "base64 不该走字段裁剪");
        assert!(text.chars().count() <= TOOL_RESULT_MAX_CHARS + TOOL_RESULT_NOTICE_CHARS);
    }

    /// 文本部分没超限的图片返回整条放行，一个字都不动。
    #[test]
    fn image_result_under_limit_proceeds() {
        let output = ToolOutput::content(vec![
            ToolResultContent::text("/tmp/a.png: a PNG image of 295 KB"),
            ToolResultContent::image_base64("A".repeat(401_712), Some(ImageMediaType::PNG), None),
        ])
        .unwrap();
        assert!(clip_text_blocks(&output, TOOL_RESULT_MAX_CHARS).is_none());
        assert_eq!(
            image_log(&output),
            vec![json!({"media_type": "image/png", "bytes": 301_284})]
        );
    }

    /// 超 1M 的普通大返回照旧结构化裁剪并打标记，不因放宽上限就整条放过。
    #[test]
    fn oversized_return_still_structured_clip() {
        let text = json!({"output": "x".repeat(1_200_000), "total_lines": 2}).to_string();
        assert!(text.chars().count() > TOOL_RESULT_MAX_CHARS);

        let (clipped, truncated) = clip_tool_result(&text, TOOL_RESULT_MAX_CHARS);
        assert!(truncated);
        assert!(clipped.chars().count() <= TOOL_RESULT_MAX_CHARS + TOOL_RESULT_NOTICE_CHARS);
        let value: Value = serde_json::from_str(&clipped).expect("裁剪后仍是合法 JSON");
        assert_eq!(value["truncated"], json!(true));
        assert!(
            value.get("truncated_note").is_some(),
            "超限返回应带裁剪提示"
        );
        assert_eq!(value["total_lines"], json!(2), "非字符串字段原样保留");
    }
}
