//! Main TUI rendering: transcript (with immutable-entry cache), composer, and footer.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

use super::app::{BadgeKind, Entry, StatusHit, UiState};
use super::detail;
use super::markdown::{self, wrap_lines};
use super::paint::{PROMPT, SCROLLBAR_RESERVE, scrollbar_always};

const INPUT_MAX_ROWS: usize = 6;
const BODY_INDENT: &str = "  ";
const BODY_INDENT_W: usize = 2;

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    let area = frame.area();
    let composer = composer_lines(ui, area.width.saturating_sub(2) as usize);
    let input_h = composer.len().clamp(1, INPUT_MAX_ROWS) as u16;

    let chunks = Layout::vertical([
        Constraint::Min(3),          // chat + optional right detail panel
        Constraint::Length(1),       // top rule
        Constraint::Length(input_h), // composer
        Constraint::Length(1),       // bottom rule
        Constraint::Length(1),       // concise hint bar
    ])
    .split(area);

    let (left_w, detail_area) = if ui.panel.is_open() && chunks[0].width >= detail::MIN_TOTAL_WIDTH
    {
        let pw = detail::panel_width(chunks[0].width);
        let lw = chunks[0].width.saturating_sub(pw);
        (
            lw,
            Some(Rect {
                x: chunks[0].x.saturating_add(lw),
                y: chunks[0].y,
                width: pw,
                height: chunks[0].height,
            }),
        )
    } else {
        (chunks[0].width, None)
    };

    let chat_area = Rect {
        width: left_w,
        ..chunks[0]
    };
    draw_transcript(frame, chat_area, ui, detail_area.is_some());
    if let Some(da) = detail_area {
        detail::draw(frame, da, ui);
    }

    draw_rule(frame, chunks[1], ui.palette);
    draw_composer(frame, chunks[2], &composer);
    draw_rule(frame, chunks[3], ui.palette);
    draw_footer_hint(frame, chunks[4], ui);
}

fn draw_rule(frame: &mut Frame, area: Rect, palette: Palette) {
    let line = Line::styled(
        "─".repeat(area.width as usize),
        Style::default().fg(palette.rule),
    );
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, ui: &mut UiState, backdrop: bool) {
    if area.is_empty() {
        return;
    }
    let content_w = area.width.saturating_sub(SCROLLBAR_RESERVE) as usize;
    let mut lines = build_transcript_lines(ui, content_w.max(12));
    if backdrop {
        lines = lines
            .into_iter()
            .map(|line| {
                Line::from(
                    line.spans
                        .into_iter()
                        .map(|s| Span::styled(s.content, Style::default().fg(ui.palette.dim)))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
    }
    let total = lines.len();
    let view_h = area.height as usize;
    let max_scroll = total.saturating_sub(view_h);
    let from_bottom = ui.scroll_from_bottom.min(max_scroll);
    let top = max_scroll.saturating_sub(from_bottom);
    let visible: Vec<Line<'static>> = lines.into_iter().skip(top).take(view_h).collect();

    let text_area = Rect {
        width: area.width.saturating_sub(SCROLLBAR_RESERVE),
        ..area
    };
    frame.render_widget(Paragraph::new(visible), text_area);
    scrollbar_always(frame, area, total, top, &ui.palette);
}

fn build_transcript_lines(ui: &mut UiState, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();

    if ui.entries.is_empty() && !ui.running {
        out.push(Line::default());
        out.push(Line::styled(
            format!("  rumi · {}", ui.model_name),
            Style::default().fg(ui.palette.dim),
        ));
        return out;
    }

    // Temporarily move cache out so immutable entries can borrow `ui` freely.
    let mut cache = std::mem::take(&mut ui.transcript_cache);
    cache.prepare(width);

    let p = &ui.palette;
    let bubble_cap = (width * 3 / 4).max(16).min(width.saturating_sub(2).max(16));
    let mut inline_active_shown = false;
    let mut i = 0;

    while i < ui.entries.len() {
        match &ui.entries[i] {
            Entry::User { text, ts } => {
                if let Some(cached) = cache.get(i) {
                    out.extend(cached.iter().cloned());
                } else {
                    let mut block = Vec::new();
                    block.push(
                        Line::from(Span::styled(ts.clone(), Style::default().fg(p.dim)))
                            .right_aligned(),
                    );
                    let wrapped = wrap_lines(
                        vec![Span::styled(
                            text.clone(),
                            Style::default().fg(p.self_corner),
                        )],
                        bubble_cap,
                        0,
                    );
                    for line in wrapped {
                        block.push(line.right_aligned());
                    }
                    block.push(Line::default());
                    out.extend(block.iter().cloned());
                    cache.set(i, block);
                }
                i += 1;
            }
            Entry::Assistant { text, ts } => {
                if let Some(cached) = cache.get(i) {
                    out.extend(cached.iter().cloned());
                } else {
                    let mut block = Vec::new();
                    block.push(Line::from(vec![
                        Span::styled(
                            "rumi".to_string(),
                            Style::default().fg(p.peer).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("  {ts}"), Style::default().fg(p.dim)),
                    ]));
                    block.extend(render_assistant_body(ui, text, width));
                    block.push(Line::default());
                    out.extend(block.iter().cloned());
                    cache.set(i, block);
                }
                i += 1;
            }
            Entry::Tool { .. } => {
                let mut end = i;
                let mut group: Vec<(&str, &str, bool, bool)> = Vec::new();
                let mut has_active = false;
                while end < ui.entries.len() {
                    if let Entry::Tool {
                        name,
                        hint,
                        done,
                        is_err,
                        ..
                    } = &ui.entries[end]
                    {
                        if !*done {
                            has_active = true;
                        }
                        group.push((name.as_str(), hint.as_str(), *done, *is_err));
                        end += 1;
                    } else {
                        break;
                    }
                }
                let is_tail = end == ui.entries.len();
                let show_tail_status = ui.running && is_tail && ui.streaming.is_empty();
                let inline_active = show_tail_status && has_active;
                let trailing_status = if show_tail_status && !has_active {
                    Some(match &ui.active_tool {
                        Some(tool) => format!("正在 {tool}"),
                        None => "正在思考中".to_string(),
                    })
                } else {
                    None
                };
                if show_tail_status {
                    inline_active_shown = true;
                }
                out.push(format_tool_group(
                    &group,
                    p,
                    inline_active,
                    trailing_status.as_deref(),
                ));
                i = end;
            }
            Entry::System(text) => {
                if let Some(cached) = cache.get(i) {
                    out.extend(cached.iter().cloned());
                } else {
                    let spans = vec![Span::styled(text.clone(), Style::default().fg(p.dim))];
                    let mut block = wrap_lines(spans, width, 2);
                    block.push(Line::default());
                    out.extend(block.iter().cloned());
                    cache.set(i, block);
                }
                i += 1;
            }
            Entry::Error(text) => {
                if let Some(cached) = cache.get(i) {
                    out.extend(cached.iter().cloned());
                } else {
                    let spans = vec![
                        Span::styled("✗ ".to_string(), Style::default().fg(p.err)),
                        Span::styled(text.clone(), Style::default().fg(p.err)),
                    ];
                    let mut block = wrap_lines(spans, width, 2);
                    block.push(Line::default());
                    out.extend(block.iter().cloned());
                    cache.set(i, block);
                }
                i += 1;
            }
        }
    }

    if !ui.streaming.is_empty() {
        out.push(Line::from(Span::styled(
            "rumi".to_string(),
            Style::default().fg(p.peer).add_modifier(Modifier::BOLD),
        )));
        out.extend(render_assistant_body(ui, &ui.streaming, width));
    }

    // Static left-aligned status line following the chat conversation.
    if ui.running && !inline_active_shown {
        let label = match &ui.active_tool {
            Some(tool) => format!("正在 {tool}"),
            None => "正在思考中".to_string(),
        };
        out.push(Line::from(vec![
            Span::styled("· ", Style::default().fg(p.dim)),
            Span::styled(label, Style::default().fg(p.mist)),
        ]));
    }

    ui.transcript_cache = cache;
    out
}

fn format_tool_group(
    group: &[(&str, &str, bool, bool)],
    palette: &Palette,
    inline_active: bool,
    trailing_status: Option<&str>,
) -> Line<'static> {
    let mut done_counts: Vec<(&str, usize, usize)> = Vec::new();
    let mut last_done_hint = "";
    let mut active_last: Option<(&str, &str)> = None;
    let mut active_count = 0usize;

    for &(name, hint, done, is_err) in group {
        if done {
            last_done_hint = hint;
            if let Some(slot) = done_counts.iter_mut().find(|(n, _, _)| *n == name) {
                slot.1 += 1;
                if is_err {
                    slot.2 += 1;
                }
            } else {
                done_counts.push((name, 1, usize::from(is_err)));
            }
        } else {
            active_count += 1;
            active_last = Some((name, hint));
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let total_done: usize = done_counts.iter().map(|(_, c, _)| *c).sum();

    if total_done > 0 {
        let any_err = done_counts.iter().any(|(_, _, e)| *e > 0);
        let glyph = if any_err { "✗ " } else { "· " };
        let color = if any_err { palette.err } else { palette.dim };
        spans.push(Span::styled(glyph, Style::default().fg(color)));

        if total_done == 1 && !inline_active && trailing_status.is_none() {
            let (name, _, errs) = done_counts[0];
            spans.push(Span::styled(
                name.to_string(),
                Style::default().fg(if errs > 0 { palette.err } else { palette.gold }),
            ));
            if !last_done_hint.is_empty() {
                spans.push(Span::styled(
                    format!(" {last_done_hint}"),
                    Style::default().fg(palette.dim),
                ));
            }
        } else {
            for (idx, (name, count, errs)) in done_counts.iter().enumerate() {
                if idx > 0 {
                    spans.push(Span::styled(" · ", Style::default().fg(palette.dim)));
                }
                let name_color = if *errs > 0 { palette.err } else { palette.dim };
                spans.push(Span::styled(
                    (*name).to_string(),
                    Style::default().fg(name_color),
                ));
                if *count > 1 {
                    spans.push(Span::styled(
                        format!("×{count}"),
                        Style::default().fg(palette.dim),
                    ));
                }
                if *errs > 0 {
                    spans.push(Span::styled(
                        format!("({errs}✗)"),
                        Style::default().fg(palette.err),
                    ));
                }
            }
        }
    }

    let status_label = if inline_active {
        active_last.map(|(name, hint)| {
            let label = if hint.is_empty() {
                format!("正在 {name}")
            } else {
                format!("正在 {name} {hint}")
            };
            if active_count > 1 {
                format!("{label} 等 {active_count} 项")
            } else {
                label
            }
        })
    } else {
        trailing_status.map(str::to_string)
    };

    if let Some(label) = status_label {
        if spans.is_empty() {
            spans.push(Span::styled("· ", Style::default().fg(palette.dim)));
        } else {
            spans.push(Span::styled(" · ", Style::default().fg(palette.dim)));
        }
        spans.push(Span::styled(label, Style::default().fg(palette.mist)));
    }

    Line::from(spans)
}

fn render_assistant_body(ui: &UiState, text: &str, width: usize) -> Vec<Line<'static>> {
    let body_w = width.min(96).saturating_sub(BODY_INDENT_W).max(12);
    markdown::render(ui, text, body_w)
        .into_iter()
        .map(|line| {
            if line.spans.is_empty() {
                line
            } else {
                let mut spans = Vec::with_capacity(line.spans.len() + 1);
                spans.push(Span::raw(BODY_INDENT));
                spans.extend(line.spans);
                Line::from(spans)
            }
        })
        .collect()
}

fn composer_lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    // Matches `main:src/client/tui/composer.rs` block cursor, placeholder, and wrapping.
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        let hold = if ui.running { "生成中" } else { "说点什么" };
        return vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(hold.to_string(), Style::default().fg(ui.palette.dim)),
        ])];
    }

    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    let mut cursor_row = 0usize;
    let push_break = |rows: &mut Vec<Vec<Span<'static>>>, used: &mut usize| {
        if !rows.last().is_some_and(|r| r.is_empty()) {
            rows.push(Vec::new());
        }
        *used = 0;
    };

    for (idx, ch) in ui.input.char_indices() {
        if ch == '\n' {
            if idx == ui.cursor {
                cursor_row = rows.len() - 1;
                rows.last_mut()
                    .unwrap()
                    .push(Span::styled(" ", cursor_style));
            }
            rows.push(Vec::new());
            used = 0;
            continue;
        }
        let w = ch.width().unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        if idx == ui.cursor {
            cursor_row = rows.len() - 1;
        }
        let style = if idx == ui.cursor {
            cursor_style
        } else {
            Style::default()
        };
        rows.last_mut()
            .unwrap()
            .push(Span::styled(ch.to_string(), style));
        used += w;
    }
    if ui.cursor == ui.input.len() {
        if used + 1 > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        cursor_row = rows.len() - 1;
        rows.last_mut()
            .unwrap()
            .push(Span::styled(" ", cursor_style));
    }

    let total = rows.len();
    let show = INPUT_MAX_ROWS.max(1).min(total);
    let start = if total <= show {
        0
    } else {
        cursor_row
            .saturating_sub(show - 1)
            .min(total.saturating_sub(show))
    };
    rows.into_iter()
        .enumerate()
        .skip(start)
        .take(show)
        .map(|(i, row)| {
            let mut spans = Vec::new();
            if i == 0 {
                spans.push(Span::styled(PROMPT, Style::default().fg(ui.palette.accent)));
            } else if i == start && start > 0 {
                let mark = "↑";
                let gap = prompt_w.saturating_sub(UnicodeWidthStr::width(mark));
                spans.push(Span::styled(
                    format!("{mark}{}", " ".repeat(gap)),
                    Style::default().fg(ui.palette.dim),
                ));
            } else {
                spans.push(Span::raw(" ".repeat(prompt_w)));
            }
            spans.extend(row);
            Line::from(spans)
        })
        .collect()
}

fn draw_composer(frame: &mut Frame, area: Rect, rows: &[Line<'static>]) {
    let view_h = area.height as usize;
    let skip = rows.len().saturating_sub(view_h);
    let visible: Vec<Line<'static>> = rows.iter().skip(skip).cloned().collect();
    frame.render_widget(Paragraph::new(visible), area);
}

fn draw_footer_hint(frame: &mut Frame, area: Rect, ui: &mut UiState) {
    ui.status_hits.clear();
    let p = ui.palette;
    let cols = area.width as usize;
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;
    let mut need_dot = false;

    let mut push_pair = |key: &str, desc: &str| {
        let w = UnicodeWidthStr::width(key) + 1 + UnicodeWidthStr::width(desc);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            return;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(p.dim)));
        }
        spans.push(Span::styled(key.to_string(), Style::default().fg(p.accent)));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(desc.to_string(), Style::default().fg(p.dim)));
        used += dot + w;
        need_dot = true;
    };

    if let Some(toast) = ui.active_toast() {
        spans.push(Span::styled(toast.to_string(), Style::default().fg(p.dim)));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }

    push_pair("/", "命令");

    let (decision, active, notes_count) = ui.footer_counts();

    let mut push_badge = |text: String, style: Style, kind: BadgeKind| {
        let w = UnicodeWidthStr::width(text.as_str());
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            return;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(p.dim)));
        }
        let col = (used + dot) as u16;
        spans.push(Span::styled(text, style));
        ui.status_hits.push(StatusHit {
            x: area.x.saturating_add(col),
            y: area.y,
            w: w as u16,
            kind,
        });
        used += dot + w;
        need_dot = true;
    };

    if decision > 0 {
        push_badge(
            format!("等你决定 {decision}"),
            Style::default().fg(p.gold).add_modifier(Modifier::BOLD),
            BadgeKind::Tasks,
        );
    }
    if active > 0 {
        push_badge(
            format!("在办 {active}"),
            Style::default().fg(p.summary),
            BadgeKind::Tasks,
        );
    }
    if notes_count > 0 {
        push_badge(
            format!("笔记 {notes_count}"),
            Style::default().fg(p.dim),
            BadgeKind::Notes,
        );
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}
