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
                let name = h.show.trim_start_matches('@');
                let label = device_target_label(ui, name);
                spans.extend(mention_spans(&label, &query, color, room));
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

fn device_target_label(ui: &UiState, target: &str) -> String {
    if !crate::protocol::is_device_agent_target(target) {
        return target.to_string();
    }
    for seat in &ui.devices {
        let prefix = format!(
            "{}/",
            crate::protocol::device_agent_target(&seat.name, &seat.device, "")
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
    use crate::client::tui::{tests::sample, Backend, Device};

    #[test]
    fn device_agent_completion_labels_use_presence_and_keep_exact_targets() {
        let mut ui = sample();
        ui.devices = ["cloud orchard", "paper-harbor"]
            .into_iter()
            .map(|device| Device {
                name: "test-owner".into(),
                device: device.into(),
                ..Default::default()
            })
            .collect();
        let targets: Vec<_> = ui
            .devices
            .iter()
            .map(|seat| {
                crate::protocol::device_agent_target(&seat.name, &seat.device, "test-runner")
            })
            .collect();
        ui.backends = targets
            .iter()
            .map(|target| Backend {
                name: target.clone(),
                owner: "test-owner".into(),
                state: "online".into(),
                cwd: String::new(),
                context: String::new(),
            })
            .collect();
        for (index, target) in targets.iter().enumerate() {
            ui.input = format!("@{target}");
            ui.input.pop();
            ui.cursor = ui.input.chars().count();
            let candidates = hits(&ui);
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].replace, format!("@{target} "));
            let shown = lines(&ui, 120)
                .into_iter()
                .map(|line| line.to_string())
                .collect::<String>();
            assert!(shown.contains("test-runner"));
            assert!(
                shown.contains(&format!("设备 {}", ui.devices[index].device)),
                "{shown}"
            );
            super::super::complete_input(&mut ui);
            assert_eq!(ui.input, format!("@{target} "));
        }
        ui.devices.clear();
        assert!(device_target_label(&ui, &targets[1]).contains("paper-harbor"));
        assert_eq!(device_target_label(&ui, "plain-agent"), "plain-agent");
    }
}
