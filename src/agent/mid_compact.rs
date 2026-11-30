//! Mid-run compaction: trigger rig-memory compaction between model calls.
//!
//! RequestPatch.history only applies to the current completion, so a compacted
//! view is reused on later calls and merged with messages added since.
//!
//! 追问也在这里插入（同一个 hook 独占 history 补丁，避免两个 hook 互相覆盖）：
//! 顺序固定为“先按需压缩原历史，再把追问原文插回去”。压缩只看原历史，
//! 追问永远以原文保留在压缩结果之后，不会被摘要吞掉。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, OutcomeAction, OutcomeEvent,
    RequestPatch,
};
use rig_core::completion::Message;
use rig_core::effect::EffectKind;
use tokio::sync::{mpsc, watch};

use crate::agent::archive::Rec;
use crate::agent::llm::Ev;
use crate::agent::local_model::{chat_completion, ChatConfig, ModelError};
use crate::agent::rig_memory::{
    apply_message_compact, estimate_tokens_of_messages, plan_message_compact, summary_prompts,
    MemorySettings,
};
use crate::agent::turn_stats::TurnStats;
use rumi_core::protocol::STOPPED;

pub(crate) struct MidCompactHook {
    followups: Followups,
    config: ChatConfig,
    settings: MemorySettings,
    cancel: watch::Receiver<bool>,
    tx: mpsc::Sender<Ev>,
    rec: Option<Arc<Rec>>,
    stats: TurnStats,
    state: Mutex<MidCompactState>,
}

struct MidCompactState {
    last_real_input_tokens: Option<u64>,
    last_real_sent_len: usize,
    pending_sent_len: usize,
    view: Option<CompactedView>,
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
}

impl MidCompactHook {
    pub(crate) fn new(
        config: ChatConfig,
        settings: MemorySettings,
        cancel: watch::Receiver<bool>,
        tx: mpsc::Sender<Ev>,
        rec: Option<Arc<Rec>>,
        stats: TurnStats,
        followups: Followups,
    ) -> Self {
        Self {
            followups,
            config,
            settings,
            cancel,
            tx,
            rec,
            stats,
            state: Mutex::new(MidCompactState {
                last_real_input_tokens: None,
                last_real_sent_len: 0,
                pending_sent_len: 0,
                view: None,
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
                if self.followups.is_empty() {
                    self.state.lock().unwrap().pending_sent_len = base.len();
                    return CompletionCallAction::Continue;
                }
                (Some(base), None)
            }
            MidPlan::Reuse(history) => {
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
        let history = self.followups.splice(history, view);
        self.state.lock().unwrap().pending_sent_len = history.len();
        CompletionCallAction::Patch(RequestPatch::new().history(history))
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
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
                self.stats.record_compact(elapsed_ms);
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

impl MidCompactState {
    /// 当前压缩视图覆盖的原历史范围：(视图条数, 被替换的原历史条数)。
    fn view_bounds(&self) -> Option<(usize, usize)> {
        self.view
            .as_ref()
            .map(|view| (view.history.len(), view.source_len))
    }

    fn plan(&self, event: CompletionCallEvent<'_>, settings: MemorySettings, extra: u64) -> MidPlan {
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

/// 本轮已收到的追问。跨步骤保留：rig 的 history 补丁只对当次调用生效，
/// 所以每次模型调用前都按插入位置把追问原文放回去，直到本轮结束。
#[derive(Clone, Default)]
pub(crate) struct Followups {
    inner: Arc<Mutex<FollowupsInner>>,
}

#[derive(Default)]
struct FollowupsInner {
    job_id: Option<String>,
    injected: Vec<Injected>,
}

struct Injected {
    /// 插入时在原历史里的位置（之后的原历史条目排在它后面）。
    anchor: usize,
    message: Message,
}

impl Followups {
    /// 只有任务线的 job 会收追问；`None` 表示本轮不接收。
    pub(crate) fn for_job(job_id: Option<String>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FollowupsInner {
                job_id: job_id.filter(|id| !id.trim().is_empty()),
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
    fn absorb(
        &self,
        history: &[std::sync::Arc<Message>],
    ) -> Vec<crate::agent::followup::Followup> {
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

    #[test]
    fn followup_stays_verbatim_after_compacted_view() {
        let compacted = vec![Message::user("摘要：之前做了三步"), Message::assistant("继续第四步")];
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
