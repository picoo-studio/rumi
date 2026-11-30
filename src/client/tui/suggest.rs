//! 补全菜单的样子。候选仍由上层决定。

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::paint::{clip_spans, fit, wrap_spans_hanging, PROMPT, SUGGEST_MAX_WIDTH};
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
    let hash = matches!(slot(&ui.input, ui.cursor), Some(Slot::Hash { .. }));
    let query = match slot(&ui.input, ui.cursor) {
        Some(Slot::At { typed, .. }) if at => typed,
        _ => String::new(),
    };
    let label_w = found
        .iter()
        .map(|h| UnicodeWidthStr::width(h.show.as_str()))
        .max()
        .unwrap_or(0);
    let hash_room = room.min(SUGGEST_MAX_WIDTH);
    found
        .iter()
        .enumerate()
        .skip(start)
        .take(show)
        .flat_map(|(i, h)| {
            let on = i == ui.comp_i;
            let color = if on {
                ui.palette.accent
            } else {
                ui.palette.dim
            };
            if hash {
                hash_hit_lines(h, label_w, indent, hash_room, color)
            } else {
                let mut spans = Vec::new();
                if indent > 0 {
                    spans.push(Span::raw(" ".repeat(indent)));
                }
                if at {
                    let name = h.show.trim_start_matches('@');
                    let label = device_target_label(ui, name);
                    spans.extend(mention_spans(&label, &query, color, room));
                } else {
                    spans.push(Span::styled(
                        fit(&aligned_hit(h, label_w), room),
                        Style::default().fg(color),
                    ));
                }
                vec![Line::from(spans)]
            }
        })
        .collect()
}

fn hash_hit_lines(
    hit: &Hit,
    label_w: usize,
    indent: usize,
    room: usize,
    color: Color,
) -> Vec<Line<'static>> {
    let style = Style::default().fg(color);
    let mut spans = Vec::new();
    if indent > 0 {
        spans.push(Span::raw(" ".repeat(indent)));
    }
    spans.push(Span::styled(hit.show.clone(), style));
    if !hit.hint.is_empty() {
        let gap = label_w.saturating_sub(UnicodeWidthStr::width(hit.show.as_str())) + 2;
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(hit.hint.clone(), style));
    }
    let width = indent.saturating_add(room).max(1);
    let hang = if hit.hint.is_empty() {
        indent
    } else {
        indent
            .saturating_add(label_w)
            .saturating_add(2)
            .min(width.saturating_sub(1))
    };
    wrap_spans_hanging(spans, width, hang)
        .into_iter()
        .map(Line::from)
        .collect()
}

fn device_target_label(ui: &UiState, target: &str) -> String {
    if !rumi_core::protocol::is_device_agent_target(target) {
        return target.to_string();
    }
    for seat in &ui.devices {
        let prefix = format!(
            "{}/",
            rumi_core::protocol::device_agent_target(&seat.name, &seat.device, "")
        );
        if let Some(agent) = target.strip_prefix(&prefix) {
            let roles = if seat.roles.is_empty() {
                String::new()
            } else {
                format!(" · roles {}", seat.roles.join(","))
            };
            return format!("{agent} · 设备 {} · {}{}", seat.device, seat.name, roles);
        }
    }
    let mut parts = target.split('/');
    let (owner, device, agent) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    format!("{agent} · 设备 {device} · {owner}")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::paint::span_width;

    fn dict_ui(input: &str, definition: &str) -> crate::client::tui::UiState {
        let mut ui = crate::client::tui::tests::sample();
        ui.dictionary = crate::client::tui::dictionary::Dictionary::parse(&format!(
            r#"
| 词条 | 定义 |
| --- | --- |
| 【银杏茶】 | {definition} |
"#
        ));
        ui.input = input.into();
        ui.cursor = input.chars().count();
        ui
    }

    #[test]
    fn hash_suggest_caps_width_and_wraps_long_definition() {
        let long = "这是一段用来确认补全列表会换行而不是撑满整行终端的虚构定义，内容足够长。";
        let ui = dict_ui("#", long);
        let cols = 200u16;
        let out = lines(&ui, cols);
        assert!(
            out.len() > 1,
            "定义过长时应换行：{} 行",
            out.len()
        );
        let indent = UnicodeWidthStr::width(PROMPT);
        let limit = indent + SUGGEST_MAX_WIDTH;
        for line in &out {
            let w = span_width(&line.spans);
            assert!(
                w <= limit,
                "补全行宽度 {w} 超过上限 {limit}：{:?}",
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref().to_string())
                    .collect::<Vec<_>>()
            );
            assert!(
                w <= cols as usize,
                "补全行宽度 {w} 超过终端 {cols}"
            );
        }
        let plain: String = out
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(plain.contains("#银杏茶"), "{plain}");
        assert!(plain.contains("虚构定义"), "{plain}");
    }
}
