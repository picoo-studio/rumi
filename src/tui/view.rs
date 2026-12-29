//! Main TUI rendering: transcript (viewport-sliced cache), composer, and footer.

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

use super::app::{Entry, Group, LinkHit, UiState};
use super::detail;
use super::links::RenderLine;
use super::markdown::{self, wrap_lines};
use super::paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const INPUT_MAX_ROWS: usize = 6;
const BODY_INDENT: &str = "  ";

enum BlockRef { Cached(usize), Owned(Vec<RenderLine>) }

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
    let mut blocks: Vec<BlockRef> = Vec::new(); let mut total = 0usize;
    // 同一回合的多段回复合成一组（只首段带名字），流式续段沿用同一套。
    let mut groups = reply_groups(&ui.entries, ui.running);

    if ui.entries.is_empty() && !ui.running {
        let welcome = vec![Line::default(), Line::styled(format!("  rumi · {}", ui.model_name), Style::default().fg(ui.palette.dim))];
        total = welcome.len(); blocks.push(BlockRef::Owned(welcome.into_iter().map(RenderLine::from).collect()));
    } else {
        let p = ui.palette;
        let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));
        let mut inline_active_shown = false;
        let order = tool_order(&ui.entries);
        // 工具行要紧贴它承接的那段叙述：按渲染顺序找紧跟工具组的正文段，本段不补尾空行。
        for pair in order.windows(2) {
            if matches!(ui.entries[pair[1]], Entry::Tool { .. }) { groups[pair[0]].hug = matches!(ui.entries[pair[0]], Entry::Assistant { .. }); }
        }
        let tail_group = groups.last().copied().unwrap_or_default();

        for i in order {
            if let Entry::Tool { .. } = &ui.entries[i] {
                let mut end = i;
                let mut group = Vec::new();
                let mut has_active = false;
                while end < ui.entries.len() {
                    if let Entry::Tool { name, hint, done, is_err, ms, .. } = &ui.entries[end] {
                        has_active |= !*done;
                        group.push((name.as_str(), hint.as_str(), *done, *is_err, *ms));
                        end += 1;
                    } else { break; }
                }
                let show_tail = ui.running && end == ui.entries.len() && ui.streaming.is_empty();
                let trailing = (show_tail && !has_active).then(|| status_text(ui.active_tool.as_deref(), false, ui.active_since.map(|t| t.elapsed())));
                inline_active_shown |= show_tail;
                let line = format_tool_group(&group, &p, show_tail && has_active, trailing.as_deref());
                total += 2;
                blocks.push(BlockRef::Owned(vec![line.into(), RenderLine::default()]));
                continue;
            }
            let mark = groups.get(i).copied().unwrap_or_default();
            if cache.get(i, mark).is_none() {
                let block = match &ui.entries[i] {
                    Entry::User { text, ts } => {
                        let mut b = vec![RenderLine::from(Line::from(Span::styled(ts.clone(), Style::default().fg(p.dim))).right_aligned())];
                        // 一轮对话的第一句（用户提问）也用二档正文色：不再抢一档白粗的位置。
                        let bubble: Vec<Line<'static>> = wrap_lines(vec![Span::styled(text.clone(), Style::default().fg(p.body))], bubble_cap, 0).into_iter().map(Line::right_aligned).collect();
                        b.extend(wrapped_lines(bubble));
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Assistant { text, ts } => {
                        let mut b: Vec<RenderLine> = Vec::new();
                        // 合并组内只有首段带 `rumi 时间`，其余段直接接着写。
                        if !mark.grouped || mark.named {
                            b.push(Line::from(vec![
                                Span::styled("rumi", Style::default().fg(p.peer).add_modifier(Modifier::BOLD)),
                                Span::styled(format!("  {ts}"), Style::default().fg(p.dim)),
                            ]).into());
                        }
                        b.extend(render_assistant_body(ui, text, width));
                        // 紧跟工具行时不留空行（亲密性：工具行贴着它承接的那段叙述）。
                        if !mark.hug { b.push(RenderLine::default()); }
                        b
                    }
                    Entry::System { text } => {
                        let mut b = wrapped_lines(wrap_lines(vec![Span::raw(BODY_INDENT), Span::styled(text.clone(), Style::default().fg(p.dim))], width, BODY_INDENT.len()));
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Error { text } => {
                        let mut b = wrapped_lines(wrap_lines(vec![
                            Span::raw(BODY_INDENT),
                            Span::styled("✗ ", Style::default().fg(p.err)),
                            Span::styled(text.clone(), Style::default().fg(p.err)),
                        ], width, BODY_INDENT.len() + 2));
                        b.push(RenderLine::default());
                        b
                    }
                    Entry::Tool { .. } => unreachable!(),
                };
                cache.set(i, mark, block);
            }
            total += cache.get(i, mark).map_or(0, <[RenderLine]>::len);
            blocks.push(BlockRef::Cached(i));
        }

        if !ui.streaming.is_empty() {
            let split = stream_split_at(&ui.streaming);
            let stream_grouped = tail_group.grouped;
            if split < cache.stream_prefix_len || cache.stream_prefix_grouped != stream_grouped { cache.clear_stream(); }
            if split > cache.stream_prefix_len {
                let mut prefix = render_assistant_body(ui, &ui.streaming[..split], width);
                prefix.push(RenderLine::default());
                cache.stream_prefix_len = split;
                cache.stream_prefix_grouped = stream_grouped;
                cache.stream_prefix_lines = prefix;
            }
            let mut stream = Vec::with_capacity(1 + cache.stream_prefix_lines.len() + 8);
            if !stream_grouped { stream.push(Line::from(Span::styled("rumi", Style::default().fg(p.peer).add_modifier(Modifier::BOLD))).into()); }
            stream.extend(cache.stream_prefix_lines.iter().cloned());
            stream.extend(render_assistant_body(ui, &ui.streaming[cache.stream_prefix_len..], width));
            // 与已完成的助手消息一样，在正文和状态提示之间保留一个空行。
            if ui.running { stream.push(RenderLine::default()); }
            total += stream.len();
            blocks.push(BlockRef::Owned(stream));
        } else if cache.stream_prefix_len > 0 {
            cache.clear_stream();
        }
        if ui.running && !inline_active_shown {
            total += 1;
            let mut spans = vec![Span::raw(BODY_INDENT), tool_marker(false, &p)];
            spans.extend(spotlight_spans(&p, &status_text(ui.active_tool.as_deref(), !ui.streaming.is_empty(), ui.active_since.map(|t| t.elapsed()))));
            blocks.push(BlockRef::Owned(vec![Line::from(spans).into()]));
        }
    }

    let max_scroll = total.saturating_sub(view_h);
    ui.scroll_from_bottom = ui.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(ui.scroll_from_bottom); let bottom = top + view_h;
    let dim_style = Style::default().fg(ui.palette.dim);
    let body_area = Rect { width: area.width.saturating_sub(SCROLLBAR_RESERVE), ..area };
    let mut visible = Vec::with_capacity(view_h); let mut wrapped = Vec::with_capacity(view_h); let mut cursor = 0usize;
    for block in blocks {
        let slice: &[RenderLine] = match &block {
            BlockRef::Cached(idx) => {
                let mark = groups.get(*idx).copied().unwrap_or_default();
                cache.get(*idx, mark).unwrap_or(&[])
            }
            BlockRef::Owned(lines) => lines,
        };
        let end = cursor + slice.len();
        if end > top && cursor < bottom {
            let lo = top.saturating_sub(cursor);
            let hi = (bottom - cursor).min(slice.len());
            for line in &slice[lo..hi] {
                let mut row = line.line.clone();
                line_hits(line, &ui.palette, body_area, visible.len(), None, &mut ui.link_hits);
                if backdrop {
                    for span in &mut row.spans { span.style = dim_style; }
                }
                visible.push(row);
                wrapped.push(line.wrapped);
            }
        }
        cursor = end;
        if cursor >= bottom { break; }
    }
    ui.transcript_cache = cache;

    // 鼠标选中/复制都基于屏上这几行（含右对齐偏移与折行延续标记）。
    let running = ui.running;
    ui.select.observe(body_area, &visible, &wrapped, running);
    ui.select.paint(&mut visible, &ui.palette);
    frame.render_widget(Paragraph::new(visible), body_area);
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

fn status_text(active_tool: Option<&str>, streaming: bool, elapsed: Option<Duration>) -> String {
    match active_tool {
        // 长命令（如构建）期间把已跑秒数写出来，等的人至少知道在等什么、等多久。
        Some(t) => match elapsed.map(|d| d.as_secs()).filter(|s| *s >= 2) {
            Some(secs) => format!("正在 {t}（{secs}s）"),
            None => format!("正在 {t}"),
        },
        None if streaming => "正在回复…".into(),
        None => "正在思考中".into(),
    }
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
            _ => palette.dim,
        };
        match out.last_mut() {
            Some((c, s)) if *c == color => s.push(*ch),
            _ => out.push((color, ch.to_string())),
        }
    }
    out.into_iter().map(|(color, s)| Span::styled(s, Style::default().fg(color))).collect()
}

/// 同一回合里 rumi 的正文和工具行是连着的多段：出现 ≥2 段正文时并成一组，
/// 只首段带 `rumi 时间`，其余段（含中间的工具行）直接接着排（不再画连接线）。
/// `tail_running`：回合还在跑时，末尾那条已有正文的 run 立即按合并渲染（流式续段不闪标题）。
fn reply_groups(entries: &[Entry], tail_running: bool) -> Vec<Group> {
    let mut out = vec![Group::default(); entries.len()];
    let mut k = 0usize;
    while k < entries.len() {
        let is_part = |e: &Entry| matches!(e, Entry::Assistant { .. } | Entry::Tool { .. });
        if !is_part(&entries[k]) { k += 1; continue; }
        let start = k;
        while k < entries.len() && is_part(&entries[k]) { k += 1; }
        let texts = entries[start..k].iter().filter(|e| matches!(e, Entry::Assistant { .. })).count();
        let merged = texts >= 2 || (texts >= 1 && k == entries.len() && tail_running);
        if !merged { continue; }
        let mut head = true;
        for i in start..k {
            let text = matches!(entries[i], Entry::Assistant { .. });
            out[i] = Group { grouped: true, named: text && head, ..Default::default() };
            if text { head = false; }
        }
    }
    out
}

/// 工具行的一项：(名字, 参数摘要, 是否结束, 是否出错, 耗时毫秒)。
type ToolItem<'a> = (&'a str, &'a str, bool, bool, Option<u64>);

/// 很淡的竖条前缀：工具行是旁白，记号不能抢眼。
fn tool_marker(any_err: bool, palette: &Palette) -> Span<'static> {
    if any_err { Span::styled("✗ ", Style::default().fg(palette.err)) }
    else { Span::styled("▏ ", Style::default().fg(palette.dim).add_modifier(Modifier::DIM)) }
}

/// 耗时：不足 1s 写 ms，否则写 s（一位小数）。
fn took_text(ms: u64) -> String {
    if ms < 1000 { format!("{ms}ms") } else { format!("{:.1}s", ms as f64 / 1000.0) }
}

fn format_tool_group(group: &[ToolItem<'_>], palette: &Palette, inline_active: bool, trailing: Option<&str>) -> Line<'static> {
    let mut done: Vec<(&str, usize, usize)> = Vec::new();
    let (mut active_last, mut active_n, mut ms) = (None, 0usize, 0u64);
    for &(name, hint, is_done, is_err, took) in group {
        if is_done {
            ms += took.unwrap_or(0);
            if let Some(slot) = done.iter_mut().find(|(n, _, _)| *n == name) {
                slot.1 += 1; slot.2 += usize::from(is_err);
            } else { done.push((name, 1, usize::from(is_err))); }
        } else { active_n += 1; active_last = Some((name, hint)); }
    }

    let mut spans = vec![Span::raw(BODY_INDENT)];
    let total_done: usize = done.iter().map(|(_, c, _)| *c).sum();
    let any_err = done.iter().any(|(_, _, e)| *e > 0);
    // 出错的组整行提到正文色；健康的组留在三档灰。
    let fg = if any_err { palette.body } else { palette.dim };
    let mut started = false;
    if total_done > 0 {
        spans.push(tool_marker(any_err, palette)); started = true;
        for (idx, (name, count, errs)) in done.iter().enumerate() {
            if idx > 0 { spans.push(Span::styled(" · ", Style::default().fg(fg))); }
            spans.push(Span::styled((*name).to_string(), Style::default().fg(if *errs > 0 { palette.err } else { fg })));
            if *count > 1 { spans.push(Span::styled(format!("×{count}"), Style::default().fg(fg))); }
            if *errs > 0 { spans.push(Span::styled(format!("({errs}✗)"), Style::default().fg(palette.err))); }
        }
        if ms > 0 { spans.push(Span::styled(format!(" {}", took_text(ms)), Style::default().fg(fg))); }
    }

    let status = if inline_active { active_last.map(|(n, h)| (n, Some(h))) } else { trailing.map(|l| (l, None)) };
    if let Some((text, hint)) = status {
        if started { spans.push(Span::styled(" · ", Style::default().fg(fg))); } else { spans.push(tool_marker(false, palette)); }
        match hint {
            // 参数只在干活时看：真在跑那一瞬带出来，干完只留名字与计数。
            Some(hint) => {
                spans.extend(spotlight_spans(palette, &format!("正在 {text}")));
                if !hint.is_empty() { spans.push(Span::styled(format!("：{hint}"), Style::default().fg(palette.dim))); }
                if active_n > 1 { spans.push(Span::styled(format!(" 等 {active_n} 项"), Style::default().fg(palette.dim))); }
            }
            None => spans.push(Span::styled(text.to_string(), Style::default().fg(palette.dim))),
        }
    }
    Line::from(spans)
}

/// 折行结果 → RenderLine，除首行外都标成延续行（鼠标复制时接上不换行）。
fn wrapped_lines(lines: Vec<Line<'static>>) -> Vec<RenderLine> {
    lines.into_iter().enumerate().map(|(i, line)| {
        let mut row = RenderLine::from(line);
        row.wrapped = i > 0;
        row
    }).collect()
}

fn render_assistant_body(ui: &UiState, text: &str, width: usize) -> Vec<RenderLine> {
    let body_w = width.min(96).saturating_sub(BODY_INDENT.len()).max(12);
    let prefix = Span::raw(BODY_INDENT);
    markdown::render(ui, text, body_w).into_iter().map(|line| line.indent_span(prefix.clone())).collect()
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

pub(super) fn line_hits(line: &RenderLine, palette: &Palette, area: Rect, row: usize, base_dir: Option<&std::path::Path>, hits: &mut Vec<LinkHit>) {
    let shift = match line.line.alignment {
        Some(ratatui::layout::Alignment::Right) => area.width.saturating_sub(line.line.width() as u16),
        Some(ratatui::layout::Alignment::Center) => area.width.saturating_sub(line.line.width() as u16) / 2,
        _ => 0,
    };
    let bounds = |start: u16, end: u16| {
        let col = shift.saturating_add(start);
        let end = shift.saturating_add(end).min(area.width);
        (col < end).then_some((area.x + col, area.x + end))
    };
    let row = area.y + row as u16;
    for (start, end, url) in &line.web {
        if let Some((col, end)) = bounds(*start, *end) {
            hits.push(LinkHit { row, col, end, path: url.clone(), base_dir: None });
        }
    }
    for (start, end, path) in scan_md_links(&line.line, palette) {
        if !line.web.iter().any(|(a, b, _)| start < *b && end > *a) {
            if let Some((col, end)) = bounds(start, end) {
                hits.push(LinkHit { row, col, end, path: path.into(), base_dir: base_dir.map(std::path::Path::to_path_buf) });
            }
        }
    }
}

const LINK_SEP: &str = " \t()[]{}<>`\"'、，。；：！？,;:（）「」『』《》【】|";

/// 扫已渲染的可见行，返回 `(起始列, 结束列, 目标)`；链接样式整段优先（可含空格），其余按标准 `.md` 路径 token 扫。
pub(super) fn scan_md_links(line: &Line<'_>, palette: &Palette) -> Vec<(u16, u16, String)> {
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

    let (mut out, mut start, mut buf) = (Vec::new(), 0usize, String::new());
    for (i, ch) in text.char_indices() {
        if !(ch.is_whitespace() || LINK_SEP.contains(ch)) {
            if buf.is_empty() { start = i; }
            buf.push(ch);
            continue;
        }
        if let Some(t) = md_target(&buf) { out.push((at(start), at(i), t)); }
        buf.clear();
    }
    if let Some(t) = md_target(&buf) { out.push((at(start), at(text.len()), t)); }
    out
}

fn md_target(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
    let base = markdown::base_path(s);
    (base.len() > 3 && !base.contains("//") && base.to_ascii_lowercase().ends_with(".md")).then(|| base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_status_is_separated_and_distinguishes_thinking_and_tools() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.running = true;
        ui.streaming = "正在输出的正文".into();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..12).map(|y| {
            let mut row = String::new();
            let mut x = 0;
            while x < 58 {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                x += UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            row
        }).collect();
        let body = rows.iter().position(|row| row.contains("正在输出的正文")).unwrap();
        let status = rows.iter().position(|row| row.contains("正在回复…")).unwrap();
        assert_eq!(status, body + 2, "{rows:?}");
        assert!(rows[body + 1].trim().is_empty());
        assert_eq!(status_text(None, false, None), "正在思考中");
        assert_eq!(status_text(Some("read"), false, None), "正在 read");
        assert_eq!(status_text(Some("read"), true, None), "正在 read");
        assert_eq!(status_text(Some("shell"), false, Some(Duration::from_secs(9))), "正在 shell（9s）");
    }

    #[test]
    fn web_hits_follow_wrapped_labels_and_stay_inside_viewport() {
        let palette = crate::theme::load();
        let ui = UiState::new(palette, "tester".into(), ".".into());
        let url = "https://aide.example.test/?tenantCode=abc&sessionId=SES_42#detail";
        let lines = render_assistant_body(&ui, &format!("[自助餐用例整桌取消失败链接]({url})"), 14);
        assert!(lines.len() > 1);
        for (i, line) in lines.iter().enumerate() {
            let mut hits = Vec::new();
            line_hits(line, &palette, Rect::new(5, 3, 10, 4), i, None, &mut hits);
            let hit = hits.first().expect("each visible wrapped fragment links to the same URL");
            assert_eq!(hit.path.as_ref(), url);
            assert_eq!(hit.row, 3 + i as u16);
            assert!(hit.col >= 7 && hit.end <= 15);
        }
    }

    #[test]
    fn scans_paths_and_link_spans() {
        let palette = crate::theme::load();
        let line = Line::from(vec![Span::raw("见 "), Span::raw("docs/ARCHITECTURE.md"), Span::raw(" 与 ./archive/a.md 和 https://x/y.md")]);
        let hits = scan_md_links(&line, &palette);
        assert_eq!(hits.iter().map(|h| h.2.as_str()).collect::<Vec<_>>(), vec!["docs/ARCHITECTURE.md", "./archive/a.md"]);
        assert_eq!((hits[0].0, hits[0].1), (3, 23));
        let link = Line::from(Span::styled("docs/My Doc.md", Style::default().fg(palette.mention).add_modifier(Modifier::UNDERLINED)));
        assert_eq!(scan_md_links(&link, &palette).first().map(|h| (h.0, h.2.clone())), Some((0, "docs/My Doc.md".to_string())));
    }

    #[test]
    fn caret_follows_input_cursor() {
        let mut ui = UiState::new(crate::theme::load(), "m".into(), "/".into());
        ui.input = "ab\n中c".into(); ui.cursor = 6; assert_eq!(composer_lines(&ui, 40).1, (4, 1));
        ui.input = "abcd".into(); ui.cursor = 4; assert_eq!(composer_lines(&ui, 4).1, (2, 2));
    }

    fn screen_rows(ui: &mut UiState, w: u16, h: u16) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..h).map(|y| {
            let mut row = String::new();
            let mut x = 0;
            while x < w - 2 {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                x += UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            row.trim_end().to_string()
        }).collect()
    }

    #[test]
    fn multi_segment_reply_keeps_one_name_and_drops_the_bar() {
        let t = |n: &str| Entry::Tool { call_id: None, name: n.into(), hint: String::new(), done: true, is_err: false, ms: None };
        // 与真实历史一致的一回合：工具 → 正文 → 工具 → 正文（带工具行 hoist 后的实际顺序）。
        let entries = vec![
            Entry::User { text: "aide list".into(), ts: "20:42:52".into() },
            t("mcp"),
            Entry::Assistant { text: "已加载 aide 服务。".into(), ts: "20:42:54".into() },
            t("aide__list_sessions"),
            Entry::Assistant { text: "共有 82 个会话。".into(), ts: "20:42:56".into() },
        ];
        let groups = reply_groups(&entries, false);
        assert!(groups[1].grouped && groups[2].grouped && groups[2].named && groups[3].grouped && groups[4].grouped && !groups[4].named, "{groups:?}");
        assert!(!groups[0].grouped);

        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = entries;
        ui.scroll_from_bottom = 0;
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        assert_eq!(rows.iter().filter(|r| r.contains("rumi")).count(), 1, "{joined}");
        assert_eq!(rows.iter().filter(|r| r.contains("rumi")).count(), 1, "只首段带名字");
        assert!(!joined.contains("20:42:56"), "中间段不再带时间标题：{joined}");
        let first_body = rows.iter().position(|r| r.contains("已加载 aide 服务")).unwrap();
        let tool_a = rows.iter().position(|r| r.contains("mcp")).unwrap();
        let second_body = rows.iter().position(|r| r.contains("共有 82 个会话")).unwrap();
        let tool_b = rows.iter().position(|r| r.contains("aide__list_sessions")).unwrap();
        for row in [first_body, tool_a, second_body, tool_b] {
            assert!(rows[row].starts_with(BODY_INDENT), "{row}: {joined}");
        }
        assert!(!joined.contains('│'), "不再有连接线：{joined}");
        assert!(rows[rows.iter().position(|r| r.contains("rumi")).unwrap()].starts_with("rumi"), "{joined}");
        // 单段回复保持原样：有名字、无连接线。
        let single = vec![Entry::User { text: "q".into(), ts: "09:59:00".into() }, Entry::Assistant { text: "只有一段。".into(), ts: "10:00:00".into() }];
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = single;
        let joined = screen_rows(&mut ui, 60, 12).join("\n");
        assert!(joined.contains("rumi  10:00:00") && !joined.contains('│'), "{joined}");
    }

    #[test]
    fn running_turn_streams_the_next_segment_as_a_continuation() {
        let entries = vec![
            Entry::User { text: "q".into(), ts: "09:59:00".into() },
            Entry::Assistant { text: "第一段。".into(), ts: "10:00:00".into() },
            Entry::Tool { call_id: None, name: "shell".into(), hint: String::new(), done: true, is_err: false, ms: None },
        ];
        let mut ui = UiState::new(crate::theme::load(), "tester".into(), ".".into());
        ui.entries = entries;
        ui.running = true;
        ui.streaming = "第二段正在输出".into();
        let rows = screen_rows(&mut ui, 60, 16);
        let joined = rows.join("\n");
        assert_eq!(rows.iter().filter(|r| r.contains("rumi")).count(), 1, "{joined}");
        let streamed = rows.iter().position(|r| r.contains("第二段正在输出")).unwrap();
        assert!(rows[streamed].starts_with(BODY_INDENT), "{joined}");
    }

    #[test]
    fn tool_groups_trail_the_assistant_reply() {
        let t = |n: &str| Entry::Tool { call_id: None, name: n.into(), hint: String::new(), done: true, is_err: false, ms: None };
        let a = |x: &str| Entry::Assistant { text: x.into(), ts: "10:00:00".into() };
        let e = [Entry::User { text: "q".into(), ts: "09:59:00".into() }, t("shell"), t("shell"), a("一"), t("read"), a("二")];
        assert_eq!(tool_order(&e), [0, 3, 1, 5, 4]);
        assert_eq!(tool_order(&e[..3]), [0, 1]); assert_eq!(format_tool_group(&[("read", "", true, false, None)], &crate::theme::load(), false, None).spans[0].content, BODY_INDENT);
    }

    #[test]
    fn tool_rows_are_faint_but_failures_stand_out() {
        use ratatui::{backend::TestBackend, Terminal};
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        // 健康组：很淡的竖条 + 三档灰 + 无斜体；干完只留名字计数与耗时。
        let ok = format_tool_group(&[("shell", "ls", true, false, Some(800)), ("read", "", true, false, Some(200))], &p, false, None);
        let text: String = ok.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  ▏ shell · read 1.0s", "{text}");
        assert!(ok.spans.iter().all(|s| !s.style.add_modifier.contains(Modifier::ITALIC)), "不要斜体");
        let bar = ok.spans.iter().find(|s| s.content.starts_with('▏')).unwrap();
        assert_eq!(bar.style.fg, Some(p.dim));
        assert!(bar.style.add_modifier.contains(Modifier::DIM), "竖条要很淡");
        assert!(ok.spans.iter().all(|s| !s.content.contains("ls")), "完成后不再带参数");

        // 失败组：✗ 提亮整行到正文色，失败的名字用错误红。
        let bad = format_tool_group(&[("shell", "", true, false, Some(10)), ("edit", "", true, true, Some(20))], &p, false, None);
        assert!(bad.spans.iter().any(|s| s.content == "✗ "), "失败行的记号换成 ✗");
        assert_eq!(bad.spans.iter().find(|s| s.content == "edit").unwrap().style.fg, Some(p.err));
        assert_eq!(bad.spans.iter().find(|s| s.content == "shell").unwrap().style.fg, Some(p.body), "出错组里正常名字也提到正文色");

        // 正在跑的才带参数。
        let running = format_tool_group(&[("shell", "git status", false, false, None)], &p, true, None);
        let t: String = running.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(t.contains("正在 shell：git status"), "{t}");

        // 独立的「正在…」状态行：淡竖条、不斜体。
        let mut ui = UiState::new(p, "t".into(), ".".into());
        ui.running = true;
        ui.active_tool = Some("shell".into());
        let mut term = Terminal::new(TestBackend::new(40, 4)).unwrap();
        term.draw(|f| draw_transcript(f, f.area(), &mut ui, false)).unwrap();
        let buf = term.backend().buffer();
        let at = |ch: &str| (0..4u16).flat_map(|y| (0..40u16).map(move |x| (x, y))).find(|&(x, y)| buf[(x, y)].symbol() == ch);
        let (x, y) = at("正").expect("应有运行中的工具状态行");
        assert!(!buf[(x, y)].modifier.contains(Modifier::ITALIC), "状态行不斜体");
    }

    #[test]
    fn tool_row_hugs_the_sentence_it_carries() {
        let mut ui = UiState::new(crate::theme::load(), "t".into(), ".".into());
        ui.entries = vec![
            Entry::User { text: "q".into(), ts: "09:59:00".into() },
            Entry::Assistant { text: "先看一下。".into(), ts: "10:00:00".into() },
            Entry::Tool { call_id: None, name: "shell".into(), hint: String::new(), done: true, is_err: false, ms: None },
            Entry::Assistant { text: "看完了。".into(), ts: "10:00:05".into() },
        ];
        let rows = screen_rows(&mut ui, 60, 16);
        let i_tool = rows.iter().position(|r| r.contains("shell")).unwrap();
        assert_eq!(rows[i_tool - 1].trim(), "看完了。", "工具行紧贴它承接的那段：{rows:?}");
        assert!(rows[i_tool + 1].is_empty(), "工具行后面仍留空行：{rows:?}");
        let i_text = rows.iter().position(|r| r.contains("先看一下")).unwrap();
        assert!(rows[i_text + 1].is_empty(), "段与段之间仍留空行：{rows:?}");
    }

    #[test]
    fn user_question_sits_in_the_body_tier_like_the_answer() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut ui = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "m".into(), ".".into());
        let body = ui.palette.body;
        ui.entries = vec![
            Entry::User { text: "问句甲乙".into(), ts: "09:59:00".into() },
            Entry::Assistant { text: "答句丙丁".into(), ts: "10:00:00".into() },
        ];
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        terminal.draw(|frame| draw_transcript(frame, frame.area(), &mut ui, false)).unwrap();
        let buffer = terminal.backend().buffer();
        let fg_of = |ch: &str| (0..10u16).flat_map(|y| (0..60u16).map(move |x| (x, y)))
            .find(|&(x, y)| buffer[(x, y)].symbol() == ch).map(|(x, y)| buffer[(x, y)].fg);
        assert_eq!(fg_of("问"), Some(body), "用户那一句落二档正文色");
        assert_eq!(fg_of("答"), Some(body), "答复同样是二档正文色");
    }
}
