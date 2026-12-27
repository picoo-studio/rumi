//! Right-hand detail reading panel matching `main:src/client/tui/detail.rs`
//! three-tier skeleton: fixed header (badge + bold title + close + metadata summary
//! + ultra-dim rule + breathing row) and scrollable body with optional left TOC sidebar.

use std::fs;
use std::path::{Path, PathBuf};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::detail_doc::{self, RenderedLine, TocEntry};
use super::paint::{self, scrollbar_always};
use super::UiState;

pub(super) const MIN_TOTAL_WIDTH: u16 = 64;
const CHAT_PERCENT: u16 = 36;
const PANEL_MIN: u16 = 30;
const MIN_TRANSCRIPT: u16 = 30;
const PAD_X: u16 = 4;
const PAD_TOP: u16 = 1;
const TEXT_RESERVE: u16 = PAD_X + 1;
const TOC_MIN: usize = 3;
const TOC_SIDEBAR_MIN_TEXT: usize = 66;
const TOC_GAP: usize = 3;
const TOC_COL_MIN: usize = 16;
const TOC_COL_MAX: usize = 22;
const READ_WIDTH_MAX: usize = 96;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Target {
    #[default]
    Closed,
    Tasks,
    Notes,
    Note(PathBuf),
}

#[derive(Clone, Debug)]
pub(super) struct TaskSummary {
    pub(super) title: String,
    pub(super) status: String,
    pub(super) conclusion: String,
    pub(super) todos: Vec<(bool, String)>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct PanelState {
    pub(super) target: Target,
    pub(super) scroll: usize,
    pub(super) selected: usize,
}

impl PanelState {
    pub(super) fn is_open(&self) -> bool {
        self.target != Target::Closed
    }

    pub(super) fn open(&mut self, target: Target) {
        if self.target == target {
            self.target = Target::Closed;
            return;
        }
        self.target = target;
        self.scroll = 0;
        self.selected = 0;
    }

    pub(super) fn close(&mut self) {
        self.target = Target::Closed;
        self.scroll = 0;
    }
}

pub(super) fn panel_width(total: u16) -> u16 {
    let desired = total.saturating_mul(100 - CHAT_PERCENT) / 100;
    let max_allowed = total.saturating_sub(MIN_TRANSCRIPT);
    desired.max(PANEL_MIN).min(max_allowed)
}

pub(super) fn notes_dir(cwd: &Path) -> Option<PathBuf> {
    let local = cwd.join("notes");
    if local.is_dir() {
        return Some(local);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let rumi_notes = PathBuf::from(home).join(".rumi").join("notes");
        if rumi_notes.is_dir() {
            return Some(rumi_notes);
        }
    }
    None
}

pub(super) fn list_notes(cwd: &Path) -> Vec<PathBuf> {
    let Some(dir) = notes_dir(cwd) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("md"))
        .collect();
    files.sort();
    files
}

pub(super) fn find_note(cwd: &Path, query: &str) -> Option<PathBuf> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let notes = list_notes(cwd);
    notes
        .iter()
        .find(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem.to_lowercase() == q)
        })
        .or_else(|| {
            notes.iter().find(|p| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.to_lowercase().contains(&q))
            })
        })
        .cloned()
}

pub(super) fn load_tasks(cwd: &Path) -> Vec<TaskSummary> {
    let path = cwd.join("tasks.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(val) = rig_core::serde_json::from_str::<rig_core::serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .map(|item| {
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("(无标题)")
                .to_string();
            let status = item
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("在办")
                .to_string();
            let conclusion = item
                .get("conclusion")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let todos = item
                .get("todos")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .map(|t| {
                            let done = t.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
                            let text = t
                                .get("text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            (done, text)
                        })
                        .collect()
                })
                .unwrap_or_default();
            TaskSummary {
                title,
                status,
                conclusion,
                todos,
            }
        })
        .collect()
}

pub(super) fn task_counts(cwd: &Path) -> (usize, usize) {
    let tasks = load_tasks(cwd);
    let decision = tasks
        .iter()
        .filter(|t| t.status.contains("决定") || t.status == "waiting")
        .count();
    let active = tasks
        .iter()
        .filter(|t| {
            t.status.contains("在办")
                || t.status == "doing"
                || t.status == "todo"
                || t.status == "running"
        })
        .count();
    (decision, active)
}

struct DetailView {
    kind_tag: &'static str,
    title: String,
    summary: Option<Line<'static>>,
    body: Vec<Line<'static>>,
    toc: Vec<TocEntry>,
    has_back: bool,
}

fn build_view(ui: &mut UiState, width: usize) -> DetailView {
    let p = ui.palette;
    let dim = Style::default().fg(p.dim);
    let bold_title = Style::default()
        .fg(p.self_corner)
        .add_modifier(Modifier::BOLD);

    match ui.panel.target.clone() {
        Target::Closed => DetailView {
            kind_tag: "",
            title: String::new(),
            summary: None,
            body: Vec::new(),
            toc: Vec::new(),
            has_back: false,
        },
        Target::Tasks => {
            let tasks = load_tasks(&ui.cwd);
            let mut body: Vec<Line<'static>> = Vec::new();
            let mut toc = Vec::new();
            if tasks.is_empty() {
                body.push(Line::styled("当前目录没有 tasks.json。", dim));
            } else {
                for task in &tasks {
                    toc.push(TocEntry {
                        level: 1,
                        title: task.title.clone(),
                        line: body.len(),
                    });
                    let st_color = if task.status.contains("决定") {
                        p.gold
                    } else if task.status.contains("结束") || task.status.contains("完成") {
                        p.dim
                    } else {
                        p.summary
                    };
                    body.push(Line::from(vec![
                        Span::styled("▍", Style::default().fg(p.accent)),
                        Span::styled(format!(" {}", task.title), bold_title),
                        Span::styled(format!("  {}", task.status), Style::default().fg(st_color)),
                    ]));
                    for (done, todo) in &task.todos {
                        let mark = if *done { "✓ " } else { "○ " };
                        let style = if *done {
                            dim
                        } else {
                            Style::default().fg(p.body)
                        };
                        for row in detail_doc::render_markdown_lines(ui, &format!("{mark}{todo}"), width.saturating_sub(2).max(1)) {
                            let mut spans = vec![Span::raw("  ")];
                            spans.extend(row.spans);
                            body.push(Line::from(spans));
                        }
                        let _ = style;
                    }
                    if !task.conclusion.is_empty() {
                        for row in detail_doc::render_markdown_lines(
                            ui,
                            &format!("结论：{}", task.conclusion),
                            width.saturating_sub(2).max(1),
                        ) {
                            let mut spans = vec![Span::raw("  ")];
                            spans.extend(row.spans);
                            body.push(Line::from(spans));
                        }
                    }
                    body.push(Line::default());
                }
            }
            DetailView {
                kind_tag: " 任务 ",
                title: "任务清单".to_string(),
                summary: Some(Line::styled(format!("{} 条", tasks.len()), dim)),
                body,
                toc,
                has_back: false,
            }
        }
        Target::Notes => {
            let notes = list_notes(&ui.cwd);
            let dir_label = notes_dir(&ui.cwd)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "未找到 notes/".to_string());
            let mut body: Vec<Line<'static>> = Vec::new();
            if notes.is_empty() {
                body.push(Line::styled(
                    "未找到 Markdown 笔记（支持 ./notes/ 或 ~/.rumi/notes/）。",
                    dim,
                ));
            } else {
                let clamped = ui.panel.selected.min(notes.len().saturating_sub(1));
                ui.panel.selected = clamped;
                for (i, path) in notes.iter().enumerate() {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("note");
                    let selected = i == clamped;
                    let prefix = if selected { "▍ " } else { "  " };
                    let style = if selected {
                        Style::default()
                            .fg(p.accent)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(p.body)
                    };
                    body.push(Line::styled(format!("{prefix}{name}"), style));
                }
                body.push(Line::default());
                body.push(Line::styled("↑/↓ 选择 · Enter 打开 · Esc 关闭", dim));
            }
            DetailView {
                kind_tag: " 笔记 ",
                title: "笔记目录".to_string(),
                summary: Some(Line::styled(format!("{} 篇 · {dir_label}", notes.len()), dim)),
                body,
                toc: Vec::new(),
                has_back: false,
            }
        }
        Target::Note(path) => {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("note")
                .to_string();
            let content = fs::read_to_string(&path).unwrap_or_else(|e| format!("读取失败：{e}"));
            let doc = detail_doc::render_note_doc(ui, &name, &content, width);
            let summary = doc
                .frontmatter
                .summary_text()
                .map(|text| Line::styled(text, dim));
            let body: Vec<Line<'static>> = doc
                .lines
                .into_iter()
                .map(|r: RenderedLine| Line::from(r.spans))
                .collect();
            DetailView {
                kind_tag: " 笔记 ",
                title: name,
                summary,
                body,
                toc: doc.toc,
                has_back: true,
            }
        }
    }
}

pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    if area.is_empty() || !ui.panel.is_open() {
        return;
    }
    frame.render_widget(Clear, area);

    let palette = ui.palette;
    let sep = Rect { width: 1, ..area };
    let sep_lines: Vec<Line<'static>> = (0..area.height)
        .map(|_| Line::styled("│", Style::default().fg(palette.rule)))
        .collect();
    frame.render_widget(Paragraph::new(sep_lines), sep);

    let inner = Rect {
        x: area.x.saturating_add(1 + PAD_X),
        y: area.y.saturating_add(PAD_TOP),
        width: area.width.saturating_sub(1 + PAD_X),
        height: area.height.saturating_sub(PAD_TOP),
    };
    if inner.width < 8 || inner.height < 4 {
        return;
    }

    let text_w = inner.width.saturating_sub(TEXT_RESERVE).max(1);
    let text_width = text_w as usize;

    let mut view = build_view(ui, text_width);
    let toc_sidebar = view.toc.len() >= TOC_MIN && text_width >= TOC_SIDEBAR_MIN_TEXT;
    let toc_w = if toc_sidebar {
        (text_width / 4).clamp(TOC_COL_MIN, TOC_COL_MAX)
    } else {
        0
    };
    let toc_take = if toc_sidebar { toc_w + TOC_GAP } else { 0 };
    let body_x = inner.x.saturating_add(toc_take as u16);
    let body_w = text_width
        .saturating_sub(toc_take)
        .min(READ_WIDTH_MAX)
        .max(1);
    if body_w != text_width {
        view = build_view(ui, body_w);
    }

    let mut top_y = inner.y;
    let mut remain_h = inner.height;

    // 1. Fixed top bar: optional back glyph + accent badge + bold title + right-aligned ×
    let top_rect = Rect::new(inner.x, top_y, text_w, 1);
    let top_line = build_top_bar(&palette, view.has_back, view.kind_tag, &view.title, text_width);
    frame.render_widget(Paragraph::new(vec![top_line]), top_rect);
    top_y = top_y.saturating_add(1);
    remain_h = remain_h.saturating_sub(1);

    // 2. Metadata summary line tightly under title
    if let Some(summary_line) = view.summary {
        if remain_h >= 3 {
            let sum_rect = Rect::new(inner.x, top_y, text_w, 1);
            let clipped = Line::from(paint::clip_spans(summary_line.spans, text_width));
            frame.render_widget(Paragraph::new(vec![clipped]), sum_rect);
            top_y = top_y.saturating_add(1);
            remain_h = remain_h.saturating_sub(1);
        }
    }

    // 2.5 Ultra-dim divider rule outside scroll area
    if remain_h >= 3 {
        let rule_rect = Rect::new(inner.x, top_y, text_w, 1);
        let rule_line = Line::from(Span::styled(
            "─".repeat(text_width),
            Style::default()
                .fg(palette.dim)
                .add_modifier(Modifier::DIM),
        ));
        frame.render_widget(Paragraph::new(vec![rule_line]), rule_rect);
        top_y = top_y.saturating_add(1);
        remain_h = remain_h.saturating_sub(1);
    }

    // 2.6 One blank breathing row between header and body
    if remain_h >= 2 {
        top_y = top_y.saturating_add(1);
        remain_h = remain_h.saturating_sub(1);
    }

    // Trailing breathing row
    if !view.body.is_empty() && !view.body.last().is_some_and(|l| l.spans.is_empty()) {
        view.body.push(Line::default());
    }

    // 3. Scrollable body + optional left TOC narrow sidebar
    let total = view.body.len();
    let height = remain_h as usize;
    let max_scroll = total.saturating_sub(height);
    ui.panel.scroll = ui.panel.scroll.min(max_scroll);
    let start = ui.panel.scroll;

    if toc_sidebar {
        draw_toc_sidebar(
            frame,
            &palette,
            inner.x,
            top_y,
            toc_w,
            height,
            &view.toc,
            start,
        );
        let sep_x = inner.x.saturating_add(toc_w as u16 + 1);
        let toc_sep = Rect::new(sep_x, top_y, 1, remain_h);
        let sep_col: Vec<Line<'static>> = (0..remain_h)
            .map(|_| {
                Line::styled(
                    "│",
                    Style::default()
                        .fg(palette.dim)
                        .add_modifier(Modifier::DIM),
                )
            })
            .collect();
        frame.render_widget(Paragraph::new(sep_col), toc_sep);
    }

    let body_area = Rect::new(body_x, top_y, body_w as u16, remain_h);
    let visible: Vec<Line<'static>> = view.body.into_iter().skip(start).take(height).collect();
    if !body_area.is_empty() {
        frame.render_widget(Paragraph::new(visible), body_area);
    }

    scrollbar_always(frame, inner, total, start, &palette);
}

fn build_top_bar(
    palette: &crate::theme::Palette,
    has_back: bool,
    kind_tag: &str,
    title: &str,
    width: usize,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut left_used = 0usize;
    let dim = Style::default().fg(palette.dim);

    if has_back {
        let back = "‹ ";
        left_used += UnicodeWidthStr::width(back);
        spans.push(Span::styled(back.to_string(), dim));
    }

    let close_label = "×";
    let right_w = UnicodeWidthStr::width(close_label);
    let show_right = width > left_used + right_w + 6;
    let total_title_budget = if show_right {
        width.saturating_sub(left_used + right_w + 1)
    } else {
        width.saturating_sub(left_used)
    };

    let mut title_budget = total_title_budget;
    if !kind_tag.is_empty() {
        let badge_w = UnicodeWidthStr::width(kind_tag);
        if total_title_budget > badge_w + 5 {
            spans.push(Span::styled(
                kind_tag.to_string(),
                Style::default()
                    .fg(palette.ink)
                    .bg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
            left_used += badge_w + 1;
            title_budget = total_title_budget.saturating_sub(badge_w + 1);
        }
    }

    let shown_title = paint::fit(title, title_budget);
    left_used += UnicodeWidthStr::width(shown_title.as_str());
    spans.push(Span::styled(
        shown_title,
        Style::default()
            .fg(palette.self_corner)
            .add_modifier(Modifier::BOLD),
    ));

    if show_right {
        let gap = width.saturating_sub(left_used + right_w);
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
        spans.push(Span::styled(close_label.to_string(), dim));
    }

    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn draw_toc_sidebar(
    frame: &mut Frame,
    palette: &crate::theme::Palette,
    x: u16,
    y: u16,
    width: usize,
    height: usize,
    toc: &[TocEntry],
    scroll: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let header = Style::default()
        .fg(palette.dim)
        .add_modifier(Modifier::BOLD);

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(height);
    lines.push(Line::from(Span::styled("目录".to_string(), header)));

    let rows = height - 1;
    let current = toc.iter().rposition(|entry| entry.line <= scroll);
    let min_level = toc.iter().map(|entry| entry.level).min().unwrap_or(1);
    let mut first = 0usize;
    if rows > 0 {
        if let Some(cur) = current {
            if cur >= rows {
                first = cur + 1 - rows;
            }
        }
    }
    for (idx, entry) in toc.iter().enumerate().skip(first).take(rows) {
        let is_current = current == Some(idx);
        let indent = (entry.level.saturating_sub(min_level) as usize).min(2);
        let avail = width.saturating_sub(1 + indent);
        let label = paint::fit(&entry.title, avail);
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(3);
        spans.push(Span::styled(
            if is_current { "▍" } else { " " }.to_string(),
            if is_current { accent } else { dim },
        ));
        if indent > 0 {
            spans.push(Span::raw(" ".repeat(indent)));
        }
        spans.push(Span::styled(label, if is_current { accent } else { dim }));
        lines.push(Line::from(spans));
    }

    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(x, y, width as u16, height as u16),
    );
}
