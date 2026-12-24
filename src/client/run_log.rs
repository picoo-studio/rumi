//! run log responsibility extracted from the event loop.

use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct RunLog {
    pub(super) draft: String,
}

impl RunLog {
    pub(super) fn set_draft(&mut self, text: &str) {
        self.draft = draft_clip(text);
    }
}

pub(super) fn draft_clip(text: &str) -> String {
    let raw = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .next_back()
        .unwrap_or("");
    let count = raw.chars().count();
    if count <= 72 {
        return raw.to_string();
    }
    let mut out = String::from("…");
    out.extend(raw.chars().skip(count - 71));
    out
}

pub(super) fn write_log(side: bool, log: &Arc<Mutex<RunLog>>) -> Option<Arc<Mutex<RunLog>>> {
    if side {
        None
    } else {
        Some(log.clone())
    }
}
