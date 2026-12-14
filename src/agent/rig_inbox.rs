use std::sync::{Arc, Mutex};

use rig_agent::agent::{
    AgentHook, CompletionCallAction, CompletionCallEvent, HookContext, RequestPatch,
};
use rig_core::completion::Message;
use tokio::sync::mpsc;

use super::{followup, inbox, llm::Ev, rig_hook::HandoffBatch};

pub(super) struct RigInbox {
    job_id: Option<String>,
    injected: Mutex<Vec<(usize, Arc<Message>)>>,
}

impl RigInbox {
    pub(super) fn for_job(job_id: Option<String>) -> Self {
        Self {
            job_id: job_id.filter(|id| !id.trim().is_empty()),
            injected: Mutex::default(),
        }
    }

    pub(super) fn take_messages(&self) -> Vec<Message> {
        std::mem::take(&mut *self.injected.lock().unwrap())
            .into_iter()
            .map(|(_, message)| Arc::unwrap_or_clone(message))
            .collect()
    }

    fn remember(&self, anchor: usize, messages: impl Iterator<Item = Message>) {
        self.injected
            .lock()
            .unwrap()
            .extend(messages.map(|message| (anchor, Arc::new(message))));
    }

    fn patched_history(&self, history: &[Arc<Message>]) -> Option<Vec<Arc<Message>>> {
        let injected = self.injected.lock().unwrap();
        if injected.is_empty() {
            return None;
        }
        // The patch is per request; reinsert earlier inputs at their original positions.
        let mut out = history.to_vec();
        let mut items: Vec<_> = injected.iter().collect();
        items.sort_by_key(|(anchor, _)| *anchor);
        for (shift, (anchor, message)) in items.into_iter().enumerate() {
            let mut pos = (anchor + shift).min(out.len());
            while pos > 0 && has_tool_calls(&out[pos - 1]) {
                pos -= 1;
            }
            out.insert(pos, Arc::clone(message));
        }
        Some(out)
    }
}

pub(super) struct InboxHook {
    inbox: Arc<RigInbox>,
    tx: mpsc::Sender<Ev>,
    handoff: Option<Arc<Mutex<HandoffBatch>>>,
}

impl InboxHook {
    pub(super) fn new(
        inbox: Arc<RigInbox>,
        tx: mpsc::Sender<Ev>,
        handoff: Option<Arc<Mutex<HandoffBatch>>>,
    ) -> Self {
        Self { inbox, tx, handoff }
    }

    async fn at_model_boundary(&self, history: &[Arc<Message>]) -> CompletionCallAction {
        let Some(job_id) = &self.inbox.job_id else {
            return CompletionCallAction::Continue;
        };
        if let Some(card_id) = followup::take_yield(job_id) {
            let _ = self
                .tx
                .send(Ev::Milestone(format!(
                    "让位：上一件事已转任务 {card_id}，这一轮在工具边界收口"
                )))
                .await;
            return CompletionCallAction::Stop(format!("{}{card_id}", followup::YIELD_STOP_PREFIX));
        }
        let mut anchor = history.len();
        while anchor > 0 && has_tool_calls(&history[anchor - 1]) {
            anchor -= 1;
        }
        let fresh = followup::drain(job_id);
        if !fresh.is_empty() {
            if let Some(handoff) = &self.handoff {
                handoff.lock().unwrap().require_reply();
            }
            self.inbox.remember(
                anchor,
                fresh
                    .iter()
                    .map(|item| Message::user(followup::message_text(&item.text))),
            );
        }
        for item in fresh {
            let _ = self
                .tx
                .send(Ev::ToolEvent {
                    action: followup::INJECTED_ACTION.into(),
                    target: item.id,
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
        let notices = inbox::take_plan_rejections(job_id);
        if !notices.is_empty() {
            self.inbox.remember(
                anchor,
                notices
                    .iter()
                    .map(|reason| Message::user(crate::prompts::task::plan_rejection(reason))),
            );
        }
        for reason in notices {
            let _ = self
                .tx
                .send(Ev::Milestone(format!(
                    "计划回执已插入：{}",
                    crate::clip_head(reason.trim(), 60)
                )))
                .await;
        }
        match self.inbox.patched_history(history) {
            Some(history) => CompletionCallAction::Patch(RequestPatch::new().history(history)),
            None => CompletionCallAction::Continue,
        }
    }
}

impl AgentHook for InboxHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        self.at_model_boundary(event.history).await
    }
}

fn has_tool_calls(message: &Message) -> bool {
    matches!(message, Message::Assistant(turn) if turn.tool_calls().next().is_some())
}

#[cfg(test)]
mod tests {
    use rig_core::message::{AssistantContent, AssistantMessage, ToolCall, ToolFunction, ToolName};

    use super::*;
    use crate::agent::inbox::TurnInboxGuard;

    #[tokio::test]
    async fn reinserts_inbox_messages_without_changing_tool_history() {
        let job = "rig-inbox-reinsert";
        let _guard = TurnInboxGuard(Some(job));
        let inbox = Arc::new(RigInbox::for_job(Some(job.into())));
        let (tx, mut rx) = mpsc::channel(8);
        let hook = InboxHook::new(Arc::clone(&inbox), tx, None);
        let call = ToolCall::from_wire(
            "call-1",
            ToolFunction::new(ToolName::new("test_tool").unwrap(), serde_json::json!({})),
        );
        let result = Arc::new(Message::tool_result(
            call.id.clone(),
            call.function.name.clone(),
            "long tool result ".repeat(4096),
        ));
        let mut history = vec![
            Arc::new(Message::user("start")),
            Arc::new(Message::Assistant(AssistantMessage::new(vec![
                AssistantContent::ToolCall(call),
            ]))),
        ];
        assert!(matches!(
            hook.at_model_boundary(&history).await,
            CompletionCallAction::Continue
        ));
        let question = "more details ".repeat(4096);
        followup::push(job, "question-1", &question);
        inbox::push_plan_rejection(job, "plan rejected");
        let CompletionCallAction::Patch(first) = hook.at_model_boundary(&history).await else {
            panic!("expected the new inputs to be inserted");
        };
        let first = first.history.unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            Ev::ToolEvent { action, target, .. }
                if action == followup::INJECTED_ACTION && target == "question-1"
        ));

        history.push(Arc::clone(&result));
        let CompletionCallAction::Patch(patch) = hook.at_model_boundary(&history).await else {
            panic!("expected the earlier inputs to be reinserted");
        };
        let patched = patch.history.unwrap();
        let inputs = vec![
            Message::user(followup::message_text(&question)),
            Message::user(crate::prompts::task::plan_rejection("plan rejected")),
        ];
        assert_eq!(patched.len(), 5);
        assert_eq!([&*patched[1], &*patched[2]], [&inputs[0], &inputs[1]]);
        assert!(Arc::ptr_eq(&first[1], &patched[1]));
        assert!(Arc::ptr_eq(&first[2], &patched[2]));
        assert_eq!(patched[3..], history[1..]);
        assert_eq!(inbox.take_messages(), inputs);
        assert!(matches!(
            hook.at_model_boundary(&history).await,
            CompletionCallAction::Continue
        ));
    }

    #[tokio::test]
    async fn yield_stops_before_injecting_queued_inputs() {
        let job = "rig-inbox-yield";
        let _guard = TurnInboxGuard(Some(job));
        let inbox = Arc::new(RigInbox::for_job(Some(job.into())));
        let (tx, _rx) = mpsc::channel(4);
        let hook = InboxHook::new(Arc::clone(&inbox), tx, None);
        followup::push(job, "question-1", "more details");
        inbox::push_plan_rejection(job, "plan rejected");
        followup::request_yield(job, "card");
        assert!(matches!(
            hook.at_model_boundary(&[]).await,
            CompletionCallAction::Stop(reason)
                if reason == format!("{}card", followup::YIELD_STOP_PREFIX)
        ));
        assert!(inbox.take_messages().is_empty());
        assert_eq!(followup::drain(job).len(), 1);
        assert_eq!(inbox::take_plan_rejections(job), ["plan rejected"]);
    }
}
