//! Task progress stays outside the transcript; snapshots remain the source of truth.

use ratatui::layout::Rect;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use rumi_core::protocol::{Phase, Scope, Task};

use super::{Bubble, Kind, UiState};

#[derive(Default)]
pub(super) struct State {
    pub(super) submission: Option<super::activity::Submission>,
    jobs: std::collections::HashSet<String>,
}

/// 每帧建一次的任务查表。
/// 键是（作用域、对端、job 标识），与 `bubble_task` 原先的匹配规则一致：
/// 任务的 id、job_id、成员 job id 都能命中，先出现的记录优先。
/// 替代逐气泡线性扫 `tasks.records()` 的二次项。
pub(super) struct TaskIndex<'a> {
    by_job: std::collections::HashMap<(u8, Option<&'a str>, &'a str), &'a Task>,
    /// 卡号 → 任务：通知行只带卡号，不带 job 标识。
    by_id: std::collections::HashMap<&'a str, &'a Task>,
    jobs: std::collections::HashSet<&'a str>,
    /// job id → 首个记录是否聊天任务。
    chat: std::collections::HashMap<&'a str, bool>,
}

impl<'a> TaskIndex<'a> {
    pub(super) fn new(ui: &'a UiState) -> Self {
        let records = ui.task_records.as_slice();
        let mut by_job = std::collections::HashMap::with_capacity(records.len() * 3);
        let mut by_id = std::collections::HashMap::with_capacity(records.len());
        let mut jobs = std::collections::HashSet::with_capacity(records.len());
        let mut chat = std::collections::HashMap::new();
        for task in records {
            let job = task.job_id.as_str();
            if !job.is_empty() {
                jobs.insert(job);
                chat.entry(job).or_insert(task.source == "chat");
            }
            if task.id.is_empty() {
                continue;
            }
            by_id.entry(task.id.as_str()).or_insert(task);
            let scope = scope_tag(task.scope);
            let peer = task.peer.as_deref();
            by_job
                .entry((scope, peer, task.id.as_str()))
                .or_insert(task);
            if !job.is_empty() {
                by_job.entry((scope, peer, job)).or_insert(task);
            }
            for id in &task.jobs {
                if !id.is_empty() {
                    by_job.entry((scope, peer, id.as_str())).or_insert(task);
                }
            }
        }
        Self {
            by_job,
            by_id,
            jobs,
            chat,
        }
    }

    /// 气泡归属的任务。没有 job 标识、或作用域与对端不符时不算。
    pub(super) fn task_of(&self, bubble: &Bubble) -> Option<&'a Task> {
        let job = bubble.job_id.as_deref().filter(|job| !job.is_empty())?;
        self.by_job
            .get(&(scope_tag(bubble.scope), bubble.peer.as_deref(), job))
            .copied()
    }

    /// 按卡号取任务：通知行只认卡号，不走 job 匹配。
    pub(super) fn card(&self, id: &str) -> Option<&'a Task> {
        if id.is_empty() {
            return None;
        }
        self.by_id.get(id).copied()
    }

    fn has_job(&self, job: &str) -> bool {
        self.jobs.contains(job)
    }

    /// 这一轮是不是聊天 lane：聊天的结论是这轮对话本身，不折成通知。
    pub(super) fn chat_live(&self, job: &str) -> bool {
        self.chat.get(job).is_some_and(|chat| *chat)
    }
}

fn scope_tag(scope: Scope) -> u8 {
    match scope {
        Scope::Room => 0,
        Scope::Dm => 1,
    }
}

pub(super) fn quiet(ui: &UiState, index: &TaskIndex, bubble: &Bubble) -> bool {
    let job = bubble.job_id.as_deref().unwrap_or("");
    let chat_live = !job.is_empty() && index.chat_live(job);
    let managed = bubble.kind == Kind::Llm
        && !job.is_empty()
        && (ui.progress.jobs.contains(job) || index.has_job(job));
    managed
        && !chat_live
        && matches!(
            bubble.phase,
            Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace
        )
}

pub(super) fn enabled(ui: &UiState) -> bool {
    ui.task_records.iter().any(|task| task.scope == Scope::Room)
}

pub(super) fn draw_status(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    let line = super::activity::pool_line(ui, area.width);
    frame.render_widget(Paragraph::new(line), area);
}
