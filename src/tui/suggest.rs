//! 补全菜单的样子。候选仍由上层决定。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::paint::{clip_spans, fit, PROMPT};
use super::{hits, slot, Hit, Slot, UiState};

pub(super) fn lines(ui: &UiState, width: u16) -> Vec<Line<'static>> {
    let found = hits(ui);
    if found.is_empty() {
        return Vec::new();
    }
    let cols = width as usize;
    let indent = UnicodeWidthStr::width(PROMPT).min(cols);
    let room = cols.saturating_sub(indent).max(1);
    let show = 5.min(found.len());
    let start = ui
        .comp_i
        .saturating_sub(show - 1)
        .min(found.len().saturating_sub(show));
    let at = found.iter().all(|h| h.show.starts_with('@'));
    let query = match slot(&ui.input, ui.cursor) {
        Some(Slot::At { typed, .. }) if at => typed,
        _ => String::new(),
    };
    let label_w = found
        .iter()
        .map(|h| UnicodeWidthStr::width(h.show.as_str()))
        .max()
        .unwrap_or(0);
    found
        .iter()
        .enumerate()
        .skip(start)
        .take(show)
        .map(|(i, h)| {
            let on = i == ui.comp_i;
            let color = if on {
                ui.palette.accent
            } else {
                ui.palette.dim
            };
            let mut spans = Vec::new();
            if indent > 0 {
                spans.push(Span::raw(" ".repeat(indent)));
            }
            if at {
                spans.extend(mention_spans(
                    h.show.trim_start_matches('@'),
                    &query,
                    color,
                    room,
                ));
            } else {
                spans.push(Span::styled(
                    fit(&aligned_hit(h, label_w), room),
                    Style::default().fg(color),
                ));
            }
            Line::from(spans)
        })
        .collect()
}

fn aligned_hit(h: &Hit, label_w: usize) -> String {
    if h.hint.is_empty() {
        return h.show.clone();
    }
    let gap = label_w.saturating_sub(UnicodeWidthStr::width(h.show.as_str())) + 2;
    format!("{}{}{}", h.show, " ".repeat(gap), h.hint)
}

fn mention_spans(name: &str, query: &str, color: Color, room: usize) -> Vec<Span<'static>> {
    let style = Style::default().fg(color);
    let mut spans = vec![Span::styled("@", style)];
    let q = query.trim_start_matches('@');
    if !q.is_empty() {
        let lower = name.to_lowercase();
        let ql = q.to_lowercase();
        if let Some(at) = lower.find(&ql) {
            let end = at + ql.len();
            if name.is_char_boundary(at) && name.is_char_boundary(end) {
                if at > 0 {
                    spans.push(Span::styled(name[..at].to_string(), style));
                }
                spans.push(Span::styled(
                    name[at..end].to_string(),
                    style.add_modifier(Modifier::REVERSED),
                ));
                if end < name.len() {
                    spans.push(Span::styled(name[end..].to_string(), style));
                }
                return clip_spans(spans, room);
            }
        }
    }
    spans.push(Span::styled(name.to_string(), style));
    clip_spans(spans, room)
}
