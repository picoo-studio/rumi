//! Mid-run compaction: trigger rig-memory compaction between model calls.
//!
//! RequestPatch.history only applies to the current completion, so a compacted
//! view is reused on later calls and merged with messages added since.
//!
//! 追问也在这里插入（同一个 hook 独占 history 补丁，避免两个 hook 互相覆盖）：
//! 顺序固定为“先按需压缩原历史，再把追问原文插回去”。压缩只看原历史，
//! 追问永远以原文保留在压缩结果之后，不会被摘要吞掉。
//!
//! 越过预算时先做轮内压缩（[`trim_tool_results`]）：只砍中间工具结果的正文，
//! 不动用户消息、不动尾段最近一轮、不改消息条数与顺序，一次本地改写就能把
//! 请求体收回预算内；只有它砍不动（中间没有长工具结果）才走摘要压缩。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, OutcomeAction, OutcomeEvent,
    RequestPatch,
};
use rig_core::completion::Message;
use rig_core::effect::EffectKind;
use rig_core::message::{ToolResultContent, UserContent};
use tokio::sync::{mpsc, watch};

use crate::agent::archive::Rec;
use crate::agent::llm::Ev;
use crate::agent::local_model::{chat_completion, ChatConfig, ModelError};
use crate::agent::rig_memory::{
    apply_message_compact, estimate_tokens_of_messages, plan_message_compact, summary_prompts,
    MemorySettings,
};
use crate::agent::tools::plan::PlanUpdate;
use rumi_core::protocol::{Todo, STOPPED};

/// 单个会话最多做几次摘要压缩。软触发线低于工具面固定开销时，压完仍然越线，
/// 没上限就会每个边界压一次；到顶就照常跑，只留一行日志。
const MAX_MID_COMPACTS: usize = 3;

pub(crate) struct MidCompactHook {
    followups: Followups,
    config: ChatConfig,
    settings: MemorySettings,
    cancel: watch::Receiver<bool>,
    tx: mpsc::Sender<Ev>,
    rec: Option<Arc<Rec>>,
    promotable: bool,
    state: Mutex<MidCompactState>,
}

struct MidCompactState {
    /// 会话级标定：服务端真值比「历史＋提示」估算多出的固定开销
    /// （system 前言＋工具 schema）。之后所有比较统一用 估算＋overhead。
    overhead_tokens: Option<u64>,
    /// 上一次实际发出请求体的本地估算，下一次真值回来时用来重算标定。
    sent_estimate: Option<u64>,
    /// 服务端真值：只用来标定 overhead 和溢出兜底，不直接与软线比。
    last_real_input_tokens: Option<u64>,
    last_real_sent_len: usize,
    pending_sent_len: usize,
    /// 上一次压缩失败时的 source_len：同一档不再重试，历史长出新消息才再试。
    failed_source_len: Option<usize>,
    /// 本会话已发起的摘要压缩次数。
    compact_count: usize,
    view: Option<CompactedView>,
    started: Instant,
    plan: Option<PlanUpdate>,
    gate: PromoteGate,
}

struct CompactedView {
    history: Vec<Message>,
    source_len: usize,
}

enum MidPlan {
    Continue,
    Reuse(Vec<Message>),
    Compact {
        history: Vec<Message>,
        tokens: u64,
        source_len: usize,
    },
    /// 轮内压缩：中间工具结果已收，历史结构与条数不变。
    Trim {
        history: Vec<Message>,
        tokens: u64,
        source_len: usize,
    },
}

impl MidCompactHook {
    pub(crate) fn new(
        config: ChatConfig,
        settings: MemorySettings,
        cancel: watch::Receiver<bool>,
        tx: mpsc::Sender<Ev>,
        rec: Option<Arc<Rec>>,
        followups: Followups,
        promotable: bool,
    ) -> Self {
        Self {
            followups,
            config,
            settings,
            cancel,
            tx,
            rec,
            promotable,
            state: Mutex::new(MidCompactState {
                overhead_tokens: None,
                sent_estimate: None,
                last_real_input_tokens: None,
                last_real_sent_len: 0,
                pending_sent_len: 0,
                failed_source_len: None,
                compact_count: 0,
                view: None,
                started: Instant::now(),
                plan: None,
                gate: PromoteGate::new(),
            }),
        }
    }
}

impl AgentHook for MidCompactHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        // 让位优先于一切：hub 已经把这一轮快照成任务卡，且写入权已转给那张卡。
        // 这里已经在工具结果之后（on_completion_call 就在下一次模型调用前），
        // 所以「等当前工具调用跑完再让位」是天然成立的，不硬切断调用。
        if let Some(card_id) = self.followups.take_yield() {
            let _ = self
                .tx
                .send(Ev::Milestone(format!(
                    "让位：上一件事已转任务 {card_id}，这一轮在工具边界收口"
                )))
                .await;
            return CompletionCallAction::Stop(format!(
                "{}{card_id}",
                crate::agent::followup::YIELD_STOP_PREFIX
            ));
        }
        let long_task = self.long_task_plan();
        let fresh = self.followups.absorb(event.history);
        for item in &fresh {
            let _ = self
                .tx
                .send(Ev::ToolEvent {
                    action: crate::agent::followup::INJECTED_ACTION.into(),
                    target: item.id.clone(),
                    result: String::new(),
                })
                .await;
            let _ = self
                .tx
                .send(Ev::Milestone(format!(
                    "已插入追问：{}",
                    crate::clip_head(item.text.trim(), 60)
                )))
                .await;
        }
        for reason in self.followups.absorb_notices(event.history) {
            let _ = self
                .tx
                .send(Ev::Milestone(format!(
                    "计划回执已插入：{}",
                    crate::clip_head(reason.trim(), 60)
                )))
                .await;
        }
        let prompt_tokens = crate_estimate_one(event.prompt);
        let extra = self.followups.tokens();
        let plan = {
            let state = self.state.lock().unwrap();
            state.plan(event, self.settings, extra)
        };
        let (action, view) = match plan {
            MidPlan::Continue => {
                let base: Vec<Message> = event
                    .history
                    .iter()
                    .map(|message| (**message).clone())
                    .collect();
                if self.followups.is_empty() && long_task.is_none() {
                    self.state.lock().unwrap().note_sent(&base, prompt_tokens);
                    return CompletionCallAction::Continue;
                }
                (Some(base), None)
            }
            MidPlan::Reuse(history) => {
                let view = self.state.lock().unwrap().view_bounds();
                (Some(history), view)
            }
            MidPlan::Trim {
                history,
                tokens,
                source_len,
            } => {
                self.record_trim(tokens, &history, source_len).await;
                let view = self.state.lock().unwrap().view_bounds();
                (Some(history), view)
            }
            MidPlan::Compact {
                history,
                tokens,
                source_len,
            } => match self.compact(history, tokens, source_len).await {
                Ok(history) => {
                    let view = self.state.lock().unwrap().view_bounds();
                    (Some(history), view)
                }
                Err(action) => return action,
            },
        };
        let Some(history) = action else {
            return CompletionCallAction::Continue;
        };
        let mut history = self.followups.splice(history, view);
        if let Some(update) = long_task {
            history.push(Message::user(long_task_message(&update)));
        }
        self.state
            .lock()
            .unwrap()
            .note_sent(&history, prompt_tokens);
        CompletionCallAction::Patch(RequestPatch::new().history(history))
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        self.capture_plan(&event);
        if !matches!(event.kind, EffectKind::Completion { .. }) {
            return OutcomeAction::Proceed;
        }
        if let Some(response) = event.completion() {
            if let Some(input_tokens) = response.usage.input_tokens {
                self.state.lock().unwrap().calibrate(input_tokens);
            }
        }
        OutcomeAction::Proceed
    }
}

impl MidCompactHook {
    /// 运行超过阈值的会话把当前计划转成持久任务；之后每个补全边界继续注入，
    /// 直到本轮 settle。计划变了才再推一次，避免同一条计划反复刷屏。
    fn long_task_plan(&self) -> Option<PlanUpdate> {
        let step = {
            let mut state = self.state.lock().unwrap();
            let elapsed = state.started.elapsed();
            let plan = state.plan.clone();
            promote_step(self.promotable, elapsed, plan.as_ref(), &mut state.gate)
        };
        let (plan, decision) = step?;
        let sent = match decision {
            PromoteDecision::Keep => true,
            PromoteDecision::Promote => self.tx.try_send(Ev::PromotePlan(plan.clone())).is_ok(),
            PromoteDecision::Refresh => self.tx.try_send(Ev::Plan(plan.clone())).is_ok(),
        };
        if !sent {
            self.state.lock().unwrap().gate.undo();
        }
        Some(plan)
    }

    /// 计划只在 `rumi_plan` 调用成功时更新。这里自己存一份，不依赖别处的落盘时机：
    /// 补全边界可能早于 hub 处理计划事件。
    fn capture_plan(&self, event: &OutcomeEvent<'_>) {
        let EffectKind::ToolCall { name, args } = &event.kind else {
            return;
        };
        if name != "rumi_plan" || event.outcome.is_err() {
            return;
        }
        if event.tool_result().is_some_and(|result| result.is_error()) {
            return;
        }
        let Ok(args) = serde_json::from_str::<serde_json::Value>(args) else {
            return;
        };
        let Ok(update) = crate::agent::tools::plan::parse(&args) else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        if update.meta_only {
            let mut base = state.plan.clone().unwrap_or_default();
            base.meta = update.meta;
            base.meta_only = false;
            state.plan = Some(base);
        } else {
            state.plan = Some(update);
        }
    }

    /// 压缩原历史（不含追问）。成功返回压缩后的视图；失败时有旧视图就沿用，
    /// 否则原样继续；取消则停止。
    async fn compact(
        &self,
        history: Vec<Message>,
        tokens: u64,
        source_len: usize,
    ) -> Result<Vec<Message>, CompletionCallAction> {
        let attempt = {
            let mut state = self.state.lock().unwrap();
            state.compact_count += 1;
            state.compact_count
        };
        if attempt >= MAX_MID_COMPACTS {
            self.log_skip(
                "compact_cap",
                tokens,
                source_len,
                format!("本会话已压缩 {attempt} 次，到顶后不再压缩"),
            );
        }
        let _ = self
            .tx
            .send(Ev::Milestone("正在压缩会话上下文".into()))
            .await;
        let started = Instant::now();
        let mut cancel = self.cancel.clone();
        match compact_messages(&self.config, &mut cancel, self.settings, history.clone()).await {
            Ok(compacted) => {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let after = estimate_tokens_of_messages(&compacted);
                self.log_compact(tokens, after, elapsed_ms, compacted.len());
                let mut state = self.state.lock().unwrap();
                state.failed_source_len = None;
                state.apply_view(&compacted, source_len);
                Ok(compacted)
            }
            Err(error) if error == STOPPED => Err(CompletionCallAction::Stop(STOPPED.into())),
            Err(_) => {
                // 失败退避：同一档 source_len 不再在每个边界重打网关，
                // 等历史真的长出新消息再说。
                {
                    let mut state = self.state.lock().unwrap();
                    state.failed_source_len = Some(source_len);
                    state.sent_estimate = None;
                    if state.view.is_none() {
                        state.pending_sent_len = history.len();
                    }
                }
                self.log_skip(
                    "compact_failed",
                    tokens,
                    source_len,
                    format!("压缩失败，{source_len} 条这段不再重试，历史变长后再试"),
                );
                if self.state.lock().unwrap().view.is_some() || !self.followups.is_empty() {
                    Ok(history)
                } else {
                    Err(CompletionCallAction::Continue)
                }
            }
        }
    }

    /// 轮内压缩落地：把裁剪结果记成压缩视图（后续边界继续复用它），
    /// 真实 token 数作废——请求体已经变了，下一次边界重新量。
    async fn record_trim(&self, tokens_before: u64, history: &[Message], source_len: usize) {
        let tokens_after = estimate_tokens_of_messages(history);
        {
            let mut state = self.state.lock().unwrap();
            state.apply_view(history, source_len);
        }
        self.log_trim(tokens_before, tokens_after, history.len());
        let _ = self
            .tx
            .send(Ev::Milestone(format!(
                "轮内压缩：中间工具结果已收，估算 {tokens_before} → {tokens_after} token"
            )))
            .await;
    }

    fn log_trim(&self, tokens_before: u64, tokens_after: u64, messages: usize) {
        let Some(rec) = &self.rec else {
            return;
        };
        let body = serde_json::json!({
            "type": "rig.memory",
            "mid_run": true,
            "trimmed": true,
            "compacted": false,
            "history_messages": messages,
            "tokens_before": tokens_before,
            "tokens_after": tokens_after,
        });
        rec.event(&body.to_string());
    }

    fn log_skip(&self, reason: &str, tokens: u64, messages: usize, note: String) {
        let Some(rec) = &self.rec else {
            return;
        };
        let body = serde_json::json!({
            "type": "rig.memory",
            "mid_run": true,
            "compacted": false,
            "skipped": reason,
            "note": note,
            "tokens": tokens,
            "history_messages": messages,
        });
        rec.event(&body.to_string());
    }

    fn log_compact(&self, tokens_before: u64, tokens_after: u64, elapsed_ms: u64, messages: usize) {
        let Some(rec) = &self.rec else {
            return;
        };
        let body = serde_json::json!({
            "type": "rig.memory",
            "mid_run": true,
            "compacted": true,
            "history_messages": messages,
            "tokens_before": tokens_before,
            "tokens_after": tokens_after,
            "elapsed_ms": elapsed_ms,
        });
        rec.event(&body.to_string());
    }
}

/// 会话持续超过这个时长就转成持久任务。
const LONG_TASK_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(180);

/// 是否该把计划推到 hub：第一次是转换，之后计划变了才是刷新。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromoteDecision {
    Keep,
    Promote,
    Refresh,
}

struct PromoteGate {
    threshold: std::time::Duration,
    promoted: bool,
    sent: Option<Vec<Todo>>,
}

impl PromoteGate {
    fn new() -> Self {
        Self {
            threshold: LONG_TASK_THRESHOLD,
            promoted: false,
            sent: None,
        }
    }

    fn decide(&mut self, items: &[Todo]) -> PromoteDecision {
        if !self.promoted {
            self.promoted = true;
            self.sent = Some(items.to_vec());
            return PromoteDecision::Promote;
        }
        if self.sent.as_deref() == Some(items) {
            return PromoteDecision::Keep;
        }
        self.sent = Some(items.to_vec());
        PromoteDecision::Refresh
    }

    /// 事件没能送进通道：回到未转换状态，下个边界重试。
    fn undo(&mut self) {
        self.promoted = false;
        self.sent = None;
    }
}

/// 判定这一步要不要转换/注入；`None` 表示本轮还没有可固定的计划或还没到阈值。
fn promote_step(
    promotable: bool,
    elapsed: std::time::Duration,
    plan: Option<&PlanUpdate>,
    gate: &mut PromoteGate,
) -> Option<(PlanUpdate, PromoteDecision)> {
    if !promotable {
        return None;
    }
    let plan = plan?;
    if plan.items.is_empty() || elapsed < gate.threshold {
        return None;
    }
    Some((plan.clone(), gate.decide(&plan.items)))
}

fn long_task_message(update: &PlanUpdate) -> String {
    let mut body = serde_json::json!({ "items": update.items });
    if let Some(meta) = &update.meta {
        body["meta"] = serde_json::to_value(meta).unwrap_or_default();
    }
    format!(
        "系统续跑信息：本会话已连续运行超过 3 分钟，已转为持久任务，进度在任务页显示。继续执行当前工作，并以此计划为准：\n{}",
        serde_json::to_string(&body).unwrap_or_default()
    )
}

impl MidCompactState {
    /// 记下实际发出去的请求体估算，下一次真值回来时用它标定 overhead。
    fn note_sent(&mut self, history: &[Message], prompt_tokens: u64) {
        self.pending_sent_len = history.len();
        self.sent_estimate =
            Some(estimate_tokens_of_messages(history).saturating_add(prompt_tokens));
    }

    /// 真值只做两件事：标定固定开销、溢出兜底。不再直接与软线比。
    fn calibrate(&mut self, real: u64) {
        self.last_real_input_tokens = Some(real);
        self.last_real_sent_len = self.pending_sent_len;
        if let Some(estimate) = self.sent_estimate {
            self.overhead_tokens = Some(calibrate_overhead(real, estimate));
        }
    }

    /// 压缩视图重建：标定连同真值一起作废，等下一次真值回来重算。
    fn drop_calibration(&mut self) {
        self.overhead_tokens = None;
        self.sent_estimate = None;
        self.last_real_input_tokens = None;
    }

    /// 压缩视图落地：替换视图并作废标定（等下一次真值回来重建）。
    fn apply_view(&mut self, history: &[Message], source_len: usize) {
        self.drop_calibration();
        self.view = Some(CompactedView {
            history: history.to_vec(),
            source_len,
        });
    }

    /// 当前压缩视图覆盖的原历史范围：(视图条数, 被替换的原历史条数)。
    fn view_bounds(&self) -> Option<(usize, usize)> {
        self.view
            .as_ref()
            .map(|view| (view.history.len(), view.source_len))
    }

    fn plan(
        &self,
        event: CompletionCallEvent<'_>,
        settings: MemorySettings,
        extra: u64,
    ) -> MidPlan {
        let effective = self.effective_history(event.history);
        let must_patch = self.view.is_some();
        if event.turn <= 1 {
            return if must_patch {
                MidPlan::Reuse(effective)
            } else {
                MidPlan::Continue
            };
        }
        let tokens = self
            .context_tokens(&effective, event.prompt)
            .saturating_add(extra);
        let should = settings.should_compact(tokens)
            || self.real_overflow(&effective, event.prompt, settings);
        if !should {
            return if must_patch {
                MidPlan::Reuse(effective)
            } else {
                MidPlan::Continue
            };
        }
        let source_len = event.history.len();
        // 先做便宜的轮内压缩；它只砍正文不发网关请求，所以既不算次数也不受退避限制。
        if let Some(history) = trim_tool_results(&effective, settings.keep_recent_tokens) {
            return MidPlan::Trim {
                history,
                tokens,
                source_len,
            };
        }
        // 到顶或这一段刚失败过：不再压，照原样继续跑（日志在计数/失败那一侧留过）。
        if self.compact_count >= MAX_MID_COMPACTS || self.failed_source_len == Some(source_len) {
            return if must_patch {
                MidPlan::Reuse(effective)
            } else {
                MidPlan::Continue
            };
        }
        MidPlan::Compact {
            history: effective,
            tokens,
            source_len,
        }
    }

    fn effective_history(&self, history: &[std::sync::Arc<Message>]) -> Vec<Message> {
        match &self.view {
            Some(view) if view.source_len <= history.len() => {
                let mut out = view.history.clone();
                out.extend(
                    history[view.source_len..]
                        .iter()
                        .map(|message| (**message).clone()),
                );
                out
            }
            _ => history.iter().map(|message| (**message).clone()).collect(),
        }
    }

    /// 统一口径：估算（历史＋提示）＋会话级标定开销。
    /// 服务端真值含 system 前言与工具 schema，本地估算不含，两边直接比会形成
    /// 「压一次→放行一步→再压」的锯齿；所以真值只标定成 overhead。
    fn context_tokens(&self, effective: &[Message], prompt: &Message) -> u64 {
        let estimated =
            estimate_tokens_of_messages(effective).saturating_add(crate_estimate_one(prompt));
        estimated.saturating_add(self.overhead_tokens.unwrap_or(0))
    }

    /// 真值兜底：工具面比标定时更大这类差量只有服务端看得见，
    /// 真值本身越过窗口时仍要压，但它不参与软线比较。
    fn real_overflow(
        &self,
        effective: &[Message],
        prompt: &Message,
        settings: MemorySettings,
    ) -> bool {
        let Some(real) = self.last_real_input_tokens else {
            return false;
        };
        if effective.len() < self.last_real_sent_len {
            return false;
        }
        let suffix = estimate_tokens_of_messages(&effective[self.last_real_sent_len..]);
        let real_tokens = real
            .saturating_add(suffix)
            .saturating_add(crate_estimate_one(prompt));
        settings
            .compaction()
            .should_compact(real_tokens, settings.context_window_tokens)
    }
}

/// 标定：真值减去上一次实际发出的请求体估算，剩下的就是固定开销。
/// 真值比估算还小（估算偏高）时按 0 算，不用负开销去把判断往下拽。
fn calibrate_overhead(real: u64, sent_estimate: u64) -> u64 {
    real.saturating_sub(sent_estimate)
}

fn crate_estimate_one(message: &Message) -> u64 {
    estimate_tokens_of_messages(std::slice::from_ref(message))
}

/// 轮内压缩的裁剪口径：中间工具结果只留开头这些字符。
const TRIM_TOOL_HEAD_CHARS: usize = 400;
/// ……和结尾这些字符。开头给命令/标题，结尾给报错与汇总。
const TRIM_TOOL_TAIL_CHARS: usize = 200;
/// 短于这个长度的工具结果不碰，免得把正常小输出截成噪声。
const TRIM_TOOL_MIN_CHARS: usize = TRIM_TOOL_HEAD_CHARS + TRIM_TOOL_TAIL_CHARS + 200;

/// 轮内压缩：长工具链里每一次模型调用都会把整段历史重发，工具结果又只增不减，
/// 一轮下来请求体能涨到十倍。这里只砍中间工具结果的正文：
///
/// - 不动用户消息（`UserContent::Text`）——那是任务本身和追问原文；
/// - 不动 `keep_recent_tokens` 尾段——最近一轮的工具结果要原样给模型；
/// - 不改条数、不换顺序、不碰 assistant 的工具调用参数，工具调用与结果的配对原样保留。
///
/// 返回 `None` 表示中间已经没有可砍的长工具结果，交给摘要压缩。
pub(crate) fn trim_tool_results(
    history: &[Message],
    keep_recent_tokens: u64,
) -> Option<Vec<Message>> {
    let first_kept = recent_start(history, keep_recent_tokens);
    let mut changed = false;
    let mut out = Vec::with_capacity(history.len());
    for (index, message) in history.iter().enumerate() {
        if index < first_kept {
            if let Some(trimmed) = trim_message(message) {
                changed = true;
                out.push(trimmed);
                continue;
            }
        }
        out.push(message.clone());
    }
    changed.then_some(out)
}

/// 尾段起点：从后往前累到 `keep_recent_tokens`，更早的消息才允许裁剪。
fn recent_start(history: &[Message], keep_recent_tokens: u64) -> usize {
    let mut tokens = 0u64;
    let mut start = history.len();
    while start > 0 {
        let next = estimate_tokens_of_messages(&history[start - 1..start]);
        if tokens.saturating_add(next) > keep_recent_tokens {
            break;
        }
        tokens = tokens.saturating_add(next);
        start -= 1;
    }
    start
}

fn trim_message(message: &Message) -> Option<Message> {
    let Message::User { content } = message else {
        return None;
    };
    let mut changed = false;
    let content: Vec<UserContent> = content
        .iter()
        .map(|item| match item {
            UserContent::ToolResult(result) => {
                let mut result = result.clone();
                for part in &mut result.content {
                    let ToolResultContent::Text(text) = part else {
                        continue;
                    };
                    if let Some(clipped) = clip_tool_text(&text.text) {
                        *text = clipped.into();
                        changed = true;
                    }
                }
                UserContent::ToolResult(result)
            }
            other => other.clone(),
        })
        .collect();
    changed.then_some(Message::User { content })
}

fn clip_tool_text(text: &str) -> Option<String> {
    let chars = text.chars().count();
    if chars <= TRIM_TOOL_MIN_CHARS {
        return None;
    }
    let head: String = text.chars().take(TRIM_TOOL_HEAD_CHARS).collect();
    let tail: String = text.chars().skip(chars - TRIM_TOOL_TAIL_CHARS).collect();
    let dropped = chars - TRIM_TOOL_HEAD_CHARS - TRIM_TOOL_TAIL_CHARS;
    Some(format!(
        "{head}\n…（轮内压缩：中间 {dropped} 字已省，原 {chars} 字；要全文就重新调用工具）…\n{tail}"
    ))
}

/// 本轮已收到的追问。跨步骤保留：rig 的 history 补丁只对当次调用生效，
/// 所以每次模型调用前都按插入位置把追问原文放回去，直到本轮结束。
#[derive(Clone, Default)]
pub(crate) struct Followups {
    inner: Arc<Mutex<FollowupsInner>>,
}

#[derive(Default)]
struct FollowupsInner {
    job_id: Option<String>,
    /// 计划回执按 job 收：聊天委托卡没有任务线，也要能收到「计划没落卡」。
    notice_job: Option<String>,
    injected: Vec<Injected>,
}

struct Injected {
    /// 插入时在原历史里的位置（之后的原历史条目排在它后面）。
    anchor: usize,
    message: Message,
}

impl Followups {
    /// `job_id` 是本轮接收追问的 job（任务线、对话线都接）；`None` 表示本轮不接收。
    /// `notice_job` 是计划回执的收件箱：任何被委托的 job 都要收，聊天委托也算。
    pub(crate) fn for_job(job_id: Option<String>, notice_job: Option<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FollowupsInner {
                job_id: job_id.filter(|id| !id.trim().is_empty()),
                notice_job: notice_job.filter(|id| !id.trim().is_empty()),
                injected: Vec::new(),
            })),
        }
    }

    pub(crate) fn job_id(&self) -> Option<String> {
        self.inner.lock().unwrap().job_id.clone()
    }

    fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().injected.is_empty()
    }

    fn tokens(&self) -> u64 {
        let inner = self.inner.lock().unwrap();
        let messages: Vec<Message> = inner
            .injected
            .iter()
            .map(|item| item.message.clone())
            .collect();
        estimate_tokens_of_messages(&messages)
    }

    /// 取走收件箱里的新追问，记下插入位置。
    fn absorb(&self, history: &[std::sync::Arc<Message>]) -> Vec<crate::agent::followup::Followup> {
        let mut inner = self.inner.lock().unwrap();
        let Some(job_id) = inner.job_id.clone() else {
            return Vec::new();
        };
        let fresh = crate::agent::followup::drain(&job_id);
        if fresh.is_empty() {
            return fresh;
        }
        let mut anchor = history.len();
        while anchor > 0 && has_tool_calls(&history[anchor - 1]) {
            anchor -= 1;
        }
        for item in &fresh {
            inner.injected.push(Injected {
                anchor,
                message: Message::user(crate::agent::followup::message_text(&item.text)),
            });
        }
        fresh
    }

    /// 取走 hub 退回的计划回执，按插入位置记下：工具已经返回成功，
    /// 模型只有在这里才知道计划没落卡。返回的原因用于发 Milestone。
    fn absorb_notices(&self, history: &[std::sync::Arc<Message>]) -> Vec<String> {
        let mut inner = self.inner.lock().unwrap();
        let Some(job_id) = inner.notice_job.clone() else {
            return Vec::new();
        };
        let fresh = crate::agent::plan_notice::drain(&job_id);
        if fresh.is_empty() {
            return fresh;
        }
        let mut anchor = history.len();
        while anchor > 0 && has_tool_calls(&history[anchor - 1]) {
            anchor -= 1;
        }
        for reason in &fresh {
            inner.injected.push(Injected {
                anchor,
                message: Message::user(crate::agent::plan_notice::message_text(reason)),
            });
        }
        fresh
    }

    /// 把追问原文插回本次请求的历史。`view` 是压缩视图（视图条数, 被替换的原历史条数）：
    /// 被压缩覆盖的追问统一排在压缩结果之后，其余按原位置；
    /// 永远不插在 assistant 工具调用和它的结果之间。
    fn splice(&self, base: Vec<Message>, view: Option<(usize, usize)>) -> Vec<Message> {
        let inner = self.inner.lock().unwrap();
        splice_messages(
            base,
            inner
                .injected
                .iter()
                .map(|item| (item.anchor, item.message.clone())),
            view,
        )
    }

    /// 取走让位信号：hub 已经把这轮快照成任务卡，本 job 要在这次边界收口。
    fn take_yield(&self) -> Option<String> {
        let job_id = self.job_id()?;
        crate::agent::followup::take_yield(&job_id)
    }

    /// 本轮要整体重来（上下文溢出、未知工具重试）时，把已插入的追问交给新一轮的起始历史。
    pub(crate) fn take_messages(&self) -> Vec<Message> {
        let mut inner = self.inner.lock().unwrap();
        std::mem::take(&mut inner.injected)
            .into_iter()
            .map(|item| item.message)
            .collect()
    }
}

fn splice_messages(
    base: Vec<Message>,
    injected: impl Iterator<Item = (usize, Message)>,
    view: Option<(usize, usize)>,
) -> Vec<Message> {
    let mut items: Vec<(usize, Message)> = injected
        .map(|(anchor, message)| {
            let at = match view {
                Some((view_len, source_len)) if anchor <= source_len => view_len,
                Some((view_len, source_len)) => view_len + (anchor - source_len),
                None => anchor,
            };
            (at, message)
        })
        .collect();
    items.sort_by_key(|(at, _)| *at);
    let mut out = base;
    let mut shift = 0usize;
    for (at, message) in items {
        let mut pos = (at + shift).min(out.len());
        while pos > 0 && has_tool_calls(&out[pos - 1]) {
            pos -= 1;
        }
        out.insert(pos, message);
        shift += 1;
    }
    out
}

fn has_tool_calls(message: &Message) -> bool {
    matches!(message, Message::Assistant(turn) if turn.tool_calls().next().is_some())
}

pub(crate) async fn summarize_or_cancel(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    system: &str,
    user: &str,
) -> Result<String, String> {
    let messages = serde_json::json!([
        {"role": "system", "content": system},
        {"role": "user", "content": user},
    ]);
    let result = tokio::select! {
        _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
            return Err(STOPPED.into());
        }
        result = chat_completion(config, messages) => result,
    };
    let text = result.map_err(model_error_text)?;
    if text.trim().is_empty() {
        return Err("摘要为空".into());
    }
    Ok(text)
}

fn model_error_text(error: ModelError) -> String {
    match error {
        ModelError::InvalidConfiguration(text) => text,
        ModelError::GatewayTimedOut { phase, .. } => format!("网关超时：{phase}"),
        ModelError::HttpStatus(status) => format!("网关 HTTP {status}"),
        ModelError::InvalidResponse => "网关响应无效".into(),
        ModelError::ResponseTooLarge => "网关响应过大".into(),
    }
}

async fn compact_messages(
    config: &ChatConfig,
    cancel: &mut watch::Receiver<bool>,
    settings: MemorySettings,
    history: Vec<Message>,
) -> Result<Vec<Message>, String> {
    let Some((mut conversation, preparation)) = plan_message_compact(settings, &history) else {
        return Err("没有可压缩的历史".into());
    };
    let prompts = summary_prompts(&preparation)?;
    let summary =
        summarize_or_cancel(config, cancel, &prompts.history.0, &prompts.history.1).await?;
    let prefix = match &prompts.turn_prefix {
        Some((system, user)) => Some(summarize_or_cancel(config, cancel, system, user).await?),
        None => None,
    };
    apply_message_compact(&mut conversation, &preparation, summary, prefix)
        .ok_or_else(|| "摘要为空或应用失败".into())
}

