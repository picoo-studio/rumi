//! Main TUI rendering: transcript (viewport-sliced cache), composer, and footer.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

use super::app::{BadgeKind, Entry, StatusHit, UiState};
use super::detail;
use super::markdown::{self, wrap_lines};
use super::paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const INPUT_MAX_ROWS: usize = 6;
const BODY_INDENT: &str = "  ";

enum BlockRef<'a> { Cached(usize), Owned(Vec<Line<'a>>) }

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    let area = frame.area();
    let composer = composer_lines(ui, area.width.saturating_sub(2) as usize);
    let input_h = composer.len().clamp(1, INPUT_MAX_ROWS) as u16;

    let chunks = Layout::vertical([Constraint::Min(3), Constraint::Length(1), Constraint::Length(input_h), Constraint::Length(1), Constraint::Length(1)]).split(area);

    let (left_w, detail_area) = if ui.panel.is_open() && chunks[0].width >= detail::MIN_TOTAL_WIDTH {
        let pw = detail::panel_width(chunks[0].width);
        let lw = chunks[0].width.saturating_sub(pw);
        (lw, Some(Rect { x: chunks[0].x.saturating_add(lw), y: chunks[0].y, width: pw, height: chunks[0].height }))
    } else { (chunks[0].width, None) };

    draw_transcript(frame, Rect { width: left_w, ..chunks[0] }, ui, detail_area.is_some());
    if let Some(da) = detail_area { detail::draw(frame, da, ui); }

    draw_rule(frame, chunks[1], ui.palette);
    draw_composer(frame, chunks[2], &composer);
    draw_rule(frame, chunks[3], ui.palette);
    draw_footer_hint(frame, chunks[4], ui);
}

fn draw_rule(frame: &mut Frame, area: Rect, palette: Palette) {
    frame.render_widget(Paragraph::new(Line::styled("─".repeat(area.width as usize), Style::default().fg(palette.rule))), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, ui: &mut UiState, backdrop: bool) {
    if area.is_empty() { return; }
    let width = (area.width.saturating_sub(SCROLLBAR_RESERVE) as usize).max(12);
    let view_h = area.height as usize;

    let mut cache = std::mem::take(&mut ui.transcript_cache);
    cache.prepare(width);
    let mut blocks: Vec<BlockRef<'static>> = Vec::new();
    let mut total = 0usize;

    if ui.entries.is_empty() && !ui.running {
        let welcome = vec![Line::default(), Line::styled(format!("  rumi · {}", ui.model_name), Style::default().fg(ui.palette.dim))];
        total = welcome.len();
        blocks.push(BlockRef::Owned(welcome));
    } else {
        let p = ui.palette;
        let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));
        let mut inline_active_shown = false;
        let mut i = 0;

        while i < ui.entries.len() {
            if let Entry::Tool { .. } = &ui.entries[i] {
                let mut end = i;
                let mut group = Vec::new();
                let mut has_active = false;
                while end < ui.entries.len() {
                    if let Entry::Tool { name, hint, done, is_err, .. } = &ui.entries[end] {
                        has_active |= !*done;
                        group.push((name.as_str(), hint.as_str(), *done, *is_err));
                        end += 1;
                    } else { break; }
                }
                let show_tail = ui.running && end == ui.entries.len() && ui.streaming.is_empty();
                let trailing = (show_tail && !has_active).then(|| status_text(ui.active_tool.as_deref()));
                inline_active_shown |= show_tail;
                let line = format_tool_group(&group, &p, show_tail && has_active, trailing.as_deref());
                total += 1;
                blocks.push(BlockRef::Owned(vec![line]));
                i = end;
                continue;
            }
            if cache.get(i).is_none() {
                let block = match &ui.entries[i] {
                    Entry::User { text, ts } => {
                        let mut b = vec![Line::from(Span::styled(ts.clone(), Style::default().fg(p.dim))).right_aligned()];
                        for line in wrap_lines(vec![Span::styled(text.clone(), Style::default().fg(p.self_corner))], bubble_cap, 0) {
                            b.push(line.right_aligned());
                        }
                        b.push(Line::default());
                        b
                    }
                    Entry::Assistant { text, ts } => {
                        let mut b = vec![Line::from(vec![
                            Span::styled("rumi", Style::default().fg(p.peer).add_modifier(Modifier::BOLD)),
                            Span::styled(format!("  {ts}"), Style::default().fg(p.dim)),
                        ])];
                        b.extend(render_assistant_body(ui, text, width));
                        b.push(Line::default());
                        b
                    }
                    Entry::System { text } => {
                        let mut b = wrap_lines(vec![Span::styled(text.clone(), Style::default().fg(p.dim))], width, 2);
                        b.push(Line::default());
                        b
                    }
                    Entry::Error { text } => {
                        let mut b = wrap_lines(vec![
                            Span::styled("✗ ", Style::default().fg(p.err)),
                            Span::styled(text.clone(), Style::default().fg(p.err)),
                        ], width, 2);
                        b.push(Line::default());
                        b
                    }
                    Entry::Tool { .. } => unreachable!(),
                };
                cache.set(i, block);
            }
            total += cache.get(i).map_or(0, <[Line<'static>]>::len);
            blocks.push(BlockRef::Cached(i));
            i += 1;
        }

        if !ui.streaming.is_empty() {
            let split = stream_split_at(&ui.streaming);
            if split < cache.stream_prefix_len { cache.clear_stream(); }
            if split > cache.stream_prefix_len {
                let mut prefix = render_assistant_body(ui, &ui.streaming[..split], width);
                prefix.push(Line::default());
                cache.stream_prefix_len = split;
                cache.stream_prefix_lines = prefix;
            }
            let mut stream = Vec::with_capacity(1 + cache.stream_prefix_lines.len() + 8);
            stream.push(Line::from(Span::styled("rumi", Style::default().fg(p.peer).add_modifier(Modifier::BOLD))));
            stream.extend(cache.stream_prefix_lines.iter().cloned());
            stream.extend(render_assistant_body(ui, &ui.streaming[cache.stream_prefix_len..], width));
            total += stream.len();
            blocks.push(BlockRef::Owned(stream));
        } else if cache.stream_prefix_len > 0 {
            cache.clear_stream();
        }
        if ui.running && !inline_active_shown {
            total += 1;
            blocks.push(BlockRef::Owned(vec![Line::from(vec![
                Span::styled("· ", Style::default().fg(p.dim)),
                Span::styled(status_text(ui.active_tool.as_deref()), Style::default().fg(p.mist)),
            ])]));
        }
    }

    let max_scroll = total.saturating_sub(view_h);
    let top = max_scroll.saturating_sub(ui.scroll_from_bottom.min(max_scroll));
    let bottom = top + view_h;
    let dim_style = Style::default().fg(ui.palette.dim);
    let mut visible = Vec::with_capacity(view_h);
    let mut cursor = 0usize;
    for block in blocks {
        let slice: &[Line<'static>] = match &block {
            BlockRef::Cached(idx) => cache.get(*idx).unwrap_or(&[]),
            BlockRef::Owned(lines) => lines,
        };
        let end = cursor + slice.len();
        if end > top && cursor < bottom {
            let lo = top.saturating_sub(cursor);
            let hi = (bottom - cursor).min(slice.len());
            for line in &slice[lo..hi] {
                if backdrop {
                    visible.push(Line::from(line.spans.iter().map(|s| Span::styled(s.content.clone(), dim_style)).collect::<Vec<_>>()));
                } else {
                    visible.push(line.clone());
                }
            }
        }
        cursor = end;
        if cursor >= bottom { break; }
    }
    ui.transcript_cache = cache;

    frame.render_widget(Paragraph::new(visible), Rect { width: area.width.saturating_sub(SCROLLBAR_RESERVE), ..area });
    scrollbar_always(frame, area, total, top, &ui.palette);
}

fn stream_split_at(text: &str) -> usize {
    let (mut in_fence, mut off, mut last, mut prev_empty) = (false, 0usize, 0usize, false);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") { in_fence = !in_fence; }
        let empty = line.trim().is_empty() && line.ends_with('\n');
        if !in_fence && empty && !prev_empty { last = off + line.len(); }
        prev_empty = empty;
        off += line.len();
    }
    last
}

fn status_text(active_tool: Option<&str>) -> String {
    active_tool.map_or_else(|| "正在思考中".into(), |t| format!("正在 {t}"))
}

fn format_tool_group(group: &[(&str, &str, bool, bool)], palette: &Palette, inline_active: bool, trailing: Option<&str>) -> Line<'static> {
    let mut done: Vec<(&str, usize, usize)> = Vec::new();
    let (mut last_hint, mut active_last, mut active_n) = ("", None, 0usize);
    for &(name, hint, is_done, is_err) in group {
        if is_done {
            last_hint = hint;
            if let Some(slot) = done.iter_mut().find(|(n, _, _)| *n == name) {
                slot.1 += 1; slot.2 += usize::from(is_err);
            } else { done.push((name, 1, usize::from(is_err))); }
        } else { active_n += 1; active_last = Some((name, hint)); }
    }

    let mut spans = Vec::new();
    let total_done: usize = done.iter().map(|(_, c, _)| *c).sum();
    if total_done > 0 {
        let any_err = done.iter().any(|(_, _, e)| *e > 0);
        spans.push(Span::styled(if any_err { "✗ " } else { "· " }, Style::default().fg(if any_err { palette.err } else { palette.dim })));
        if total_done == 1 && !inline_active && trailing.is_none() {
            let (name, _, errs) = done[0];
            spans.push(Span::styled(name.to_string(), Style::default().fg(if errs > 0 { palette.err } else { palette.gold })));
            if !last_hint.is_empty() { spans.push(Span::styled(format!(" {last_hint}"), Style::default().fg(palette.dim))); }
        } else {
            for (idx, (name, count, errs)) in done.iter().enumerate() {
                if idx > 0 { spans.push(Span::styled(" · ", Style::default().fg(palette.dim))); }
                spans.push(Span::styled((*name).to_string(), Style::default().fg(if *errs > 0 { palette.err } else { palette.dim })));
                if *count > 1 { spans.push(Span::styled(format!("×{count}"), Style::default().fg(palette.dim))); }
                if *errs > 0 { spans.push(Span::styled(format!("({errs}✗)"), Style::default().fg(palette.err))); }
            }
        }
    }

    let status = if inline_active {
        active_last.map(|(name, hint)| {
            let base = if hint.is_empty() { format!("正在 {name}") } else { format!("正在 {name} {hint}") };
            if active_n > 1 { format!("{base} 等 {active_n} 项") } else { base }
        })
    } else { trailing.map(str::to_string) };
    if let Some(label) = status {
        spans.push(Span::styled(if spans.is_empty() { "· " } else { " · " }, Style::default().fg(palette.dim)));
        spans.push(Span::styled(label, Style::default().fg(palette.mist)));
    }
    Line::from(spans)
}

fn render_assistant_body(ui: &UiState, text: &str, width: usize) -> Vec<Line<'static>> {
    let body_w = width.min(96).saturating_sub(BODY_INDENT.len()).max(12);
    markdown::render(ui, text, body_w).into_iter().map(|line| {
        if line.spans.is_empty() { return line; }
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(Span::raw(BODY_INDENT));
        spans.extend(line.spans);
        Line::from(spans)
    }).collect()
}

/// 按光标位置分段构造 Span（每行 O(1) 次堆分配，而非逐字符分配）。
fn composer_lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        return vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(if ui.running { "生成中" } else { "说点什么" }, Style::default().fg(ui.palette.dim)),
        ])];
    }

    let (mut rows, mut cur, mut run, mut used, mut cursor_row) = (Vec::new(), Vec::new(), String::new(), 0usize, 0usize);
    let flush = |cur: &mut Vec<Span<'static>>, run: &mut String| {
        if !run.is_empty() { cur.push(Span::raw(std::mem::take(run))); }
    };
    for (idx, ch) in ui.input.char_indices() {
        if ch == '\n' {
            flush(&mut cur, &mut run);
            if idx == ui.cursor { cursor_row = rows.len(); cur.push(Span::styled(" ", cursor_style)); }
            rows.push(std::mem::take(&mut cur));
            used = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            flush(&mut cur, &mut run);
            rows.push(std::mem::take(&mut cur));
            used = 0;
        }
        if idx == ui.cursor {
            flush(&mut cur, &mut run);
            cursor_row = rows.len();
            cur.push(Span::styled(ch.to_string(), cursor_style));
        } else {
            run.push(ch);
        }
        used += w;
    }
    flush(&mut cur, &mut run);
    if ui.cursor == ui.input.len() {
        if used + 1 > room && used > 0 { rows.push(std::mem::take(&mut cur)); }
        cursor_row = rows.len();
        cur.push(Span::styled(" ", cursor_style));
    }
    rows.push(cur);

    let total = rows.len();
    let show = INPUT_MAX_ROWS.min(total);
    let start = if total <= show { 0 } else { cursor_row.saturating_sub(show - 1).min(total - show) };
    rows.into_iter().enumerate().skip(start).take(show).map(|(i, row)| {
        let mut spans = Vec::with_capacity(row.len() + 1);
        if i == 0 {
            spans.push(Span::styled(PROMPT, Style::default().fg(ui.palette.accent)));
        } else if i == start && start > 0 {
            spans.push(Span::styled(format!("↑{}", " ".repeat(prompt_w.saturating_sub(1))), Style::default().fg(ui.palette.dim)));
        } else {
            spans.push(Span::raw(" ".repeat(prompt_w)));
        }
        spans.extend(row);
        Line::from(spans)
    }).collect()
}

fn draw_composer(frame: &mut Frame, area: Rect, rows: &[Line<'static>]) {
    let skip = rows.len().saturating_sub(area.height as usize);
    frame.render_widget(Paragraph::new(rows.iter().skip(skip).cloned().collect::<Vec<_>>()), area);
}

fn draw_footer_hint(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    ui.status_hits.clear();
    let p = ui.palette;
    let cols = area.width as usize;
    let (mut spans, mut used, mut need_dot) = (vec![Span::raw(" ")], 1usize, false);

    if let Some(toast) = ui.active_toast() {
        spans.push(Span::styled(toast.to_string(), Style::default().fg(p.dim)));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    let push_dot = |spans: &mut Vec<Span<'static>>, need: &mut bool, used: &mut usize| {
        if *need { spans.push(Span::styled(" · ", Style::default().fg(p.dim))); *used += 3; }
        *need = true;
    };
    if used + 6 <= cols {
        spans.push(Span::styled("/", Style::default().fg(p.accent)));
        spans.push(Span::raw(" "));
        spans.push(Span::styled("命令", Style::default().fg(p.dim)));
        used += 6; need_dot = true;
    }

    let (decision, active, notes) = ui.footer_counts();
    for (count, label, style, kind) in [
        (decision, "等你决定", Style::default().fg(p.gold).add_modifier(Modifier::BOLD), BadgeKind::Tasks),
        (active, "在办", Style::default().fg(p.summary), BadgeKind::Tasks),
        (notes, "笔记", Style::default().fg(p.dim), BadgeKind::Notes),
    ] {
        if count == 0 { continue; }
        let text = format!("{label} {count}");
        let w = UnicodeWidthStr::width(text.as_str());
        if used + usize::from(need_dot) * 3 + w > cols { break; }
        push_dot(&mut spans, &mut need_dot, &mut used);
        ui.status_hits.push(StatusHit { x: area.x.saturating_add(used as u16), y: area.y, w: w as u16, kind });
        spans.push(Span::styled(text, style));
        used += w;
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
