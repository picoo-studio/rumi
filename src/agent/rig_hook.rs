//! Rig 循环的可观测性：房间步骤、轮次日志，以及工具结果分页。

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
    results: super::rig_results::TurnResults,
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
        results: super::rig_results::TurnResults,
    ) -> Self {
        Self {
            tx,
            rec,
            plan_to_hub,
            receipt_review,
            handoff,
            results,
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
                let images = output.map(image_log).unwrap_or_default();
                let mut rewritten = output.and_then(|output| self.results.paginate(output));
                let paginated = rewritten.is_some();

                let mut entry = json!({
                    "type": "rig.tool",
                    "phase": "end",
                    "at_ms": rumi_core::protocol::now_ms(),
                    "turn": turn,
                    "tool": name,
                    "arg_bytes": arg_bytes,
                    "output_bytes": original_bytes,
                    "paginated": paginated,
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

                let result = tool_event_result(failed, paginated, elapsed_ms);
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
                if self.receipt_review && !failed && !paginated && output.is_some() {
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

pub(crate) fn tool_event_result(failed: bool, paginated: bool, elapsed_ms: u64) -> String {
    match (failed, paginated) {
        (true, _) => format!("失败（{}ms）", elapsed_ms.max(1)),
        (false, true) => format!("完成（已分页，{}ms）", elapsed_ms.max(1)),
        (false, false) => format!("完成（{}ms）", elapsed_ms.max(1)),
    }
}

pub(crate) fn completion_status_text(turn: usize) -> String {
    let _ = turn;
    "正在思考中".into()
}

pub(crate) fn tool_action_name(name: &str) -> String {
    match normalized_tool_name(name).as_str() {
        "rumi_executor" => "执行器".into(),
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
        "rumi_executor" => "执行器".into(),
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
        name if super::tools::task::is_task_tool(name) => {
            join_action_target(field(&["action"]), field(&["task_id", "id"]))
        }
        "rumi_note" => join_action_target(
            field(&["action"]),
            field(&["name", "new_name", "target", "path"]),
        ),
        "rumi_cron" | "rumi_executor" | "rumi_devices" | "rumi_reach" => {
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
}
