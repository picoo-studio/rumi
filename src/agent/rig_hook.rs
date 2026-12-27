//! Rig 循环的可观测性：房间步骤和轮次日志。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    HookContext, ObservationAction, OutcomeAction, OutcomeEvent, ReasoningDelta, RequestPatch,
};
use rig_core::effect::EffectKind;
use rig_core::message::{
    AssistantContent, Message, Text, ToolResult, ToolResultContent, UserContent,
};
use rig_core::tool::ToolOutput;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::agent::llm::Ev;
use crate::agent::rig_memory::{message_tokens, HistoryTurn};
use crate::presentation::split_reasoning;
use crate::security::log_redaction::tool_log as sanitize_log_text;
use rumi_core::protocol::{now_ms, ExecutionState};

pub(super) const HANDOFF_STOP: &str = "rumi-session-handoff";

/// 工具事件目标摘要上限（低于 ledger 的 96 字符校验上限）。
const TOOL_TARGET_MAX_CHARS: usize = 80;
/// 长工具调用的进度心跳：超过 15 秒仍无结果就先报一次，之后最多每 60 秒一条；
/// 后台每 5 秒看一次在飞工具，不额外占模型回合。
pub(super) const TOOL_PROGRESS_FIRST_SECS: u64 = 15;
pub(super) const TOOL_PROGRESS_REPEAT_SECS: u64 = 60;
const TOOL_PROGRESS_TICK_SECS: u64 = 5;

/// 每轮真实可观测数据：供 `--- timing` 写入，不再只有外层墙钟。
/// 所有模型调用（含同一任务的多次推理/工具循环）都累加到这一份共享计数。
#[derive(Default)]
pub(crate) struct TurnMetrics {
    model_calls: AtomicU64,
    usage_reported_calls: AtomicU64,
    input_tokens: AtomicU64,
    output_tokens: AtomicU64,
    cached_input_tokens: AtomicU64,
    reasoning_tokens: AtomicU64,
    tool_calls: AtomicU64,
    failed_tool_calls: AtomicU64,
    history_turns: AtomicU64,
    history_chars: AtomicU64,
}

impl TurnMetrics {
    pub(crate) fn record_history(&self, turns: &[HistoryTurn]) {
        self.history_turns
            .store(turns.len() as u64, Ordering::Relaxed);
        let chars: usize = turns.iter().map(|turn| turn.text.chars().count()).sum();
        self.history_chars.store(chars as u64, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> Value {
        let load = |value: &AtomicU64| value.load(Ordering::Relaxed);
        let reported = load(&self.usage_reported_calls);
        let mut value = json!({
            "model_calls": load(&self.model_calls),
            "tool_calls": load(&self.tool_calls),
            "failed_tool_calls": load(&self.failed_tool_calls),
            "history_turns": load(&self.history_turns),
            "history_chars": load(&self.history_chars),
        });
        if reported > 0 {
            value["usage_reported_calls"] = json!(reported);
            value["input_tokens"] = json!(load(&self.input_tokens));
            value["output_tokens"] = json!(load(&self.output_tokens));
            value["cached_input_tokens"] = json!(load(&self.cached_input_tokens));
            value["reasoning_tokens"] = json!(load(&self.reasoning_tokens));
        }
        value
    }
}

struct Pending {
    started: Instant,
    kind: PendingKind,
}

enum PendingKind {
    Completion { turn: usize },
    Tool { turn: usize },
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

/// 收口文案引用本轮进展的字数上限。
const TURN_PROGRESS_MAX_CHARS: usize = 60;

/// 本轮已产出的进展：助手正文优先，其次最近一次成功工具的结构化结论。
/// 只做单行化与截断，不额外调用模型；交互线超限时直接用来说明这一轮做完了什么。
#[derive(Default)]
pub(super) struct TurnProgress {
    prose: Mutex<Option<String>>,
    tool: Mutex<Option<String>>,
}

impl TurnProgress {
    /// 记下本轮助手正文里的一句进展。
    pub(super) fn record_prose(&self, text: &str) {
        if let Some(line) = progress_line(text) {
            *self.prose.lock().unwrap() = Some(line);
        }
    }

    /// 记下一次成功工具的结构化结论；没有具体目标（如空参数）就不算进展。
    pub(super) fn record_tool(&self, action: &str, target: &str) {
        let target = target.trim();
        if target.is_empty() {
            return;
        }
        if let Some(line) = progress_line(&format!("已{action} {target}")) {
            *self.tool.lock().unwrap() = Some(line);
        }
    }

    /// 取本轮进展：正文优先，没有正文时退回最近一次工具结论。
    pub(super) fn latest(&self) -> Option<String> {
        self.prose
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.tool.lock().unwrap().clone())
    }
}


fn progress_line(text: &str) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim();
    if line.is_empty() || line.chars().any(char::is_control) {
        return None;
    }
    Some(clip_chars(line, TURN_PROGRESS_MAX_CHARS))
}

pub(super) struct ObservabilityHook {
    tx: mpsc::Sender<Ev>,
    handoff: Option<Arc<Mutex<HandoffBatch>>>,
    session_progress: bool,
    progress: Option<Arc<TurnProgress>>,
    pending: Arc<Mutex<HashMap<u64, Pending>>>,
    inflight_tools: Arc<Mutex<HashMap<u64, String>>>,
    /// 流式思考进度节流：最近一次往会话吐「正在思考中」的时刻。
    reasoning_emit: Arc<Mutex<Option<Instant>>>,
    /// 本轮已结束的工具数，用于心跳里的「已完成 N 项」事实。
    completed_tools: Arc<AtomicUsize>,
    /// 最近一次发长工具进度心跳的时刻。
    last_tool_progress: Arc<Mutex<Option<Instant>>>,
    /// 真实模型 usage / 工具计数；测试可不挂。
    metrics: Option<Arc<TurnMetrics>>,
}

/// 后台心跳任务的生命周期守卫：离开当前回合作用域就取消，不跨回合泄漏。
pub(super) struct ToolHeartbeatGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for ToolHeartbeatGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl ObservabilityHook {
    pub(super) fn new(
        tx: mpsc::Sender<Ev>,
        handoff: Option<Arc<Mutex<HandoffBatch>>>,
        session_progress: bool,
        progress: Option<Arc<TurnProgress>>,
    ) -> Self {
        Self {
            tx,
            handoff,
            session_progress,
            progress,
            pending: Arc::new(Mutex::new(HashMap::new())),
            inflight_tools: Arc::new(Mutex::new(HashMap::new())),
            reasoning_emit: Arc::new(Mutex::new(None)),
            completed_tools: Arc::new(AtomicUsize::new(0)),
            last_tool_progress: Arc::new(Mutex::new(None)),
            metrics: None,
        }
    }

    pub(super) fn with_metrics(mut self, metrics: Arc<TurnMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// 给后台心跳任务一份共享同一组在飞工具状态的句柄。句柄持有期间任务才存在。
    pub(super) fn spawn_heartbeat(&self) -> ToolHeartbeatGuard {
        let hook = Self {
            tx: self.tx.clone(),
            handoff: self.handoff.clone(),
            session_progress: self.session_progress,
            progress: self.progress.clone(),
            pending: Arc::clone(&self.pending),
            inflight_tools: Arc::clone(&self.inflight_tools),
            reasoning_emit: Arc::clone(&self.reasoning_emit),
            completed_tools: Arc::clone(&self.completed_tools),
            last_tool_progress: Arc::clone(&self.last_tool_progress),
            metrics: self.metrics.clone(),
        };
        let handle = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(TOOL_PROGRESS_TICK_SECS));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Some(text) = hook.tool_progress_text_at(
                    Instant::now(),
                    Duration::from_secs(TOOL_PROGRESS_FIRST_SECS),
                    Duration::from_secs(TOOL_PROGRESS_REPEAT_SECS),
                ) {
                    let _ = hook.tx.try_send(Ev::Milestone(text));
                }
            }
        });
        ToolHeartbeatGuard(Some(handle))
    }

    /// 长工具调用的事实型进度：只说工具显示名、已等多久、同批并发与本轮完成数，
    /// 不读工具参数或输出，不新增模型调用。没有超过 first 的在飞工具时返回 None。
    fn tool_progress_text_at(
        &self,
        now: Instant,
        first: Duration,
        repeat: Duration,
    ) -> Option<String> {
        let active: Vec<(String, Duration)> = {
            let pending = self.pending.lock().unwrap();
            let inflight = self.inflight_tools.lock().unwrap();
            let mut rows: Vec<(String, Duration)> = inflight
                .iter()
                .filter_map(|(id, name)| {
                    let pending = pending.get(id)?;
                    let PendingKind::Tool { .. } = &pending.kind else {
                        return None;
                    };
                    Some((
                        name.clone(),
                        now.saturating_duration_since(pending.started),
                    ))
                })
                .collect();
            rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            rows
        };
        let (name, age) = active.first()?;
        if *age < first {
            return None;
        }
        {
            let mut last = self.last_tool_progress.lock().unwrap();
            if last.is_some_and(|previous| now.saturating_duration_since(previous) < repeat) {
                return None;
            }
            *last = Some(now);
        }
        let seconds = age.as_secs().max(1);
        let mut text = format!("仍在{}，已等 {seconds} 秒", tool_display_name(name));
        if active.len() > 1 {
            text.push_str(&format!("；同批 {} 项在跑", active.len()));
        }
        let completed = self.completed_tools.load(Ordering::Relaxed);
        if completed > 0 {
            text.push_str(&format!("，本轮已完成 {completed} 项"));
        }
        Some(clip_chars(&text, 160))
    }

    async fn emit(&self, ev: Ev) {
        // Tool outcomes feed durable task progress and must not be dropped.
        // Status/reasoning updates are UI-only: keep the model loop moving even
        // when a slow UI consumer has a full channel.
        if matches!(ev, Ev::ToolEvent { .. }) {
            let _ = self.tx.send(ev).await;
        } else {
            let _ = self.tx.try_send(ev);
        }
    }
}

/// Translate Rig lifecycle hooks into Rumi's room-facing activity events.
/// Telemetry, token accounting and durable turn logs belong to Rig/tracing and
/// the Hub archive, not to this UI adapter.
impl AgentHook for ObservabilityHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        _event: CompletionCallEvent<'_>,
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
        CompletionCallAction::Continue
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        match event.kind {
            EffectKind::Completion { .. } => {
                self.pending.lock().unwrap().insert(
                    event.id.as_u64(),
                    Pending {
                        started: Instant::now(),
                        kind: PendingKind::Completion { turn: event.turn },
                    },
                );
                self.emit(Ev::Status(completion_status_text(event.turn)))
                    .await;
                self.emit(Ev::Execution(ExecutionState::Running)).await;
            }
            EffectKind::ToolCall { name, .. } => {
                {
                    let mut pending = self.pending.lock().unwrap();
                    let mut inflight = self.inflight_tools.lock().unwrap();
                    if inflight.is_empty() {
                        *self.last_tool_progress.lock().unwrap() = None;
                    }
                    pending.insert(
                        event.id.as_u64(),
                        Pending {
                            started: Instant::now(),
                            kind: PendingKind::Tool { turn: event.turn },
                        },
                    );
                    inflight.insert(event.id.as_u64(), name.clone());
                }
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
        let turn = pending.as_ref().map(|pending| pending.turn()).unwrap_or(event.turn);
        if let Some(metrics) = &self.metrics {
            match event.kind {
                EffectKind::Completion { .. } => {
                    metrics.model_calls.fetch_add(1, Ordering::Relaxed);
                    if let Some(response) = event.completion() {
                        metrics.usage_reported_calls.fetch_add(1, Ordering::Relaxed);
                        let usage = &response.usage;
                        if let Some(value) = usage.input_tokens {
                            metrics.input_tokens.fetch_add(value, Ordering::Relaxed);
                        }
                        if let Some(value) = usage.output_tokens {
                            metrics.output_tokens.fetch_add(value, Ordering::Relaxed);
                        }
                        if let Some(value) = usage.cached_input_tokens {
                            metrics.cached_input_tokens.fetch_add(value, Ordering::Relaxed);
                        }
                        if let Some(value) = usage.reasoning_tokens {
                            metrics.reasoning_tokens.fetch_add(value, Ordering::Relaxed);
                        }
                    }
                }
                EffectKind::ToolCall { .. } => {
                    metrics.tool_calls.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }

        match event.kind {
            EffectKind::ToolCall { name, args } => {
                self.inflight_tools
                    .lock()
                    .unwrap()
                    .remove(&event.id.as_u64());
                self.completed_tools.fetch_add(1, Ordering::Relaxed);
                let failed = event.outcome.is_err()
                    || event.tool_result().is_some_and(|result| result.is_error());
                if failed {
                    if let Some(metrics) = &self.metrics {
                        metrics.failed_tool_calls.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let parsed_args = serde_json::from_str::<Value>(args);
                let parsed = parsed_args.as_ref();
                let output = event.tool_result().map(|result| result.output());
                let raw = || {
                    let error = event
                        .outcome
                        .as_ref()
                        .err()
                        .map(|report| report.message.as_str());
                    tool_output_text(output, error)
                };
                let created_id = if !failed
                    && super::tools::task::is_task_tool(&name)
                    && parsed.is_ok_and(|args| {
                        let action = tool_arg_action(args);
                        action.eq_ignore_ascii_case("create")
                            || action.eq_ignore_ascii_case("promote")
                    })
                {
                    super::tools::task::created_id(raw().as_ref())
                } else {
                    None
                };
                let created_target = created_id.as_deref().map(|id| format!("create {id}"));
                if let Some(handoff) = &self.handoff {
                    let candidate = created_id.map(|id| (id, true));
                    let mut batch = handoff.lock().unwrap();
                    match candidate {
                        Some((id, requested)) => {
                            batch.ids.push(id);
                            batch.requested |= requested;
                        }
                        None => batch.require_reply(),
                    }
                }
                let result = tool_event_result(failed, elapsed_ms);
                let action = tool_action_name(&name);
                let target = created_target
                    .or_else(|| parsed.ok().map(|args| tool_event_target(&name, args)))
                    .unwrap_or_default();
                if let Some(progress) = &self.progress {
                    if !failed && !super::tools::task::is_task_tool(&name) {
                        progress.record_tool(&action, &target);
                    }
                }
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
                OutcomeAction::Proceed
            }
            EffectKind::Completion { .. } => {
                if event.outcome.is_ok() {
                    if let Some(response) = event.completion() {
                        if let Some(text) = session_progress(&response.choice) {
                            if self.session_progress && turn > 1 {
                                self.emit(Ev::SessionProgress(text.clone())).await;
                            }
                            if let Some(progress) = &self.progress {
                                progress.record_prose(&text);
                            }
                        }
                    }
                }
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
        if !self.session_progress || reasoning_excerpt(event.aggregated).is_none() {
            return ObservationAction::Continue;
        }
        let now = Instant::now();
        {
            let mut last = self.reasoning_emit.lock().unwrap();
            if last.is_some_and(|at| now.duration_since(at) < Duration::from_millis(400)) {
                return ObservationAction::Continue;
            }
            *last = Some(now);
        }
        self.emit(Ev::Status("正在思考中".into())).await;
        ObservationAction::Continue
    }
}

impl Pending {
    fn turn(&self) -> usize {
        match self.kind {
            PendingKind::Completion { turn } | PendingKind::Tool { turn } => turn,
        }
    }
}

/// 回合内上下文压缩：历史涨过压缩线就把早先的工具输出压成「开头 + 原长度」。
/// 只改工具结果正文，不删消息、不动调用与结果的配对，也不额外调模型；
/// 尾部最近消息按 `keep_recent_tokens` 原样保留。
///
/// 压缩线取 `llm.json` 的 `compact_at_tokens` 与 `history_trim_at_tokens` 中更早者
/// （默认 1M / 32K），保留开头字符数取 `tool_result_head_chars`（默认 512），
/// 配置每轮重读，改完下一条消息生效。
pub(super) struct ContextBudgetHook {
    trim_at_tokens: u64,
    keep_recent_tokens: u64,
    head_chars: usize,
}

impl ContextBudgetHook {
    pub(super) fn new(
        compact_at_tokens: u64,
        keep_recent_tokens: u64,
        history_trim_at_tokens: u64,
        head_chars: usize,
    ) -> Self {
        Self {
            trim_at_tokens: compact_at_tokens.min(history_trim_at_tokens),
            keep_recent_tokens,
            head_chars,
        }
    }
}

impl AgentHook for ContextBudgetHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let Some(history) = trim_history(
            event.history,
            self.trim_at_tokens,
            self.keep_recent_tokens,
            self.head_chars,
        ) else {
            return CompletionCallAction::Continue;
        };
        CompletionCallAction::Patch(RequestPatch {
            history: Some(history),
            ..RequestPatch::default()
        })
    }
}

#[cfg(test)]
fn estimate_tokens(history: &[Arc<Message>]) -> u64 {
    history
        .iter()
        .map(|message| message_tokens(message))
        .fold(0u64, u64::saturating_add)
}

fn exceeds_token_budget(history: &[Arc<Message>], limit: u64) -> bool {
    let mut total = 0u64;
    for message in history {
        total = total.saturating_add(message_tokens(message));
        if total > limit {
            return true;
        }
    }
    false
}

/// 超出预算返回压过的历史，否则 `None`。尾部按 token 预算原样保留；
/// 单条就超预算的消息（如一次返回几 MB 的工具输出）不能靠「最后一条」身份逃过压缩，
/// 否则下一轮请求会直接撑爆模型窗口。
fn trim_history(
    history: &[Arc<Message>],
    trim_at_tokens: u64,
    keep_recent_tokens: u64,
    head_chars: usize,
) -> Option<Vec<Arc<Message>>> {
    if !exceeds_token_budget(history, trim_at_tokens) {
        return None;
    }
    let mut tail = history.len();
    let mut kept = 0u64;
    while tail > 0 {
        let tokens = message_tokens(&history[tail - 1]);
        if kept.saturating_add(tokens) > keep_recent_tokens {
            break;
        }
        kept = kept.saturating_add(tokens);
        tail -= 1;
    }
    let mut changed = false;
    let mut trimmed = Vec::with_capacity(history.len());
    for (index, message) in history.iter().enumerate() {
        let shrunk = (index < tail)
            .then(|| shrunken_message(message, head_chars))
            .flatten();
        match shrunk {
            Some(message) => {
                changed = true;
                trimmed.push(Arc::new(message));
            }
            None => trimmed.push(Arc::clone(message)),
        }
    }
    changed.then_some(trimmed)
}

fn shrink_user_item(item: &UserContent, head_chars: usize) -> Option<UserContent> {
    let UserContent::ToolResult(result) = item else {
        return None;
    };
    let mut parts: Option<Vec<ToolResultContent>> = None;
    for (index, part) in result.content.iter().enumerate() {
        let replacement = match part {
            ToolResultContent::Text(text)
                if text.text.chars().count() > head_chars
                    && !is_clipped_tool_text(&text.text) =>
            {
                Some(ToolResultContent::Text(Text::new(clipped_tool_text(
                    &text.text, head_chars,
                ))))
            }
            ToolResultContent::Image(_) => Some(ToolResultContent::Text(Text::new(
                "[早先的工具图片已省略]",
            ))),
            _ => None,
        };
        match replacement {
            Some(replacement) => {
                if parts.is_none() {
                    parts = Some(result.content[..index].to_vec());
                }
                parts.as_mut().expect("parts initialized").push(replacement);
            }
            None => {
                if let Some(parts) = parts.as_mut() {
                    parts.push(part.clone());
                }
            }
        }
    }
    parts.map(|content| {
        UserContent::ToolResult(ToolResult {
            content,
            ..result.clone()
        })
    })
}

fn shrunken_message(message: &Message, head_chars: usize) -> Option<Message> {
    let Message::User { content } = message else {
        return None;
    };
    let mut out: Option<Vec<UserContent>> = None;
    for (index, item) in content.iter().enumerate() {
        match shrink_user_item(item, head_chars) {
            Some(replacement) => {
                if out.is_none() {
                    out = Some(content[..index].to_vec());
                }
                out.as_mut().expect("out initialized").push(replacement);
            }
            None => {
                if let Some(out) = out.as_mut() {
                    out.push(item.clone());
                }
            }
        }
    }
    out.map(|content| Message::User { content })
}

fn clipped_tool_text(text: &str, head_chars: usize) -> String {
    let total = text.chars().count();
    let head: String = text.chars().take(head_chars).collect();
    format!("[工具输出已压缩：原文 {total} 字，只留开头]\n{head}")
}

/// 已压缩过的工具输出不再二次压缩（兼容旧版前缀，避免每轮越压越短）。
fn is_clipped_tool_text(text: &str) -> bool {
    text.starts_with("[工具输出已压缩：") || text.starts_with("[早先的工具输出已压缩：")
}

/// 流式思考摘录：取累计推理的最后一行（当前正在想的那句），裁到 60 字。
fn reasoning_excerpt(aggregated: &str) -> Option<String> {
    let line = aggregated.trim().lines().last().unwrap_or("").trim();
    (!line.is_empty()).then(|| crate::clip_head(line, 60))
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
        "rumi_cron" => "管理定时".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_note" => "管理笔记".into(),
        name if super::tools::task::is_task_tool(name) => "管理任务".into(),
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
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
        "rumi_cron" => "管理定时".into(),
        "rumi_devices" => "查询设备".into(),
        "rumi_note" => "管理笔记".into(),
        name if super::tools::task::is_task_tool(name) => "管理任务".into(),
        "read" => "读取文件".into(),
        "write" => "写入文件".into(),
        "edit" => "修改文件".into(),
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
fn tool_arg_action(args: &Value) -> &str {
    args.get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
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
        "shell" => field(&["command", "cmd"]),
        name if super::tools::task::is_task_tool(name) => {
            join_action_target(field(&["action"]), field(&["task_id", "id"]))
        }
        "rumi_note" => join_action_target(
            field(&["action"]),
            field(&["name", "new_name", "target", "path"]),
        ),
        "rumi_cron" | "rumi_devices" => {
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
    let leaf = name
        .trim()
        .rsplit(['/', '.'])
        .next()
        .unwrap_or("");
    leaf.to_ascii_lowercase()
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// 任务线执行器可见的轮次提示：每轮把「当前第几轮 / 共几轮 / 还剩几轮」写进本轮 preamble，
/// 最后一轮直接要求交回阶段结果；同时把实际用到的轮次记到共享计数，外层重跑共用同一份总上限。
pub(super) struct TurnBudgetHook {
    base_preamble: String,
    offset: usize,
    limit: usize,
    used: Arc<AtomicUsize>,
}

impl TurnBudgetHook {
    pub(super) fn new(
        base_preamble: String,
        used: Arc<AtomicUsize>,
        offset: usize,
        limit: usize,
    ) -> Self {
        Self {
            base_preamble,
            offset,
            limit,
            used,
        }
    }
}

impl AgentHook for TurnBudgetHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let turn = self.offset + event.turn;
        self.used.fetch_max(turn, Ordering::Relaxed);
        CompletionCallAction::Patch(
            RequestPatch::new().preamble(format!(
                "{}\n\n{}",
                self.base_preamble,
                task_turn_note(turn, self.limit)
            )),
        )
    }
}

/// 会话轮收束钩子：只记录实际用到的模型调用次数；在最后两轮才改写 preamble，
/// 先提醒收束、最后一轮明确要求停止调用工具并给出结果。前几轮不加额外提示。
pub(super) struct SessionTurnBudgetHook {
    base_preamble: String,
    offset: usize,
    limit: usize,
    used: Arc<AtomicUsize>,
}

impl SessionTurnBudgetHook {
    pub(super) fn new(
        base_preamble: String,
        used: Arc<AtomicUsize>,
        offset: usize,
        limit: usize,
    ) -> Self {
        Self {
            base_preamble,
            offset,
            limit,
            used,
        }
    }
}

impl AgentHook for SessionTurnBudgetHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        let turn = self.offset + event.turn;
        self.used.fetch_max(turn, Ordering::Relaxed);
        match session_turn_note(turn, self.limit) {
            Some(note) => {
                CompletionCallAction::Patch(RequestPatch::new().preamble(format!(
                    "{}\n\n{}",
                    self.base_preamble, note
                )))
            }
            None => CompletionCallAction::Continue,
        }
    }
}

/// 会话线临近硬上限时的收束提示；未到末两轮返回 None，不干扰正常回复。
pub(super) fn session_turn_note(turn: usize, limit: usize) -> Option<String> {
    let remaining = limit.saturating_sub(turn);
    let turn = turn.min(limit);
    match remaining {
        0 => Some(format!(
            "对话收束：第 {turn}/{limit} 轮，这是最后一轮。不要再调用工具；直接用自然语言给用户结果和下一步，没做完的如实说明。"
        )),
        1 => Some(format!(
            "对话收束：第 {turn}/{limit} 轮，还剩 1 轮。停止开新方向，下一轮直接给用户结果和下一步。"
        )),
        _ => None,
    }
}

/// 任务线当前轮次与剩余轮数：执行器据此决定何时先交阶段结果。
pub(super) fn task_turn_note(turn: usize, limit: usize) -> String {
    let remaining = limit.saturating_sub(turn);
    let turn = turn.min(limit);
    if remaining == 0 {
        format!(
            "执行轮次：第 {turn}/{limit} 轮，这是最后一轮。请直接交回阶段结果：已经做成什么、还差什么、下一步是什么；没做完的不要写成已完成。"
        )
    } else {
        format!("执行轮次：第 {turn}/{limit} 轮，还剩 {remaining} 轮。接近上限时先交回阶段结果。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::agent::model_gateway::DEFAULT_HISTORY_TRIM_AT_TOKENS;
    use rig_core::message::{CallId, ToolName};

    fn tool_result_message(call: &str, text: &str) -> Arc<Message> {
        Arc::new(Message::User {
            content: vec![UserContent::tool_result(
                CallId::from_wire(call),
                ToolName::new("shell").unwrap(),
                vec![ToolResultContent::text(text)],
            )],
        })
    }

    #[test]
    fn context_budget_compresses_old_tool_outputs_only() {
        let big = "界".repeat(20_000);
        let history: Vec<_> = (0..4)
            .map(|index| tool_result_message(&format!("call-{index}"), &big))
            .collect();
        let trimmed = trim_history(&history, DEFAULT_HISTORY_TRIM_AT_TOKENS, 25_000, 512)
            .expect("应压掉旧工具输出");
        assert_eq!(trimmed.len(), history.len());
        assert!(estimate_tokens(&trimmed) < estimate_tokens(&history));
        // 最近一条在保留预算内，原样不动。
        assert_eq!(trimmed[3].as_ref(), history[3].as_ref());
        // 早先的结果压成开头 + 原长度。
        let Message::User { content } = trimmed[0].as_ref() else {
            panic!("结构应保持为用户消息");
        };
        let text = content[0].as_tool_result().unwrap().content[0]
            .as_text()
            .unwrap();
        assert!(text.starts_with("[工具输出已压缩：原文 20000 字"));
    }

    #[test]
    fn context_budget_trims_old_tool_outputs_before_legacy_48k_threshold() {
        let big = "界".repeat(19_000);
        let history = vec![
            tool_result_message("call-old", &big),
            tool_result_message("call-recent", &big),
        ];
        let before = estimate_tokens(&history);
        assert!(before > DEFAULT_HISTORY_TRIM_AT_TOKENS);
        assert!(before < 48_000);
        // 旧 48K 默认不会触发压缩，新 32K 默认应立即压掉旧工具输出。
        assert!(trim_history(&history, 48_000, 20_000, 512).is_none());
        let trimmed = trim_history(&history, DEFAULT_HISTORY_TRIM_AT_TOKENS, 20_000, 512)
            .expect("超过 32K 默认线后应压掉旧工具输出");
        assert!(estimate_tokens(&trimmed) < before);
        assert_eq!(trimmed[1].as_ref(), history[1].as_ref());
        let Message::User { content } = trimmed[0].as_ref() else {
            panic!("结构应保持为用户消息");
        };
        let text = content[0].as_tool_result().unwrap().content[0]
            .as_text()
            .unwrap();
        assert!(text.starts_with("[工具输出已压缩：原文 19000 字"));
    }

    #[test]
    fn context_budget_compresses_an_oversized_newest_tool_output() {
        let history = vec![
            tool_result_message("call-old", "ok"),
            tool_result_message("call-huge", &"a".repeat(3_000_000)),
        ];
        let trimmed = trim_history(&history, DEFAULT_HISTORY_TRIM_AT_TOKENS, 25_000, 512)
            .expect("最后一条也应被压缩");
        assert!(estimate_tokens(&trimmed) < DEFAULT_HISTORY_TRIM_AT_TOKENS);
        let Message::User { content } = trimmed[1].as_ref() else {
            panic!("结构应保持为用户消息");
        };
        let text = content[0].as_tool_result().unwrap().content[0]
            .as_text()
            .unwrap();
        assert!(text.starts_with("[工具输出已压缩：原文 3000000 字"));
    }

    #[test]
    fn context_budget_head_chars_is_configurable() {
        let history = vec![tool_result_message("call-huge", &"a".repeat(3_000_000))];
        let trimmed = trim_history(&history, DEFAULT_HISTORY_TRIM_AT_TOKENS, 25_000, 64)
            .expect("应压掉超大工具输出");
        let Message::User { content } = trimmed[0].as_ref() else {
            panic!("结构应保持为用户消息");
        };
        let text = content[0].as_tool_result().unwrap().content[0]
            .as_text()
            .unwrap();
        let head = text.rsplit('\n').next().unwrap();
        assert_eq!(head.chars().count(), 64);
    }

    #[test]
    fn context_budget_line_follows_compact_at_tokens_below_the_cap() {
        assert_eq!(
            ContextBudgetHook::new(20_000, 20_000, DEFAULT_HISTORY_TRIM_AT_TOKENS, 512)
                .trim_at_tokens,
            20_000
        );
        assert_eq!(
            ContextBudgetHook::new(1_000_000, 20_000, DEFAULT_HISTORY_TRIM_AT_TOKENS, 512)
                .trim_at_tokens,
            DEFAULT_HISTORY_TRIM_AT_TOKENS
        );
        assert_eq!(
            ContextBudgetHook::new(1_000_000, 20_000, 100_000, 512).trim_at_tokens,
            100_000
        );
    }

    #[test]
    fn turn_metrics_snapshot_reports_real_counters_and_omits_unreported_usage() {
        let metrics = TurnMetrics::default();
        metrics.record_history(&[
            HistoryTurn { id: "a".into(), text: "状态与证据".into(), ..Default::default() },
            HistoryTurn { id: "b".into(), text: "最近结论".into(), ..Default::default() },
        ]);
        metrics.model_calls.fetch_add(2, Ordering::Relaxed);
        metrics.tool_calls.fetch_add(3, Ordering::Relaxed);
        metrics.failed_tool_calls.fetch_add(1, Ordering::Relaxed);
        let raw = metrics.snapshot();
        assert_eq!(raw["history_turns"], 2);
        assert_eq!(raw["history_chars"], 9);
        assert_eq!(raw["model_calls"], 2);
        assert_eq!(raw["tool_calls"], 3);
        assert!(raw.get("input_tokens").is_none(), "模型未上报时不能伪造成 0 token");

        metrics.usage_reported_calls.fetch_add(1, Ordering::Relaxed);
        metrics.input_tokens.fetch_add(1200, Ordering::Relaxed);
        metrics.output_tokens.fetch_add(80, Ordering::Relaxed);
        metrics.cached_input_tokens.fetch_add(900, Ordering::Relaxed);
        let reported = metrics.snapshot();
        assert_eq!(reported["usage_reported_calls"], 1);
        assert_eq!(reported["input_tokens"], 1200);
        assert_eq!(reported["output_tokens"], 80);
        assert_eq!(reported["cached_input_tokens"], 900);
    }

    #[test]
    fn context_budget_leaves_small_history_alone() {
        let history = vec![
            tool_result_message("call-1", &"界".repeat(1_000)),
            tool_result_message("call-2", "ok"),
        ];
        assert!(trim_history(&history, DEFAULT_HISTORY_TRIM_AT_TOKENS, 25_000, 512).is_none());
    }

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
    fn long_tool_progress_reports_factual_elapsed_and_throttles() {
        let (tx, _rx) = mpsc::channel(8);
        let hook = ObservabilityHook::new(tx, None, false, None);
        let started = Instant::now();
        {
            let mut pending = hook.pending.lock().unwrap();
            pending.insert(
                1,
                Pending {
                    started,
                    kind: PendingKind::Tool { turn: 1 },
                },
            );
            pending.insert(
                2,
                Pending {
                    started,
                    kind: PendingKind::Completion { turn: 1 },
                },
            );
        }
        hook.inflight_tools
            .lock()
            .unwrap()
            .insert(1, "mcp_aide_get_session".into());
        let first = Duration::from_secs(15);
        let repeat = Duration::from_secs(60);
        assert!(hook
            .tool_progress_text_at(started + Duration::from_secs(5), first, repeat)
            .is_none());
        let line = hook
            .tool_progress_text_at(started + Duration::from_secs(45), first, repeat)
            .expect("超过阈值应有一条心跳");
        assert!(line.contains("仍在调用工具 mcp_aide_get_session"), "{line}");
        assert!(line.contains("已等 45 秒"), "{line}");
        assert!(!line.contains("同批"), "{line}");
        assert!(!line.contains("已完成"), "{line}");
        assert!(
            hook.tool_progress_text_at(started + Duration::from_secs(50), first, repeat)
                .is_none(),
            "重复间隔内不刷屏"
        );
        hook.inflight_tools
            .lock()
            .unwrap()
            .insert(3, "shell".into());
        hook.pending.lock().unwrap().insert(
            3,
            Pending {
                started: started + Duration::from_secs(20),
                kind: PendingKind::Tool { turn: 2 },
            },
        );
        hook.completed_tools.store(2, Ordering::Relaxed);
        let later = hook
            .tool_progress_text_at(started + Duration::from_secs(110), first, repeat)
            .expect("过重复间隔后再次心跳");
        assert!(later.contains("已等 110 秒"), "{later}");
        assert!(later.contains("同批 2 项在跑"), "{later}");
        assert!(later.contains("本轮已完成 2 项"), "{later}");
        assert!(!later.contains("token="), "进度不带参数或输出：{later}");
    }

    #[tokio::test]
    async fn heartbeat_task_sends_milestone_while_tool_stays_in_flight() {
        let (tx, mut rx) = mpsc::channel(8);
        let hook = ObservabilityHook::new(tx, None, false, None);
        hook.pending.lock().unwrap().insert(
            1,
            Pending {
                started: Instant::now() - Duration::from_secs(20),
                kind: PendingKind::Tool { turn: 1 },
            },
        );
        hook.inflight_tools
            .lock()
            .unwrap()
            .insert(1, "shell".into());
        let _guard = hook.spawn_heartbeat();
        let event = tokio::time::timeout(Duration::from_secs(8), rx.recv())
            .await
            .expect("心跳任务应发出一条进度")
            .expect("事件通道未关闭");
        match event {
            Ev::Milestone(text) => {
                assert!(text.contains("仍在执行命令（shell）"), "{text}");
                assert!(text.contains("已等"), "{text}");
            }
            other => panic!("心跳应走进度事件而不是工具回执：{other:?}"),
        }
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
    }
}
