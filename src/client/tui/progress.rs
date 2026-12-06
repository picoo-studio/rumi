//! Task progress stays outside the transcript; snapshots remain the source of truth.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use rumi_core::protocol::{now_ms, Phase, Scope, Task};

use super::{paint, tasks, Bubble, Kind, UiState, View};

const PROGRESS_PANEL_ENABLED: bool = false;

#[derive(Default)]
pub(super) struct State {
    pub(super) submission: Option<super::activity::Submission>,
    jobs: std::collections::HashSet<String>,
    pub(super) hits: Vec<(Rect, String)>,
    pending_hit: Option<Rect>,
    selected: Option<String>,
    scroll: usize,
    max_scroll: usize,
}

impl State {
    pub(super) fn clear_frame_marks(&mut self) {
        self.hits.clear();
        self.pending_hit = None;
    }
}

fn visible(task: &Task, ui: &UiState) -> bool {
    match &ui.view {
        View::Room => task.scope == Scope::Room,
        View::Dm(peer) => task.scope == Scope::Dm && task.peer.as_ref() == Some(peer),
    }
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
        let records = ui.tasks.records();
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

pub(super) fn managed_job(ui: &UiState, id: &str) -> bool {
    ui.progress.jobs.contains(id) || ui.tasks.records().iter().any(|task| task.job_id == id)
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

fn current<'a>(ui: &'a UiState, task: &Task) -> Option<&'a Bubble> {
    ui.bubbles.iter().rev().find(|bubble| {
        bubble.kind == Kind::Llm
            && bubble.job_id.as_deref() == Some(task.job_id.as_str())
            && bubble.scope == task.scope
            && bubble.peer == task.peer
    })
}

fn label(ui: &UiState, task: &Task) -> String {
    match task.status.as_str() {
        "done" | "accepted" => "完成".into(),
        "blocked" => "待决".into(),
        "paused" => "暂停".into(),
        "queued" | "planned" => "排队中".into(),
        "error" | "failed" => "异常".into(),
        _ => {
            let bubble = current(ui, task);
            let status = bubble
                .and_then(|b| b.status.lines().next())
                .unwrap_or("执行中")
                .trim_start_matches("当前：");
            let elapsed = now_ms().saturating_sub(bubble.map_or(task.updated_ms, |b| b.ts)) / 1000;
            format!("{} {elapsed}s", paint::fit(status, 24))
        }
    }
}

pub(super) fn enabled(ui: &UiState) -> bool {
    ui.tasks.page == tasks::Page::Current && ui.tasks.records().iter().any(|task| visible(task, ui))
}

fn status_task(ui: &UiState) -> Option<&Task> {
    let active = super::activity::pool_bubble(ui);
    ui.tasks
        .records()
        .iter()
        .enumerate()
        .filter(|(_, task)| visible(task, ui))
        .max_by_key(|(index, task)| {
            let bubble = current(ui, task);
            (
                active.is_some_and(|bubble| bubble.job_id.as_deref() == Some(task.job_id.as_str())),
                bubble.is_some(),
                bubble.map_or(task.updated_ms, |bubble| bubble.ts),
                std::cmp::Reverse(*index),
            )
        })
        .map(|(_, task)| task)
}

pub(super) fn draw_status(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    ui.progress.clear_frame_marks();
    let area = area.intersection(frame.area());
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (line, hits, pending_hit) = status(ui, area);
    ui.progress.hits = hits;
    ui.progress.pending_hit = pending_hit;
    frame.render_widget(Paragraph::new(line), area);
}

fn status(ui: &UiState, area: Rect) -> (Line<'static>, Vec<(Rect, String)>, Option<Rect>) {
    let line = super::activity::pool_line(ui, area.width);
    let mut hits = Vec::new();
    if PROGRESS_PANEL_ENABLED {
        let task = status_task(ui);
        if let Some(task) = task {
            hits.push((
                Rect::new(area.x, area.y, line.width() as u16, 1),
                task.id.clone(),
            ));
        }
    }
    (line, hits, None)
}

pub(super) fn draw_hint(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    if !PROGRESS_PANEL_ENABLED {
        ui.progress.pending_hit = None;
        return;
    }
    if area.height == 0 || area.width == 0 {
        return;
    }
    let line = super::status::hint(ui, area.width as usize);
    if ui.tasks.page == tasks::Page::Current {
        let mut x = area.x;
        for (index, span) in line.spans.iter().enumerate() {
            let width = span.width() as u16;
            let hit_width = line.spans[index..]
                .iter()
                .take(3)
                .map(|span| span.width() as u16)
                .sum();
            match span.content.as_ref() {
                "g" => ui.progress.pending_hit = Some(Rect::new(x, area.y, hit_width, 1)),
                text if text.starts_with("待决 ") && ui.progress.pending_hit.is_none() => {
                    ui.progress.pending_hit = Some(Rect::new(x, area.y, width, 1));
                }
                _ => {}
            }
            x += width;
        }
    }
    frame.render_widget(Paragraph::new(line), area);
}

pub(super) fn open(ui: &UiState) -> bool {
    PROGRESS_PANEL_ENABLED && ui.progress.selected.is_some()
}

pub(super) fn click(ui: &mut UiState, x: u16, y: u16) -> bool {
    if !PROGRESS_PANEL_ENABLED {
        return false;
    }
    if open(ui) {
        return true;
    }
    if ui
        .progress
        .pending_hit
        .is_some_and(|rect| rect.contains((x, y).into()))
    {
        super::term_links::open_pending(ui);
        return true;
    }
    let Some((_, id)) = ui.progress.hits.iter().find(|(rect, id)| {
        rect.contains((x, y).into())
            && ui
                .tasks
                .records()
                .iter()
                .any(|task| task.id == *id && visible(task, ui))
    }) else {
        return false;
    };
    ui.progress.selected = Some(id.clone());
    ui.progress.scroll = 0;
    true
}

pub(super) fn key(ui: &mut UiState, key: KeyEvent) -> bool {
    if !PROGRESS_PANEL_ENABLED {
        return false;
    }
    if open(ui) {
        match key.code {
            KeyCode::Esc => ui.progress.selected = None,
            KeyCode::Up => ui.progress.scroll = ui.progress.scroll.saturating_sub(1),
            KeyCode::Down => {
                ui.progress.scroll = (ui.progress.scroll + 1).min(ui.progress.max_scroll)
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                let ids: Vec<_> = ui
                    .tasks
                    .records()
                    .iter()
                    .filter(|task| visible(task, ui))
                    .map(|task| task.id.clone())
                    .collect();
                if !ids.is_empty() {
                    let at = ids
                        .iter()
                        .position(|id| Some(id) == ui.progress.selected.as_ref())
                        .unwrap_or(0);
                    let back = matches!(key.code, KeyCode::BackTab | KeyCode::Left)
                        || key.modifiers.contains(KeyModifiers::SHIFT);
                    let at = if back {
                        (at + ids.len() - 1) % ids.len()
                    } else {
                        (at + 1) % ids.len()
                    };
                    ui.progress.selected = Some(ids[at].clone());
                    ui.progress.scroll = 0;
                }
            }
            _ => {}
        }
        return true;
    }
    false
}

pub(super) fn draw_drawer(frame: &mut Frame, ui: &mut UiState) {
    if !PROGRESS_PANEL_ENABLED {
        return;
    }
    let Some(id) = ui.progress.selected.as_deref() else {
        return;
    };
    let task = ui
        .tasks
        .records()
        .iter()
        .find(|task| task.id == id && visible(task, ui));
    let mut rows = Vec::new();
    let area = frame.area();
    let height = (area.height / 3).max(1).min(area.height);
    let drawer = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        area.width,
        height,
    );
    let title = task.map_or_else(
        || "任务已不可见".into(),
        |task| format!("{} · {}", task.title, label(ui, task)),
    );
    let header = Line::from(Span::styled(
        paint::fit(&format!("进展：{title}"), area.width as usize),
        Style::default()
            .fg(ui.palette.accent)
            .add_modifier(Modifier::BOLD),
    ));
    if let Some(task) = task {
        let mut contents = Vec::new();
        if let Some(bubble) = current(ui, task) {
            if !bubble.status.is_empty()
                && !task
                    .steps
                    .iter()
                    .any(|step| step.status == rumi_core::protocol::StepStatus::Running)
            {
                contents.push((bubble.status.clone(), ui.palette.summary, false));
            }
            if !bubble.text.is_empty() {
                contents.push((bubble.text.clone(), ui.palette.body, false));
            }
        }
        for step in &task.steps {
            contents.push((
                format!(
                    "{}. {}{}",
                    step.n,
                    step.title,
                    crate::dispatch_log::step_summary::outcome(step.status)
                ),
                ui.palette.dim,
                true,
            ));
            let summary = crate::dispatch_log::step_summary::with_progress(
                &step.summary,
                current(ui, task)
                    .filter(|_| step.status == rumi_core::protocol::StepStatus::Running)
                    .map(|bubble| bubble.status.as_str()),
                step.status,
            );
            for line in summary.lines() {
                if matches!(line.trim(), "过" | "失败") {
                    continue;
                }
                let action = crate::dispatch_log::step_summary::is_action(line);
                contents.push((
                    line.to_string(),
                    if action {
                        ui.palette.dim
                    } else {
                        ui.palette.summary
                    },
                    action,
                ));
            }
        }
        if !task.result.is_empty() && !contents.iter().any(|(text, _, _)| text == &task.result) {
            contents.push((task.result.clone(), ui.palette.body, false));
        }
        for (text, color, single_line) in contents {
            for line in text.lines() {
                let line = if single_line {
                    crate::dispatch_log::step_summary::elide(line, area.width as usize)
                } else {
                    line.to_string()
                };
                rows.extend(
                    paint::wrap_spans(
                        vec![Span::styled(line, Style::default().fg(color))],
                        area.width as usize,
                    )
                    .into_iter()
                    .map(Line::from),
                );
            }
        }
    }
    let body_height = height.saturating_sub(2) as usize;
    ui.progress.max_scroll = rows.len().saturating_sub(body_height);
    ui.progress.scroll = ui.progress.scroll.min(ui.progress.max_scroll);
    frame.render_widget(Clear, drawer);
    let mut lines = vec![header];
    lines.extend(rows.into_iter().skip(ui.progress.scroll).take(body_height));
    frame.render_widget(Paragraph::new(lines), drawer);
    if height >= 2 {
        frame.render_widget(
            Paragraph::new(super::status::shortcuts(
                ui,
                area.width as usize,
                &[],
                &[("tab", "切换"), ("↑↓", "滚动"), ("esc", "关闭")],
            )),
            Rect::new(drawer.x, drawer.bottom() - 1, drawer.width, 1),
        );
    }
}
