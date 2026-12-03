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
    last_real_input_tokens: Option<u64>,
    last_real_sent_len: usize,
    pending_sent_len: usize,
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
                last_real_input_tokens: None,
                last_real_sent_len: 0,
                pending_sent_len: 0,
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
                    self.state.lock().unwrap().pending_sent_len = base.len();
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
        self.state.lock().unwrap().pending_sent_len = history.len();
        CompletionCallAction::Patch(RequestPatch::new().history(history))
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        self.capture_plan(&event);
        if !matches!(event.kind, EffectKind::Completion { .. }) {
            return OutcomeAction::Proceed;
        }
        if let Some(response) = event.completion() {
            if let Some(input_tokens) = response.usage.input_tokens {
                let mut state = self.state.lock().unwrap();
                state.last_real_input_tokens = Some(input_tokens);
                state.last_real_sent_len = state.pending_sent_len;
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
                state.last_real_input_tokens = None;
                state.view = Some(CompactedView {
                    history: compacted.clone(),
                    source_len,
                });
                Ok(compacted)
            }
            Err(error) if error == STOPPED => Err(CompletionCallAction::Stop(STOPPED.into())),
            Err(_) => {
                if self.state.lock().unwrap().view.is_some() || !self.followups.is_empty() {
                    Ok(history)
                } else {
                    self.state.lock().unwrap().pending_sent_len = history.len();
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
            state.last_real_input_tokens = None;
            state.view = Some(CompactedView {
                history: history.to_vec(),
                source_len,
            });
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
        let should = settings
            .compaction()
            .should_compact(tokens, settings.context_window_tokens);
        if should {
            // 先做便宜的轮内压缩；砍不动才付摘要那一次网关调用。
            if let Some(history) = trim_tool_results(&effective, settings.keep_recent_tokens) {
                return MidPlan::Trim {
                    history,
                    tokens,
                    source_len: event.history.len(),
                };
            }
            MidPlan::Compact {
                history: effective,
                tokens,
                source_len: event.history.len(),
            }
        } else if must_patch {
            MidPlan::Reuse(effective)
        } else {
            MidPlan::Continue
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

    fn context_tokens(&self, effective: &[Message], prompt: &Message) -> u64 {
        let estimated =
            estimate_tokens_of_messages(effective).saturating_add(crate_estimate_one(prompt));
        let Some(real) = self.last_real_input_tokens else {
            return estimated;
        };
        if effective.len() < self.last_real_sent_len {
            return estimated;
        }
        let skip = self.last_real_sent_len.saturating_add(1);
        let suffix = if skip <= effective.len() {
            estimate_tokens_of_messages(&effective[skip..])
        } else {
            0
        };
        real.saturating_add(suffix)
            .saturating_add(crate_estimate_one(prompt))
    }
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

#[cfg(test)]
mod followup_tests {
    use super::*;

    fn texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|message| message.rag_text().unwrap_or_default())
            .collect()
    }

    /// 让位信号只在模型调用边界被消费：边界之前写入锁已经在，边界一来就收口。
    #[test]
    fn yield_signal_is_consumed_at_the_model_call_boundary() {
        let followups = Followups::for_job(Some("fiction-yield-job".into()), None);
        crate::agent::followup::push("fiction-yield-job", "yield:fiction-card-9", "");
        assert_eq!(
            crate::agent::followup::write_lock("fiction-yield-job").as_deref(),
            Some("fiction-card-9"),
            "让位一到，这一轮就该是只读"
        );
        assert_eq!(followups.take_yield().as_deref(), Some("fiction-card-9"));
        assert!(followups.take_yield().is_none(), "收口只发生一次");
        assert!(
            crate::agent::followup::drain("fiction-yield-job").is_empty(),
            "让位不该混进模型上下文当追问"
        );
        crate::agent::followup::clear("fiction-yield-job");
    }

    #[test]
    fn followup_stays_verbatim_after_compacted_view() {
        let compacted = vec![
            Message::user("摘要：之前做了三步"),
            Message::assistant("继续第四步"),
        ];
        let out = splice_messages(
            compacted,
            std::iter::once((3, Message::user("追问：改成只看甲"))),
            Some((2, 5)),
        );
        let out = texts(&out);
        assert_eq!(out.len(), 3);
        assert!(out[2].contains("改成只看甲"));
    }

    #[test]
    fn followup_keeps_original_position_without_view() {
        let base = vec![
            Message::user("任务卡"),
            Message::assistant("第一步"),
            Message::user("中间结果"),
        ];
        let out = splice_messages(base, std::iter::once((2, Message::user("追问"))), None);
        assert_eq!(texts(&out)[2], "追问");
    }
}

#[cfg(test)]
mod long_task_tests {
    use super::*;
    use rumi_core::protocol::TodoStatus;
    use std::time::Duration;

    fn step(id: &str, title: &str) -> Todo {
        Todo {
            id: id.into(),
            title: title.into(),
            status: TodoStatus::Pending,
            ..Default::default()
        }
    }

    fn plan(title: &str) -> PlanUpdate {
        PlanUpdate {
            items: vec![step("s1", title)],
            meta: None,
            meta_only: false,
        }
    }

    #[test]
    fn short_conversation_is_not_promoted() {
        let mut gate = PromoteGate::new();
        let plan = plan("整理星砂档案");
        assert!(promote_step(true, Duration::from_secs(179), Some(&plan), &mut gate).is_none());
    }

    #[test]
    fn threshold_boundary_promotes_once_then_keeps_injecting() {
        let mut gate = PromoteGate::new();
        let plan = plan("整理星砂档案");
        let first = promote_step(true, Duration::from_secs(180), Some(&plan), &mut gate);
        assert_eq!(
            first.map(|(_, decision)| decision),
            Some(PromoteDecision::Promote)
        );
        let second = promote_step(true, Duration::from_secs(200), Some(&plan), &mut gate);
        assert!(second.is_some(), "注入要在后续边界继续重放");
        assert_eq!(
            second.map(|(_, decision)| decision),
            Some(PromoteDecision::Keep),
            "同一份计划不该每个边界都转发"
        );
    }

    #[test]
    fn changed_plan_refreshes_progress() {
        let mut gate = PromoteGate::new();
        let first = plan("第一步");
        promote_step(true, Duration::from_secs(181), Some(&first), &mut gate);
        let next = plan("第二步");
        let decision = promote_step(true, Duration::from_secs(182), Some(&next), &mut gate);
        assert_eq!(decision.map(|(_, d)| d), Some(PromoteDecision::Refresh));
    }

    #[test]
    fn failed_send_is_retried_on_next_boundary() {
        let mut gate = PromoteGate::new();
        let plan = plan("整理星砂档案");
        promote_step(true, Duration::from_secs(180), Some(&plan), &mut gate);
        gate.undo();
        let retry = promote_step(true, Duration::from_secs(181), Some(&plan), &mut gate);
        assert_eq!(retry.map(|(_, d)| d), Some(PromoteDecision::Promote));
    }

    #[test]
    fn missing_or_empty_plan_is_skipped() {
        let mut gate = PromoteGate::new();
        assert!(promote_step(true, Duration::from_secs(600), None, &mut gate).is_none());
        let empty = PlanUpdate::default();
        assert!(promote_step(true, Duration::from_secs(600), Some(&empty), &mut gate).is_none());
    }

    #[test]
    fn foreground_and_task_runs_are_not_promoted() {
        let mut gate = PromoteGate::new();
        let plan = plan("整理星砂档案");
        assert!(promote_step(false, Duration::from_secs(600), Some(&plan), &mut gate).is_none());
    }

    #[test]
    fn injected_message_carries_plan_steps() {
        let text = long_task_message(&plan("整理星砂档案"));
        assert!(text.contains("3 分钟"));
        assert!(text.contains("整理星砂档案"));
        assert!(text.contains("s1"));
    }
}

#[cfg(test)]
mod trim_tests {
    use super::*;
    use rig_core::completion::{AssistantContent, AssistantMessage};
    use rig_core::message::{CallId, ToolName};

    fn settings() -> MemorySettings {
        MemorySettings {
            context_window_tokens: 128_000,
            reserve_tokens: 32_000,
            keep_recent_tokens: 20_000,
        }
    }

    /// 一对「工具调用 + 工具结果」，结果正文 `chars` 字。
    fn tool_turn(index: usize, chars: usize) -> Vec<Message> {
        let name = ToolName::new("shell").expect("valid tool name");
        let call = Message::Assistant(AssistantMessage::new(vec![AssistantContent::tool_call(
            format!("call{index}"),
            name.clone(),
            serde_json::json!({"command": "cargo test"}),
        )]));
        let mut result = String::new();
        while result.chars().count() < chars {
            result.push_str("工具输出一行内容 ");
        }
        let out = Message::tool_result(CallId::from_wire(format!("call{index}")), name, result);
        vec![call, out]
    }

    fn chain(turns: usize, chars: usize) -> Vec<Message> {
        let mut history = vec![Message::user("开始干活，把结果都记下来")];
        for index in 0..turns {
            history.extend(tool_turn(index, chars));
        }
        history
    }

    fn texts(message: &Message) -> Vec<String> {
        message
            .results()
            .flat_map(|result| result.content.iter())
            .map(|part| match part {
                ToolResultContent::Text(text) => text.text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn plan_for(history: &[Message], real_tokens: u64) -> MidPlan {
        let state = MidCompactState {
            last_real_input_tokens: Some(real_tokens),
            last_real_sent_len: history.len().saturating_sub(2),
            pending_sent_len: 0,
            view: None,
            started: Instant::now(),
            plan: None,
            gate: PromoteGate::new(),
        };
        let arcs: Vec<Arc<Message>> = history.iter().cloned().map(Arc::new).collect();
        let prompt = Message::user("继续");
        let event = CompletionCallEvent {
            prompt: &prompt,
            history: &arcs,
            turn: 9,
        };
        state.plan(event, settings(), 0)
    }

    /// 触发一例：长工具链越过预算，轮内压缩先于摘要压缩出面。
    #[test]
    fn long_tool_chain_triggers_mid_run_trim() {
        let history = chain(40, 3_000);
        let before = estimate_tokens_of_messages(&history);
        let MidPlan::Trim {
            history: trimmed,
            tokens,
            source_len,
        } = plan_for(&history, 140_000)
        else {
            panic!("越过预算应走轮内压缩");
        };
        assert_eq!(source_len, history.len(), "视图要覆盖整段原历史");
        assert!(tokens > 96_000, "tokens={tokens}");
        assert_eq!(trimmed.len(), history.len(), "条数与顺序不变，只换正文");
        let after = estimate_tokens_of_messages(&trimmed);
        assert!(after < before / 2, "before={before} after={after}");
    }

    /// 不触发一例：没越过预算就一个字都不动。
    #[test]
    fn short_chain_stays_untouched() {
        let history = chain(2, 3_000);
        assert!(matches!(plan_for(&history, 9_000), MidPlan::Continue));
        assert!(
            trim_tool_results(&history, 20_000).is_none(),
            "尾段预算内不该有可砍的内容"
        );
    }

    /// 压缩后请求体字节数确实下降，且结构与用户消息原样。
    #[test]
    fn trim_shrinks_request_body_and_keeps_user_text() {
        let history = chain(40, 3_000);
        let trimmed = trim_tool_results(&history, 20_000).expect("有可砍的工具结果");
        let before = serde_json::to_string(&history).expect("serialize").len();
        let after = serde_json::to_string(&trimmed).expect("serialize").len();
        assert!(after < before / 2, "before={before} after={after}");
        assert_eq!(
            history[0].rag_text().unwrap_or_default(),
            trimmed[0].rag_text().unwrap_or_default(),
            "用户消息不动"
        );
        for (index, (old, new)) in history.iter().zip(trimmed.iter()).enumerate() {
            assert_eq!(
                std::mem::discriminant(old),
                std::mem::discriminant(new),
                "第 {index} 条消息类型变了"
            );
            assert_eq!(
                texts(old).len(),
                texts(new).len(),
                "第 {index} 条消息的工具结果条目数变了"
            );
        }
        let clipped = texts(&trimmed[2]).concat();
        assert!(clipped.contains("轮内压缩"), "{clipped}");
        assert!(
            clipped.chars().count() < 1_000,
            "{}",
            clipped.chars().count()
        );
    }

    /// 最近一轮原样：尾段预算内的工具结果不被裁。
    #[test]
    fn recent_turn_is_kept_verbatim() {
        let history = chain(40, 3_000);
        let trimmed = trim_tool_results(&history, 20_000).expect("有可砍的工具结果");
        let tail_start = recent_start(&history, 20_000);
        assert!(tail_start > 0 && tail_start < history.len());
        for index in tail_start..history.len() {
            assert_eq!(
                serde_json::to_string(&history[index]).unwrap(),
                serde_json::to_string(&trimmed[index]).unwrap(),
                "第 {index} 条在尾段预算内，不该动"
            );
        }
        assert_ne!(
            serde_json::to_string(&history[2]).unwrap(),
            serde_json::to_string(&trimmed[2]).unwrap(),
            "尾段之前的工具结果要被裁"
        );
    }

    /// 中间已经没有长工具结果时，返回 None，让摘要压缩接手。
    #[test]
    fn nothing_left_to_trim_falls_back_to_summary() {
        let history = chain(40, 600);
        assert!(trim_tool_results(&history, 20_000).is_none());
        assert!(matches!(
            plan_for(&history, 140_000),
            MidPlan::Compact { .. }
        ));
    }
}
