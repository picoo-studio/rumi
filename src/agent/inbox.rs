//! Per-turn follow-up and plan feedback delivery.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

pub(super) struct Inbox<T>(LazyLock<Mutex<HashMap<String, Vec<T>>>>);

impl<T> Inbox<T> {
    pub(super) const fn new() -> Self {
        Self(LazyLock::new(|| Mutex::new(HashMap::new())))
    }

    pub(super) fn push(
        &self,
        job_id: &str,
        is_duplicate: impl FnMut(&T) -> bool,
        item: impl FnOnce() -> T,
    ) {
        let mut inbox = self.0.lock().unwrap();
        let items = inbox.entry(job_id.to_owned()).or_default();
        if !items.iter().any(is_duplicate) {
            items.push(item());
        }
    }

    pub(super) fn drain(&self, job_id: &str) -> Vec<T> {
        self.0.lock().unwrap().remove(job_id).unwrap_or_default()
    }

    pub(super) fn clear(&self, job_id: &str) {
        self.0.lock().unwrap().remove(job_id);
    }
}

static PLAN_REJECTIONS: Inbox<String> = Inbox::new();

pub(crate) fn push_plan_rejection(job_id: &str, reason: &str) {
    let (job_id, reason) = (job_id.trim(), reason.trim());
    if !job_id.is_empty() && !reason.is_empty() {
        PLAN_REJECTIONS.push(job_id, |item| item == reason, || reason.to_string());
    }
}

pub(super) fn take_plan_rejections(job_id: &str) -> Vec<String> {
    PLAN_REJECTIONS.drain(job_id)
}

pub(super) struct TurnInboxGuard<'a>(pub(super) Option<&'a str>);

impl Drop for TurnInboxGuard<'_> {
    fn drop(&mut self) {
        if let Some(job_id) = self.0.filter(|id| !id.trim().is_empty()) {
            super::followup::clear(job_id);
            PLAN_REJECTIONS.clear(job_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::followup;

    #[test]
    fn turn_inbox_deduplicates_each_channel_and_clears_only_its_job() {
        let job = "turn-inbox-guard";
        let other = "turn-inbox-other-job";
        let guard = TurnInboxGuard(Some(job));
        followup::push(job, "first", "same text");
        followup::push(job, "first", "ignored retry");
        followup::push(job, "second", "same text");
        push_plan_rejection(job, " rejected ");
        push_plan_rejection(job, "rejected");
        push_plan_rejection(other, "rejected");

        let messages = followup::drain(job);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text, "same text");
        assert_eq!(messages[1].id, "second");
        assert_eq!(take_plan_rejections(job), ["rejected"]);

        followup::push(job, "late", "late message");
        followup::push(job, "yield:next-card", "");
        push_plan_rejection(job, "late notice");
        assert_eq!(followup::write_lock(job).as_deref(), Some("next-card"));
        drop(guard);
        assert!(followup::drain(job).is_empty());
        assert!(followup::write_lock(job).is_none());
        assert!(take_plan_rejections(job).is_empty());
        assert_eq!(take_plan_rejections(other), ["rejected"]);
    }
}
