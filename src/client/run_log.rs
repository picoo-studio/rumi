//! run log responsibility extracted from the event loop.

use crate::agent::copilot;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct RunLog {
    pub(super) lines: VecDeque<String>,
    pub(super) draft: String,
}

impl RunLog {
    pub(super) fn push(&mut self, line: &str) {
        let line = copilot::one_line(line);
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

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::client::execution::{bot_prompt, pin_prior};
    use crate::client::tui::tests::*;

    #[test]
    fn second_ask_reads_run_log_after_transcript() {
        let prompt = "最近:\nada: 在吗\n当前消息（来自 ada）:\n卡在哪了\n".to_string();
        let out = pin_prior(
            prompt,
            "正在读文件中",
            false,
            "正在读文件中 src/client/tui/mod.rs\n草稿：卡在首句",
        );
        let log_at = out.find("运行日志").expect(&out);
        let recent_at = out.find("最近:").expect(&out);
        let ask_at = out.find("当前消息").expect(&out);
        assert!(recent_at < log_at && log_at < ask_at, "{out}");
        assert!(out.contains("src/client/tui/mod.rs"), "{out}");
        assert!(!out.contains("回复里用一句话带上这个进度"), "{out}");
        let bare = pin_prior("正文".into(), "刚开始", false, "");
        assert!(bare.contains("进度：刚开始"), "{bare}");
        assert!(!bare.contains("运行日志"), "{bare}");
        let prompt = bot_prompt(
            crate::agent::prompt::DEFAULT_AGENT,
            &job("好了没"),
            "好了没",
        )
        .unwrap();
        let pinned = pin_prior(prompt, "正在查证", false, "");
        let (identity, turn) = crate::agent::prompt::split_turn(&pinned);
        assert!(!identity.contains("正在查证"));
        assert!(turn.contains("正在查证"));
    }

    #[test]
    fn run_log_keeps_targets_and_replaces_draft() {
        let mut log = RunLog::default();
        log.push("正在思考中");
        log.push("正在读文件中");
        log.push("正在读文件中 src/client/tui/mod.rs");
        log.push("正在读文件中 src/client/tui/mod.rs");
        log.set_draft("先看输入框");
        log.set_draft("卡在首句拆条");
        let s = log.snapshot();
        assert!(!s.contains("正在思考中"), "{s}");
        assert!(!s.lines().any(|l| l == "正在读文件中"), "{s}");
        assert_eq!(s.matches("src/client/tui/mod.rs").count(), 1, "{s}");
        assert!(s.contains("草稿：卡在首句拆条"), "{s}");
        assert!(!s.contains("先看输入框"), "{s}");
        log.set_draft("");
        assert!(!log.snapshot().contains("草稿"), "{}", log.snapshot());
    }
}
