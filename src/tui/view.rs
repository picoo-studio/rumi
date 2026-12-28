//! Main TUI rendering: transcript (viewport-sliced cache), composer, and footer.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

use super::app::{Entry, LinkHit, UiState};
use super::detail;
use super::markdown::{self, wrap_lines};
use super::paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const INPUT_MAX_ROWS: usize = 6;
const BODY_INDENT: &str = "  ";

enum BlockRef<'a> { Cached(usize), Owned(Vec<Line<'a>>) }

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    let area = frame.area(); ui.screen_width = area.width;
    let (composer, caret) = composer_lines(ui, area.width.saturating_sub(2) as usize); let input_h = composer.len().clamp(1, INPUT_MAX_ROWS) as u16;

    let chunks = Layout::vertical([Constraint::Min(3), Constraint::Length(1), Constraint::Length(input_h), Constraint::Length(1), Constraint::Length(1)]).split(area);

    let (left_w, detail_area) = if ui.panel.is_open() && chunks[0].width >= detail::MIN_TOTAL_WIDTH {
        let pw = detail::panel_width(chunks[0].width); let lw = chunks[0].width.saturating_sub(pw);
        (lw, Some(Rect { x: chunks[0].x.saturating_add(lw), y: chunks[0].y, width: pw, height: chunks[0].height }))
    } else { (chunks[0].width, None) };

    draw_transcript(frame, Rect { width: left_w, ..chunks[0] }, ui, detail_area.is_some());
    if let Some(da) = detail_area { detail::draw(frame, da, ui); }

    draw_rule(frame, chunks[1], ui.palette); draw_composer(frame, chunks[2], &composer);
    ui.input_cursor = Some((chunks[2].x.saturating_add(caret.0), chunks[2].y.saturating_add(caret.1)));
    draw_rule(frame, chunks[3], ui.palette);
    draw_footer_hint(frame, chunks[4], ui);
}

fn draw_rule(frame: &mut Frame, area: Rect, palette: Palette) {
    frame.render_widget(Paragraph::new(Line::styled("─".repeat(area.width as usize), Style::default().fg(palette.rule))), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, ui: &mut UiState, backdrop: bool) {
    ui.link_hits.clear();
    if area.is_empty() { return; }
    let width = (area.width.saturating_sub(SCROLLBAR_RESERVE) as usize).max(12);
    let view_h = area.height as usize;

    let mut cache = std::mem::take(&mut ui.transcript_cache); cache.prepare(width);
    let mut blocks: Vec<BlockRef<'static>> = Vec::new(); let mut total = 0usize;

    if ui.entries.is_empty() && !ui.running {
        let welcome = vec![Line::default(), Line::styled(format!("  rumi · {}", ui.model_name), Style::default().fg(ui.palette.dim))];
        total = welcome.len(); blocks.push(BlockRef::Owned(welcome));
    } else {
        let p = ui.palette;
        let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));
        let mut inline_active_shown = false;
        let order = tool_order(&ui.entries);

        for i in order {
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
                total += 2;
                blocks.push(BlockRef::Owned(vec![line, Line::default()]));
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
            let mut spans = vec![Span::raw(BODY_INDENT), Span::styled("· ", Style::default().fg(p.dim))];
            spans.extend(spotlight_spans(&p, &status_text(ui.active_tool.as_deref())));
            blocks.push(BlockRef::Owned(vec![Line::from(spans)]));
        }
    }

    let max_scroll = total.saturating_sub(view_h);
    ui.scroll_from_bottom = ui.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(ui.scroll_from_bottom); let bottom = top + view_h;
    let dim_style = Style::default().fg(ui.palette.dim);
    let mut visible = Vec::with_capacity(view_h); let mut cursor = 0usize;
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

    let palette = ui.palette;
    ui.link_hits = visible.iter().enumerate()
        .flat_map(|(i, line)| scan_md_links(line, &palette).into_iter().map(move |(col, end, path)| LinkHit { row: area.y + i as u16, col: area.x + col, end: area.x + end, path }))
        .collect();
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

/// 渲染顺序：工具组后紧跟 rumi 答复时把答复块提前 —— 工具行落在答复内容尾部，不挂在下一块顶部。
fn tool_order(e: &[Entry]) -> Vec<usize> {
    let (mut order, mut k) = (Vec::with_capacity(e.len()), 0usize);
    while k < e.len() {
        let end = k + e[k..].iter().take_while(|x| matches!(x, Entry::Tool { .. })).count();
        let hoist = end > k && matches!(e.get(end), Some(Entry::Assistant { .. }));
        order.extend(hoist.then_some(end));
        order.push(k);
        k = if hoist { end + 1 } else { end.max(k + 1) };
    }
    order
}

/// Spotlight sweep: 80ms per cell, bright core sweeps left-to-right across the text.
fn spotlight_spans(palette: &Palette, text: &str) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let period = chars.len() + 8;
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
    let center = ((ms / 80) as usize % period.max(1)) as isize - 4;
    let mut out: Vec<(Color, String)> = Vec::new();
    for (i, ch) in chars.iter().enumerate() {
        let color = match (i as isize - center).unsigned_abs() {
            0 | 1 => palette.self_corner,
            2 => palette.body,
            3 => palette.summary,
            4 => palette.mist,
            _ => palette.dim,
        };
        match out.last_mut() {
            Some((c, s)) if *c == color => s.push(*ch),
            _ => out.push((color, ch.to_string())),
        }
    }
    out.into_iter().map(|(color, s)| Span::styled(s, Style::default().fg(color))).collect()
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

    let mut spans = vec![Span::raw(BODY_INDENT)];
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

    if inline_active {
        if let Some((name, hint)) = active_last {
            spans.push(Span::styled(if total_done == 0 { "· " } else { " · " }, Style::default().fg(palette.dim)));
            spans.extend(spotlight_spans(palette, &format!("正在 {name}")));
            if !hint.is_empty() { spans.push(Span::styled(format!(" {hint}"), Style::default().fg(palette.dim))); }
            if active_n > 1 { spans.push(Span::styled(format!(" 等 {active_n} 项"), Style::default().fg(palette.dim))); }
        }
    } else if let Some(label) = trailing {
        spans.push(Span::styled(if total_done == 0 { "· " } else { " · " }, Style::default().fg(palette.dim)));
        spans.push(Span::styled(label.to_string(), Style::default().fg(palette.mist)));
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
fn composer_lines(ui: &UiState, cols: usize) -> (Vec<Line<'static>>, (u16, u16)) {
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        return (vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(if ui.running { "生成中" } else { "说点什么" }, Style::default().fg(ui.palette.dim)),
        ])], (prompt_w as u16, 0));
    }

    let (mut rows, mut cur, mut run, mut used, mut cursor_row, mut cursor_col) = (Vec::new(), Vec::new(), String::new(), 0usize, 0usize, 0usize);
    let flush = |cur: &mut Vec<Span<'static>>, run: &mut String| {
        if !run.is_empty() { cur.push(Span::raw(std::mem::take(run))); }
    };
    for (idx, ch) in ui.input.char_indices() {
        if ch == '\n' {
            flush(&mut cur, &mut run);
            if idx == ui.cursor { cursor_row = rows.len(); cursor_col = 0; cur.push(Span::styled(" ", cursor_style)); }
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
            cursor_row = rows.len(); cursor_col = used;
            cur.push(Span::styled(ch.to_string(), cursor_style));
        } else {
            run.push(ch);
        }
        used += w;
    }
    flush(&mut cur, &mut run);
    if ui.cursor == ui.input.len() {
        if used + 1 > room && used > 0 { rows.push(std::mem::take(&mut cur)); used = 0; }
        cursor_row = rows.len(); cursor_col = used;
        cur.push(Span::styled(" ", cursor_style));
    }
    rows.push(cur);

    let total = rows.len();
    let show = INPUT_MAX_ROWS.min(total);
    let start = if total <= show { 0 } else { cursor_row.saturating_sub(show - 1).min(total - show) };
    let lines: Vec<Line<'static>> = rows.into_iter().enumerate().skip(start).take(show).map(|(i, row)| {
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
    }).collect();
    (lines, ((prompt_w + cursor_col) as u16, (cursor_row - start) as u16))
}

fn draw_composer(frame: &mut Frame, area: Rect, rows: &[Line<'static>]) {
    let skip = rows.len().saturating_sub(area.height as usize);
    frame.render_widget(Paragraph::new(rows.iter().skip(skip).cloned().collect::<Vec<_>>()), area);
}

fn draw_footer_hint(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    let p = ui.palette;
    let mut spans = vec![Span::raw(" ")];
    if let Some(toast) = ui.active_toast() {
        spans.push(Span::styled(toast.to_string(), Style::default().fg(p.dim)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

const LINK_SEP: &str = " \t()[]{}<>`\"'、，。；：！？,;:（）「」『』《》【】|";

/// 扫已渲染的可见行，返回 `(起始列, 结束列, 目标)`；链接样式整段优先（可含空格），其余按 token / `[[笔记]]` 扫。
fn scan_md_links(line: &Line<'_>, palette: &Palette) -> Vec<(u16, u16, String)> {
    let mut out = Vec::new();
    let mut col = 0u16;
    for span in &line.spans {
        let w = span.content.chars().map(|c| UnicodeWidthChar::width(c).unwrap_or(0).max(1) as u16).sum::<u16>();
        let linked = span.style.add_modifier.contains(Modifier::UNDERLINED) && span.style.fg == Some(palette.mention);
        if let Some(t) = linked.then(|| md_target(&span.content)).flatten() {
            out.push((col, col + w, t));
        } else {
            out.extend(scan_plain(&span.content).into_iter().map(|(a, b, t)| (col + a, col + b, t)));
        }
        col += w;
    }
    out
}

fn scan_plain(text: &str) -> Vec<(u16, u16, String)> {
    let (mut cols, mut col) = (Vec::with_capacity(text.len() + 1), 0u16);
    for (i, ch) in text.char_indices() {
        cols.push((i, col));
        col += UnicodeWidthChar::width(ch).unwrap_or(0).max(1) as u16;
    }
    cols.push((text.len(), col));
    let at = |byte: usize| cols.iter().rev().find(|(b, _)| *b <= byte).map_or(col, |(_, c)| *c);

    let (mut out, mut masked, mut from) = (Vec::new(), Vec::new(), 0usize);
    while let Some(open) = text[from..].find("[[").map(|r| from + r) {
        let Some(close) = text[open + 2..].find("]]").map(|r| open + 4 + r) else { break };
        if close - open > 4 { out.push((at(open), at(close), text[open..close].to_string())); masked.push((open, close)); }
        from = close;
    }
    let hidden = |i: usize| masked.iter().any(|(a, b)| i >= *a && i < *b);
    let (mut start, mut buf) = (0usize, String::new());
    for (i, ch) in text.char_indices() {
        if !(ch.is_whitespace() || LINK_SEP.contains(ch) || hidden(i)) {
            if buf.is_empty() { start = i; }
            buf.push(ch);
            continue;
        }
        if let Some(t) = md_target(&buf) { out.push((at(start), at(i), t)); }
        buf.clear();
    }
    if let Some(t) = md_target(&buf) { out.push((at(start), at(text.len()), t)); }
    out.sort_by_key(|h| h.0);
    out
}

fn md_target(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if s.len() > 4 && s.starts_with("[[") && s.ends_with("]]") { return Some(s.to_string()); }
    let base = markdown::base_path(s);
    (base.len() > 3 && !base.contains("//") && base.to_ascii_lowercase().ends_with(".md")).then(|| base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_paths_link_spans_and_wiki_targets() {
        let palette = crate::theme::load();
        let line = Line::from(vec![Span::raw("见 "), Span::raw("docs/ARCHITECTURE.md"), Span::raw(" 与 [[A-Rumi-术语表]] 和 https://x/y.md")]);
        let hits = scan_md_links(&line, &palette);
        assert_eq!(hits.iter().map(|h| h.2.as_str()).collect::<Vec<_>>(), vec!["docs/ARCHITECTURE.md", "[[A-Rumi-术语表]]"]);
        assert_eq!((hits[0].0, hits[0].1), (3, 23));
        let link = Line::from(Span::styled("~/.rumi/notes/My Note.md", Style::default().fg(palette.mention).add_modifier(Modifier::UNDERLINED)));
        assert_eq!(scan_md_links(&link, &palette).first().map(|h| (h.0, h.2.clone())), Some((0, "~/.rumi/notes/My Note.md".to_string())));
    }

    #[test]
    fn caret_follows_input_cursor() {
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/".into());
        ui.input = "ab\n中c".into(); ui.cursor = 6; assert_eq!(composer_lines(&ui, 40).1, (4, 1));
        ui.input = "abcd".into(); ui.cursor = 4; assert_eq!(composer_lines(&ui, 4).1, (2, 2));
    }

    #[test]
    fn tool_groups_trail_the_assistant_reply() {
        let t = |n: &str| Entry::Tool { call_id: None, name: n.into(), hint: String::new(), done: true, is_err: false };
        let a = |x: &str| Entry::Assistant { text: x.into(), ts: "10:00:00".into() };
        let e = [Entry::User { text: "q".into(), ts: "09:59:00".into() }, t("shell"), t("shell"), a("一"), t("read"), a("二")];
        assert_eq!(tool_order(&e), [0, 3, 1, 5, 4]);
        assert_eq!(tool_order(&e[..3]), [0, 1]); assert_eq!(format_tool_group(&[("read", "", true, false)], &crate::theme::load(), false, None).spans[0].content, BODY_INDENT);
    }
}
