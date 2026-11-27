//! run log responsibility extracted from the event loop.

use crate::agent::llm;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct RunLog {
    pub(super) lines: VecDeque<String>,
    pub(super) draft: String,
}

impl RunLog {
    pub(super) fn push(&mut self, line: &str) {
        let line = llm::one_line(line);
        if !worth_log(&line) {
            return;
        }
        if self.lines.back().map(String::as_str) == Some(line.as_str()) {
            return;
        }
        self.lines.push_back(line);
        while self.lines.len() > 12 {
            self.lines.pop_front();
        }
    }

    pub(super) fn set_draft(&mut self, text: &str) {
        self.draft = draft_clip(text);
    }

    pub(super) fn snapshot(&self) -> String {
        let mut s = String::new();
        for line in &self.lines {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(line);
        }
        if !self.draft.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str("草稿：");
            s.push_str(&self.draft);
        }
        s
    }
}

pub(super) fn worth_log(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty()
        || t == "仍在进行"
        || t == "正在思考中"
        || t == "正在思考中"
        || (t.starts_with("思考中(") && t.ends_with(')'))
        || t == "正在接通中"
        || t == "正在发送中"
        || t == "正在接收中"
    {
        return false;
    }
    // 转圈上的短状态，用户看得到，不算日志。
    if t.starts_with("正在") && t.ends_with('中') && !t.contains(' ') && t.chars().count() <= 12
    {
        return false;
    }
    true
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

pub(super) fn run_seen(side: bool, log: &Mutex<RunLog>) -> String {
    if !side {
        return String::new();
    }
    log.lock().unwrap().snapshot()
}

pub(super) fn write_log(side: bool, log: &Arc<Mutex<RunLog>>) -> Option<Arc<Mutex<RunLog>>> {
    if side {
        None
    } else {
        Some(log.clone())
    }
}
