//! Rig 循环的可观测性：房间步骤和轮次日志。

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, ObservationAction, OutcomeAction, OutcomeEvent, ReasoningDelta,
};
use rig_core::completion::CompletionResponse;
use rig_core::effect::EffectKind;
use rig_core::message::{AssistantContent, DocumentSourceKind, MimeType, ToolResultContent};
use rig_core::tool::ToolOutput;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::archive::Rec;
use crate::agent::llm::{Ev, ReviewReceipt, ReviewTool};
use crate::agent::model_gateway;
use crate::presentation::split_reasoning;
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
    Completion {
        turn: usize,
        input_bytes: Option<usize>,
    },
    Tool {
        turn: usize,
        arg_bytes: usize,
    },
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
    receipt_review: bool,
    handoff: Option<Arc<Mutex<HandoffBatch>>>,
    session_progress: bool,
    pending: Mutex<HashMap<u64, Pending>>,
    inflight_tools: Mutex<HashMap<u64, String>>,
    /// 流式思考加载行：短推理节流、并发与最新摘录。
    reasoning_progress: Arc<Mutex<ReasoningProgress>>,
}

struct ReasoningProgress {
    /// 最近一次往房间吐占位/短语的时刻。
    last_emit: Option<Instant>,
    /// 已展示的动宾短语（不含「正在」）。
    phrase: Option<String>,
    /// 待短推理的最新摘录。
    pending: Option<String>,
    /// 是否已有短推理任务在飞。
    inflight: bool,
    /// 单调序号：结果回来时对不上就丢弃。
    generation: u64,
}

impl ObservabilityHook {
    pub(super) fn new(
        tx: mpsc::Sender<Ev>,
        rec: Option<Arc<Rec>>,
        receipt_review: bool,
        handoff: Option<Arc<Mutex<HandoffBatch>>>,
        session_progress: bool,
    ) -> Self {
        Self {
            tx,
            rec,
            receipt_review,
            handoff,
            session_progress,
            pending: Mutex::new(HashMap::new()),
            inflight_tools: Mutex::new(HashMap::new()),
            reasoning_progress: Arc::new(Mutex::new(ReasoningProgress {
                last_emit: None,
                phrase: None,
                pending: None,
                inflight: false,
                generation: 0,
            })),
        }
    }

    fn log_event(&self, payload: Value) {
        let Some(rec) = &self.rec else {
            return;
        };
        rec.event(&payload);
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
        if self.rec.is_some() {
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
        }
        CompletionCallAction::Continue
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        match event.kind {
            EffectKind::Completion { request, .. } => {
                let input_bytes = self.rec.as_ref().map(|_| encoded_len(request));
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
                if let Some(input_bytes) = input_bytes {
                    self.log_event(json!({
                        "type": "rig.completion",
                        "phase": "start",
                        "turn": event.turn,
                        "input_bytes": input_bytes,
                    }));
                }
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
                let parsed_args = serde_json::from_str::<Value>(args);
                let parsed = parsed_args.as_ref();
                let is_tree = name == "search" && parsed.is_ok_and(|args| args["tree"] == true);
                let output = event.tool_result().map(|result| result.output());
                let rendered = OnceLock::new();
                let raw = || {
                    rendered
                        .get_or_init(|| {
                            let error = event
                                .outcome
                                .as_ref()
                                .err()
                                .map(|report| report.message.as_str());
                            tool_output_text(output, error)
                        })
                        .as_ref()
                };
                let created_id = if !failed
                    && super::tools::task::is_task_tool(name)
                    && parsed.is_ok_and(|args| tool_arg_action(args).eq_ignore_ascii_case("create"))
                {
                    super::tools::task::created_id(raw())
                } else {
                    None
                };
                let created_target = created_id.as_deref().map(|id| format!("create {id}"));
                if let Some(handoff) = &self.handoff {
                    let candidate = created_id.and_then(|id| {
                        super::tools::task::handoff_request(args).map(|requested| (id, requested))
                    });
                    let mut batch = handoff.lock().unwrap();
                    match candidate {
                        Some((id, requested)) => {
                            batch.ids.push(id);
                            batch.requested |= requested;
                        }
                        None => batch.require_reply(),
                    }
                }
                if self.rec.is_some() {
                    let mut entry = json!({
                        "type": "rig.tool",
                        "phase": "end",
                        "at_ms": rumi_core::protocol::now_ms(),
                        "turn": turn,
                        "tool": name,
                        "arg_bytes": arg_bytes,
                        "output_bytes": raw().len(),
                        "elapsed_ms": elapsed_ms,
                        "success": !failed,
                    });
                    let images = output.map(image_log).unwrap_or_default();
                    if !images.is_empty() {
                        // 日志只留 media_type 与字节数，base64 不进轮次日志。
                        entry["images"] = json!(images);
                    }
                    if failed {
                        // 失败时留下脱敏后的报错和参数字段名（不含参数值），事后能直接定位原因。
                        entry["error"] = json!(clip_chars(
                            sanitize_log_text(raw()).trim(),
                            TOOL_FAILURE_LOG_MAX_CHARS
                        ));
                        entry["arg_keys"] = json!(tool_arg_keys(parsed));
                        let action = parsed.map(tool_arg_action).unwrap_or_default();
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
                }

                let result = tool_event_result(failed, elapsed_ms);
                let action = if is_tree {
                    "列出文件".into()
                } else {
                    tool_action_name(&name)
                };
                let target = created_target
                    .or_else(|| parsed.ok().map(|args| tool_event_target(&name, args)))
                    .unwrap_or_default();
                self.emit(Ev::ToolEvent {
                    action: action.clone(),
                    target,
                    result: result.clone(),
                })
                .await;
                let mut rewritten = None;
                if self.receipt_review && !failed && output.is_some() {
                    if let Some(receipt) =
                        parsed.ok().and_then(|args| review_receipt(name, args, raw))
                    {
                        rewritten = Some(ToolOutput::text(
                            serde_json::to_string(&ReviewOutput {
                                output: raw(),
                                receipt_id: &receipt.id,
                            })
                            .expect("review output contains only strings"),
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
                    PendingKind::Completion { input_bytes, .. } => input_bytes,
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
                        if self.session_progress && turn > 1 {
                            if let Some(text) =
                                response.and_then(|response| session_progress(&response.choice))
                            {
                                self.emit(Ev::SessionProgress(text)).await;
                            }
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

    async fn on_reasoning_delta(
        &self,
        _ctx: &HookContext,
        event: ReasoningDelta<'_>,
    ) -> ObservationAction {
        // 只给交互会话吐流式思考：后台任务与独立复核不往房间灌推理碎屑。
        if !self.session_progress || self.receipt_review {
            return ObservationAction::Continue;
        }
        let Some(excerpt) = reasoning_excerpt(event.aggregated) else {
            return ObservationAction::Continue;
        };
        let now = Instant::now();
        let start = {
            let mut progress = self.reasoning_progress.lock().unwrap();
            progress.pending = Some(excerpt);
            let emit_placeholder = progress.phrase.is_none()
                && progress
                    .last_emit
                    .map_or(true, |at| now.duration_since(at) >= Duration::from_millis(400));
            if emit_placeholder {
                progress.last_emit = Some(now);
            }
            let start = !progress.inflight;
            if start {
                progress.inflight = true;
                progress.generation = progress.generation.wrapping_add(1);
            }
            (start, emit_placeholder, progress.generation)
        };
        let (start, emit_placeholder, generation) = start;
        if emit_placeholder {
            self.emit(Ev::Status("正在思考中".into())).await;
        }
        if start {
            self.spawn_reasoning_phrase(generation);
        }
        ObservationAction::Continue
    }
}

impl ObservabilityHook {
    fn spawn_reasoning_phrase(&self, generation: u64) {
        let progress = Arc::clone(&self.reasoning_progress);
        let tx = self.tx.clone();
        let data = crate::data_dir().map(PathBuf::from);
        tokio::spawn(async move {
            let Some(data) = data else {
                let mut progress = progress.lock().unwrap();
                progress.inflight = false;
                return;
            };
            drain_reasoning_phrases(progress, tx, data, generation).await;
        });
    }
}

async fn drain_reasoning_phrases(
    progress: Arc<Mutex<ReasoningProgress>>,
    tx: mpsc::Sender<Ev>,
    data: PathBuf,
    mut generation: u64,
) {
    loop {
        let excerpt = {
            let mut progress = progress.lock().unwrap();
            if progress.generation != generation {
                progress.inflight = false;
                return;
            }
            match progress.pending.take() {
                Some(excerpt) => excerpt,
                None => {
                    progress.inflight = false;
                    return;
                }
            }
        };
        let phrase = short_action_phrase(&data, &excerpt).await.ok().flatten();
        if let Some(phrase) = phrase {
            let should_emit = {
                let mut progress = progress.lock().unwrap();
                if progress.generation != generation {
                    progress.inflight = false;
                    return;
                }
                if progress.phrase.as_deref() != Some(phrase.as_str()) {
                    progress.phrase = Some(phrase.clone());
                    progress.last_emit = Some(Instant::now());
                    true
                } else {
                    false
                }
            };
            if should_emit {
                let _ = tx.send(Ev::Status(with_zhengzai_status(&phrase))).await;
            }
        } else {
            let mut progress = progress.lock().unwrap();
            if progress.generation != generation {
                progress.inflight = false;
                return;
            }
        }
        let mut progress = progress.lock().unwrap();
        if progress.generation != generation {
            progress.inflight = false;
            return;
        }
        if progress.pending.is_some() {
            generation = progress.generation.wrapping_add(1);
            progress.generation = generation;
            continue;
        }
        progress.inflight = false;
        return;
    }
}

const SHORT_ACTION_SYSTEM: &str = "把下面整段思考摘录收成一句极简动宾短语，风格类似：查看 transcript.rs、排查加载行光标、核对 git 状态。
要求：
- 只输出短语本身，不要加「正在」，不要标点，不要引号，不要解释，不要换行；
- 优先动宾完整：动词 + 对象；
- 摘录里若出现关键文件名、路径核心名或命令名，放进宾语里透出（如 transcript.rs、task.rs、git status）；
- 保持短而清楚，大约一行内读完。";

const SHORT_ACTION_TIMEOUT: Duration = Duration::from_secs(4);
const SHORT_ACTION_MAX_TOKENS: u64 = 48;

async fn short_action_phrase(data: &std::path::Path, excerpt: &str) -> Result<Option<String>, String> {
    let Some(config) = model_gateway::config_from(data)? else {
        return Ok(None);
    };
    let raw = match tokio::time::timeout(
        SHORT_ACTION_TIMEOUT,
        crate::agent::rig_loop::complete_short(
            data,
            &config,
            SHORT_ACTION_SYSTEM,
            excerpt,
            SHORT_ACTION_MAX_TOKENS,
        ),
    )
    .await
    {
        Ok(Ok(raw)) => raw,
        Ok(Err(_)) | Err(_) => return Ok(None),
    };
    Ok(sanitize_action_phrase(&raw))
}

fn sanitize_action_phrase(raw: &str) -> Option<String> {
    let mut line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '\u{0022}' | '\u{0027}' | '\u{0060}' | '“' | '”' | '‘' | '’' | '「' | '」'
            )
        });
    for prefix in ["正在 ", "正在"] {
        if let Some(rest) = line.strip_prefix(prefix) {
            line = rest.trim();
            break;
        }
    }
    let line = line.trim_end_matches(|c: char| {
        matches!(c, '。' | '！' | '？' | '!' | '?' | ',' | '，' | ';' | '；' | ':' | '：')
    });
    let line = line.trim();
    if line.is_empty() || line == "思考中" || line == "思考" {
        return None;
    }
    let clipped = crate::clip_head(line, 24);
    let clipped = clipped.trim();
    (!clipped.is_empty()).then(|| clipped.to_string())
}
fn with_zhengzai_status(phrase: &str) -> String {
    if phrase.is_empty() {
        "正在思考中".into()
    } else if phrase.starts_with("正在") {
        phrase.to_string()
    } else if phrase.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        format!("正在 {phrase}")
    } else {
        format!("正在{phrase}")
    }
}

/// 流式思考摘录：取累计推理的最后一行（当前正在想的那句），裁到 60 字。
fn reasoning_excerpt(aggregated: &str) -> Option<String> {
    let line = aggregated.trim().lines().last().unwrap_or("").trim();
    (!line.is_empty()).then(|| crate::clip_head(line, 60))
}

#[derive(Default)]
struct ByteCount(usize);

impl io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encoded_len<T: serde::Serialize>(value: &T) -> usize {
    let mut count = ByteCount::default();
    if serde_json::to_writer(&mut count, value).is_err() {
        crate::log_err_here("无法计算 Rig 轮次日志的 JSON 字节数");
        return 0;
    }
    count.0
}

#[derive(serde::Serialize)]
struct ReviewOutput<'a> {
    output: &'a str,
    receipt_id: &'a str,
}

fn review_receipt<'a>(
    name: &str,
    args: &Value,
    output: impl FnOnce() -> &'a str,
) -> Option<ReviewReceipt> {
    let tool = match name {
        "read" => ReviewTool::Read,
        "search" => ReviewTool::Search,
        _ => return None,
    };
    if tool == ReviewTool::Search && args["tree"] == true {
        return None;
    }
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
            && output().trim() == "No matches.",
    })
}

fn tool_output_text<'a>(output: Option<&'a ToolOutput>, error: Option<&'a str>) -> Cow<'a, str> {
    match output {
        Some(output) => output
            .as_text()
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Owned(output.render())),
        None => Cow::Borrowed(error.unwrap_or_default()),
    }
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

pub(crate) fn tool_event_result(failed: bool, elapsed_ms: u64) -> String {
    let status = if failed { "失败" } else { "完成" };
    format!("{status}（{}ms）", elapsed_ms.max(1))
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
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
        "search" => "检索代码".into(),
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
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
        "search" => "检索代码".into(),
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

fn session_progress<'a>(choice: impl IntoIterator<Item = &'a AssistantContent>) -> Option<String> {
    let mut has_tools = false;
    let mut text = String::new();
    for item in choice {
        match item {
            AssistantContent::ToolCall(_) => has_tools = true,
            AssistantContent::Text(part) => text.push_str(&part.text),
            _ => {}
        }
    }
    if !has_tools {
        return None;
    }
    let (_, prose) = split_reasoning(&text);
    let line = prose.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty()
        || line.chars().count() > 160
        || line.chars().any(char::is_control)
        || matches!(
            crate::security::log_redaction::tool_log_view(&line),
            Cow::Owned(_)
        )
    {
        return None;
    }
    Some(line)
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
                let (thinks, prose) = split_reasoning(&text.text);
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
fn tool_arg_keys(args: Result<&Value, &serde_json::Error>) -> Vec<String> {
    match args {
        Ok(Value::Object(map)) => map.keys().cloned().collect(),
        Ok(_) => vec!["<非对象>".into()],
        Err(_) => vec!["<不是合法 JSON>".into()],
    }
}

/// 工具入参里的 action 字段（多动作工具的子命令），用于失败签名；没有则为空。
fn tool_arg_action(args: &Value) -> String {
    args.get("action")
        .and_then(Value::as_str)
        .map(|action| clip_chars(action.trim(), 40))
        .unwrap_or_default()
}

/// 从工具入参 JSON 中提取脱敏后的短目标，写入任务事件标题以便追溯。
pub(crate) fn tool_event_target(name: &str, args: &Value) -> String {
    let Value::Object(map) = args else {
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
        "read" | "write" | "edit" => field(&["path", "file_path", "dir"]),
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

    #[test]
    fn session_progress_uses_only_short_public_text_with_tool_calls() {
        let tool = AssistantContent::tool_call(
            "fixture",
            rig_core::message::ToolName::new("read").unwrap(),
            json!({}),
        );
        let answer = AssistantContent::text("已定位任务书，继续核对验收结果。");
        assert!(session_progress([&answer]).is_none());
        assert!(session_progress([&tool]).is_none());
        assert_eq!(
            session_progress([
                &AssistantContent::text("<think>不公开的草稿"),
                &AssistantContent::text("</think>已定位任务书，继续核对验收结果。"),
                &tool,
            ]),
            Some("已定位任务书，继续核对验收结果。".into())
        );
        assert!(session_progress([&AssistantContent::text("token=fixture-secret"), &tool]).is_none());
        assert!(session_progress([&AssistantContent::text("界".repeat(161)), &tool]).is_none());
    }

    #[test]
    fn reasoning_excerpt_takes_the_current_last_line_and_clips() {
        assert_eq!(
            reasoning_excerpt("先核对验收\n再决定要不要建卡  ").as_deref(),
            Some("再决定要不要建卡")
        );
        assert!(reasoning_excerpt("   \n  ").is_none());
        assert!(reasoning_excerpt("").is_none());
        let long = "界".repeat(80);
        let clipped = reasoning_excerpt(&long).unwrap();
        assert!(clipped.ends_with('…'));
        assert_eq!(clipped.chars().count(), 60);
    }

    #[test]
    fn rig_diagnostics_count_encoded_history_bytes_instead_of_text_bytes() {
        use rig_core::message::Message;

        let history = [
            Message::user("追问\n\"订单\"\u{0001}"),
            Message::user(format!("{}🙂", "a\\b".repeat(4096))),
        ];
        assert_eq!(
            encoded_len(&history),
            serde_json::to_vec(&history).unwrap().len()
        );
    }

    #[test]
    fn a_directory_tree_is_not_search_evidence_for_receipt_review() {
        assert!(review_receipt("search", &json!({"tree":true}), || panic!(
            "unused tree output"
        ))
        .is_none());
        assert!(review_receipt("search", &json!({"pattern":"needle"}), || "No matches.").is_some());
    }

    #[test]
    fn rig_tool_receipts_borrow_plain_text_and_preserve_structured_rendering() {
        let text = ToolOutput::text(format!("{}尾", "界".repeat(4096)));
        assert!(matches!(
            tool_output_text(Some(&text), None),
            Cow::Borrowed(body) if std::ptr::eq(body, text.as_text().unwrap())
        ));

        let blocks = ToolOutput::content(vec![
            ToolResultContent::text("第一行\n第二行"),
            ToolResultContent::json(json!({"title":"订单"})),
        ])
        .unwrap();
        let output = tool_output_text(Some(&blocks), None);
        assert_eq!(output, blocks.render());
        assert_eq!(
            serde_json::to_string(&ReviewOutput {
                output: &output,
                receipt_id: "fixture",
            })
            .unwrap(),
            json!({"receipt_id":"fixture","output":blocks.render()}).to_string()
        );
    }
}
