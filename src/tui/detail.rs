//! 右侧详情面板：固定顶栏（徽章 + 标题 + 关闭 + 元信息 + 细分割线）+ 可滚动正文（可选左侧目录）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::markdown::{self, TocEntry};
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Target { #[default] Closed, Tasks, Notes, Note(PathBuf) }

#[derive(Clone, Debug)]
pub(super) struct TaskSummary { pub(super) title: String, pub(super) status: String, pub(super) conclusion: String, pub(super) todos: Vec<(bool, String)> }

struct CachedDetail {
    target: Target, selected: usize, text_width: usize, fetched_at: Instant,
    view: DetailView, body_w: usize, toc_sidebar: bool, toc_w: usize, toc_take: usize,
}

#[derive(Default)]
pub(super) struct PanelState {
    pub(super) target: Target, pub(super) scroll: usize, pub(super) selected: usize,
    scroll_memo: HashMap<Target, usize>, cache: Option<CachedDetail>,
}

impl PanelState {
    pub(super) fn is_open(&self) -> bool { self.target != Target::Closed }
    pub(super) fn switch(&mut self, target: Target) {
        if self.target != Target::Closed { self.scroll_memo.insert(self.target.clone(), self.scroll); }
        self.scroll = self.scroll_memo.get(&target).copied().unwrap_or(0);
        self.target = target; self.cache = None;
    }
    pub(super) fn open(&mut self, target: Target) {
        if self.target == target { self.close(); return; }
        self.selected = 0; self.switch(target);
    }
    pub(super) fn close(&mut self) {
        if self.target != Target::Closed { self.scroll_memo.insert(self.target.clone(), self.scroll); }
        self.target = Target::Closed; self.scroll = 0; self.cache = None;
    }
    pub(super) fn find_next(&mut self, query: &str) -> Option<usize> {
        let q = query.trim().to_lowercase();
        if q.is_empty() { return None; }
        let body = &self.cache.as_ref()?.view.body;
        let hit = |l: &Line<'_>| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>().to_lowercase().contains(&q);
        let start = self.scroll.saturating_add(1).min(body.len());
        let idx = body[start..].iter().position(hit).map(|i| start + i).or_else(|| body[..start].iter().position(hit))?;
        self.scroll = idx;
        Some(idx + 1)
    }
}

pub(super) fn panel_width(total: u16) -> u16 {
    (total.saturating_mul(100 - CHAT_PERCENT) / 100)
        .max(PANEL_MIN)
        .min(total.saturating_sub(MIN_TRANSCRIPT))
}

pub(super) fn notes_dir(cwd: &Path) -> Option<PathBuf> {
    let local = cwd.join("notes");
    if local.is_dir() { return Some(local); }
    let rumi_notes = PathBuf::from(std::env::var_os("HOME")?).join(".rumi").join("notes");
    rumi_notes.is_dir().then_some(rumi_notes)
}

pub(super) fn list_notes(cwd: &Path) -> Vec<PathBuf> {
    let Some(dir) = notes_dir(cwd) else { return Vec::new() };
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("md")).collect();
    files.sort();
    files
}

fn known_note_stems(notes: &[PathBuf]) -> HashSet<String> {
    notes.iter().filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(str::to_lowercase)).collect()
}

pub(super) fn find_note(cwd: &Path, query: &str) -> Option<PathBuf> {
    let q = query.trim().to_lowercase();
    if q.is_empty() { return None; }
    let notes = list_notes(cwd);
    let eq = |p: &&PathBuf| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.to_lowercase() == q);
    let has = |p: &&PathBuf| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.to_lowercase().contains(&q));
    notes.iter().find(eq).or_else(|| notes.iter().find(has)).cloned()
}

pub(super) fn load_tasks(cwd: &Path) -> Vec<TaskSummary> {
    let Ok(raw) = fs::read_to_string(cwd.join("tasks.json")) else { return Vec::new() };
    let Ok(val) = rig_core::serde_json::from_str::<rig_core::serde_json::Value>(&raw) else { return Vec::new() };
    let Some(arr) = val.as_array() else { return Vec::new() };
    arr.iter().map(|item| {
        let s = |k, def| item.get(k).and_then(|v| v.as_str()).unwrap_or(def).to_string();
        let todos = item.get("todos").and_then(|v| v.as_array()).map(|list| {
            list.iter().map(|t| (
                t.get("done").and_then(|v| v.as_bool()).unwrap_or(false),
                t.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            )).collect()
        }).unwrap_or_default();
        TaskSummary { title: s("title", "(无标题)"), status: s("status", "在办"), conclusion: s("conclusion", ""), todos }
    }).collect()
}

pub(super) fn task_counts(cwd: &Path) -> (usize, usize) {
    let tasks = load_tasks(cwd);
    let decision = tasks.iter().filter(|t| t.status.contains("决定") || t.status == "waiting").count();
    let active = tasks.iter().filter(|t| t.status.contains("在办") || matches!(t.status.as_str(), "doing" | "todo" | "running")).count();
    (decision, active)
}

struct DetailView { kind_tag: &'static str, title: String, summary: Option<Line<'static>>, body: Vec<Line<'static>>, toc: Vec<TocEntry>, has_back: bool }

fn toc_layout(has_toc: bool, text_width: usize) -> (bool, usize, usize, usize) {
    let sidebar = has_toc && text_width >= TOC_SIDEBAR_MIN_TEXT;
    let toc_w = if sidebar { (text_width / 4).clamp(TOC_COL_MIN, TOC_COL_MAX) } else { 0 };
    let toc_take = if sidebar { toc_w + TOC_GAP } else { 0 };
    let body_w = text_width.saturating_sub(toc_take).min(READ_WIDTH_MAX).max(1);
    (sidebar, toc_w, toc_take, body_w)
}

fn build_view(ui: &mut UiState, text_width: usize) -> (DetailView, bool, usize, usize, usize) {
    let p = ui.palette;
    let dim = Style::default().fg(p.dim);
    let bold_title = Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD);
    let notes = list_notes(&ui.cwd);
    let known = known_note_stems(&notes);

    let (view, has_toc) = match ui.panel.target.clone() {
        Target::Closed => (DetailView { kind_tag: "", title: String::new(), summary: None, body: Vec::new(), toc: Vec::new(), has_back: false }, false),
        Target::Tasks => {
            let tasks = load_tasks(&ui.cwd);
            let (_, _, _, body_w) = toc_layout(tasks.len() >= TOC_MIN, text_width);
            let inner_w = body_w.saturating_sub(2).max(1);
            let (mut body, mut toc) = (Vec::new(), Vec::new());
            if tasks.is_empty() {
                body.push(Line::styled("当前目录没有 tasks.json。", dim));
            } else {
                let push_md = |body: &mut Vec<Line<'static>>, ui: &UiState, text: &str| {
                    for row in markdown::render_markdown_lines(ui, text, inner_w, &known) {
                        let mut spans = Vec::with_capacity(row.spans.len() + 1);
                        spans.push(Span::raw("  "));
                        spans.extend(row.spans);
                        body.push(Line::from(spans));
                    }
                };
                for task in &tasks {
                    toc.push(TocEntry { level: 1, title: task.title.clone(), line: body.len() });
                    let st_color = if task.status.contains("决定") { p.gold }
                        else if task.status.contains("结束") || task.status.contains("完成") { p.dim }
                        else { p.summary };
                    body.push(Line::from(vec![
                        Span::styled("▍", Style::default().fg(p.accent)),
                        Span::styled(format!(" {}", task.title), bold_title),
                        Span::styled(format!("  {}", task.status), Style::default().fg(st_color)),
                    ]));
                    for (done, todo) in &task.todos { push_md(&mut body, ui, &format!("{}{todo}", if *done { "✓ " } else { "○ " })); }
                    if !task.conclusion.is_empty() { push_md(&mut body, ui, &format!("结论：{}", task.conclusion)); }
                    body.push(Line::default());
                }
            }
            let has_toc = toc.len() >= TOC_MIN;
            (DetailView { kind_tag: " 任务 ", title: "任务清单".into(), summary: Some(Line::styled(format!("{} 条", tasks.len()), dim)), body, toc, has_back: false }, has_toc)
        }
        Target::Notes => {
            let dir_label = notes_dir(&ui.cwd).map(|d| d.display().to_string()).unwrap_or_else(|| "未找到 notes/".into());
            let mut body = Vec::new();
            if notes.is_empty() {
                body.push(Line::styled("未找到 Markdown 笔记（支持 ./notes/ 或 ~/.rumi/notes/）。", dim));
            } else {
                let clamped = ui.panel.selected.min(notes.len().saturating_sub(1));
                ui.panel.selected = clamped;
                for (i, path) in notes.iter().enumerate() {
                    let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("note");
                    let (prefix, style) = if i == clamped { ("▍ ", Style::default().fg(p.accent).add_modifier(Modifier::BOLD)) }
                        else { ("  ", Style::default().fg(p.body)) };
                    body.push(Line::styled(format!("{prefix}{name}"), style));
                }
                body.push(Line::default());
                body.push(Line::styled("↑/↓ 选择 · Enter 打开 · Esc 关闭", dim));
            }
            (DetailView { kind_tag: " 笔记 ", title: "笔记目录".into(), summary: Some(Line::styled(format!("{} 篇 · {dir_label}", notes.len()), dim)), body, toc: Vec::new(), has_back: false }, false)
        }
        Target::Note(path) => {
            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("note").to_string();
            let content = fs::read_to_string(&path).unwrap_or_else(|e| format!("读取失败：{e}"));
            let (_, body_raw) = markdown::strip_frontmatter(&content);
            let est_toc = markdown::count_toc_headings(body_raw, Some(&name)) >= TOC_MIN;
            let (_, _, _, body_w) = toc_layout(est_toc, text_width);
            let doc = markdown::render_note_doc(ui, &name, &content, body_w, &known);
            let has_toc = doc.toc.len() >= TOC_MIN;
            let summary = doc.frontmatter.summary_text().map(|t| Line::styled(t, dim));
            (DetailView { kind_tag: " 笔记 ", title: name, summary, body: doc.lines, toc: doc.toc, has_back: true }, has_toc)
        }
    };
    let (sidebar, toc_w, toc_take, body_w) = toc_layout(has_toc, text_width);
    (view, sidebar, toc_w, toc_take, body_w)
}

pub(super) fn draw(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    if area.is_empty() || !ui.panel.is_open() { return; }
    frame.render_widget(Clear, area);
    let palette = ui.palette;
    let sep_lines: Vec<Line<'static>> = (0..area.height).map(|_| Line::styled("│", Style::default().fg(palette.rule))).collect();
    frame.render_widget(Paragraph::new(sep_lines), Rect { width: 1, ..area });

    let inner = Rect {
        x: area.x.saturating_add(1 + PAD_X),
        y: area.y.saturating_add(PAD_TOP),
        width: area.width.saturating_sub(1 + PAD_X),
        height: area.height.saturating_sub(PAD_TOP),
    };
    if inner.width < 8 || inner.height < 4 { return; }

    let text_w = inner.width.saturating_sub(TEXT_RESERVE).max(1);
    let text_width = text_w as usize;
    let cache_hit = ui.panel.cache.as_ref().is_some_and(|c| {
        c.target == ui.panel.target && c.selected == ui.panel.selected && c.text_width == text_width
            && c.fetched_at.elapsed() < Duration::from_secs(2)
    });
    if !cache_hit {
        let (mut view, toc_sidebar, toc_w, toc_take, body_w) = build_view(ui, text_width);
        if !view.body.is_empty() && !view.body.last().is_some_and(|l| l.spans.is_empty()) {
            view.body.push(Line::default());
        }
        ui.panel.cache = Some(CachedDetail {
            target: ui.panel.target.clone(), selected: ui.panel.selected, text_width,
            fetched_at: Instant::now(), view, body_w, toc_sidebar, toc_w, toc_take,
        });
    }
    let cached = ui.panel.cache.as_ref().unwrap();
    let (toc_sidebar, toc_w, toc_take, body_w) = (cached.toc_sidebar, cached.toc_w, cached.toc_take, cached.body_w);
    let body_x = inner.x.saturating_add(toc_take as u16);

    let (mut top_y, mut remain_h) = (inner.y, inner.height);
    let top_line = build_top_bar(&palette, cached.view.has_back, cached.view.kind_tag, &cached.view.title, text_width);
    frame.render_widget(Paragraph::new(vec![top_line]), Rect::new(inner.x, top_y, text_w, 1));
    top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);

    if let Some(summary_line) = &cached.view.summary {
        if remain_h >= 3 {
            let clipped = Line::from(paint::clip_spans(summary_line.spans.clone(), text_width));
            frame.render_widget(Paragraph::new(vec![clipped]), Rect::new(inner.x, top_y, text_w, 1));
            top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);
        }
    }
    if remain_h >= 3 {
        let rule = Line::styled("─".repeat(text_width), Style::default().fg(palette.dim).add_modifier(Modifier::DIM));
        frame.render_widget(Paragraph::new(vec![rule]), Rect::new(inner.x, top_y, text_w, 1));
        top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1);
    }
    if remain_h >= 2 { top_y = top_y.saturating_add(1); remain_h = remain_h.saturating_sub(1); }

    let (total, height) = (cached.view.body.len(), remain_h as usize);
    ui.panel.scroll = ui.panel.scroll.min(total.saturating_sub(height));
    let start = ui.panel.scroll;

    if toc_sidebar {
        draw_toc_sidebar(frame, &palette, inner.x, top_y, toc_w, height, &cached.view.toc, start);
        let sep_col: Vec<Line<'static>> = (0..remain_h)
            .map(|_| Line::styled("│", Style::default().fg(palette.dim).add_modifier(Modifier::DIM))).collect();
        frame.render_widget(Paragraph::new(sep_col), Rect::new(inner.x.saturating_add(toc_w as u16 + 1), top_y, 1, remain_h));
    }
    let body_area = Rect::new(body_x, top_y, body_w as u16, remain_h);
    if !body_area.is_empty() {
        let visible: Vec<Line<'static>> = cached.view.body.iter().skip(start).take(height).cloned().collect();
        frame.render_widget(Paragraph::new(visible), body_area);
    }
    scrollbar_always(frame, inner, total, start, &palette);
}

fn build_top_bar(palette: &crate::theme::Palette, has_back: bool, kind_tag: &str, title: &str, width: usize) -> Line<'static> {
    let (mut spans, mut left_used, dim) = (Vec::new(), 0usize, Style::default().fg(palette.dim));
    if has_back { left_used += 2; spans.push(Span::styled("‹ ", dim)); }
    let show_right = width > left_used + 7;
    let total_budget = width.saturating_sub(left_used + usize::from(show_right) * 2);
    let mut title_budget = total_budget;
    if !kind_tag.is_empty() {
        let bw = UnicodeWidthStr::width(kind_tag);
        if total_budget > bw + 5 {
            spans.push(Span::styled(kind_tag.to_string(), Style::default().fg(palette.ink).bg(palette.accent).add_modifier(Modifier::BOLD)));
            spans.push(Span::raw(" "));
            left_used += bw + 1;
            title_budget = total_budget.saturating_sub(bw + 1);
        }
    }
    let shown = paint::fit(title, title_budget);
    left_used += UnicodeWidthStr::width(shown.as_str());
    spans.push(Span::styled(shown, Style::default().fg(palette.self_corner).add_modifier(Modifier::BOLD)));
    if show_right {
        let gap = width.saturating_sub(left_used + 1);
        if gap > 0 { spans.push(Span::raw(" ".repeat(gap))); }
        spans.push(Span::styled("×", dim));
    }
    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn draw_toc_sidebar(frame: &mut Frame, palette: &crate::theme::Palette, x: u16, y: u16, width: usize, height: usize, toc: &[TocEntry], scroll: usize) {
    if width == 0 || height == 0 { return; }
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default().fg(palette.accent).add_modifier(Modifier::BOLD);
    let mut lines = Vec::with_capacity(height);
    lines.push(Line::from(Span::styled("目录", dim.add_modifier(Modifier::BOLD))));
    let rows = height - 1;
    let current = toc.iter().rposition(|e| e.line <= scroll);
    let min_level = toc.iter().map(|e| e.level).min().unwrap_or(1);
    let first = if rows > 0 { current.filter(|&c| c >= rows).map_or(0, |c| c + 1 - rows) } else { 0 };
    for (idx, entry) in toc.iter().enumerate().skip(first).take(rows) {
        let active = current == Some(idx);
        let indent = (entry.level.saturating_sub(min_level) as usize).min(2);
        let label = paint::fit(&entry.title, width.saturating_sub(1 + indent));
        let st = if active { accent } else { dim };
        let mut spans = vec![Span::styled(if active { "▍" } else { " " }, st)];
        if indent > 0 { spans.push(Span::raw(" ".repeat(indent))); }
        spans.push(Span::styled(label, st));
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), Rect::new(x, y, width as u16, height as u16));
}
