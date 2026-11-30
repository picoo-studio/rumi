//! Mid-run compaction: trigger rig-memory compaction between model calls.
//!
//! RequestPatch.history only applies to the current completion, so a compacted
//! view is reused on later calls and merged with messages added since.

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
    ) -> Self {
        Self {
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
        let plan = {
            let mut state = self.state.lock().unwrap();
            let plan = state.plan(event, self.settings);
            match &plan {
                MidPlan::Continue => {
                    state.pending_sent_len = event.history.len();
                }
                MidPlan::Reuse(history) | MidPlan::Compact { history, .. } => {
                    state.pending_sent_len = history.len();
                }
            }
            plan
        };

        match plan {
            MidPlan::Continue => CompletionCallAction::Continue,
            MidPlan::Reuse(history) => {
                CompletionCallAction::Patch(RequestPatch::new().history(history))
            }
            MidPlan::Compact {
                history,
                tokens,
                source_len,
            } => self.compact_and_patch(history, tokens, source_len).await,
        }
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
    async fn compact_and_patch(
        &self,
        history: Vec<Message>,
        tokens: u64,
        source_len: usize,
    ) -> CompletionCallAction {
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
                state.pending_sent_len = compacted.len();
                state.last_real_input_tokens = None;
                state.view = Some(CompactedView {
                    history: compacted.clone(),
                    source_len,
                });
                CompletionCallAction::Patch(RequestPatch::new().history(compacted))
            }
            Err(error) if error == STOPPED => CompletionCallAction::Stop(STOPPED.into()),
            Err(_) => {
                if self.state.lock().unwrap().view.is_some() {
                    CompletionCallAction::Patch(RequestPatch::new().history(history))
                } else {
                    CompletionCallAction::Continue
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
    fn plan(&self, event: CompletionCallEvent<'_>, settings: MemorySettings) -> MidPlan {
        let effective = self.effective_history(event.history);
        let must_patch = self.view.is_some();
        if event.turn <= 1 {
            return if must_patch {
                MidPlan::Reuse(effective)
            } else {
                MidPlan::Continue
            };
        }
        let tokens = self.context_tokens(&effective, event.prompt);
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
