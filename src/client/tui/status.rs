//! 在线行和底栏提示。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::paint::{align_right, fit};
use super::{hits, online_label, UiState};

#[allow(dead_code)] // 在线人数还没做，先不画。
pub(super) fn online(ui: &UiState, cols: usize) -> Line<'static> {
    align_right(
        vec![
            Span::styled("● ", Style::default().fg(ui.palette.online)),
            Span::styled(online_label(ui), Style::default().fg(ui.palette.dim)),
        ],
        cols,
    )
}

pub(super) fn hint(ui: &UiState, cols: usize) -> Line<'static> {
    if !ui.toast.is_empty() {
        if !ui.name.is_empty() && !ui.busy {
            let mut line = shortcuts(ui, cols, &[], &[]);
            let remaining = cols.saturating_sub(line.width() + 3);
            if remaining > 0 {
                line.spans.push(Span::styled(
                    format!(" · {}", fit(&ui.toast, remaining)),
                    Style::default().fg(ui.palette.dim),
                ));
            }
            return line;
        }
        return Line::from(Span::styled(
            format!(" {}", fit(&ui.toast, cols.saturating_sub(1))),
            Style::default().fg(ui.palette.dim),
        ));
    }
    let completing = !hits(ui).is_empty();
    let holding = !ui.images.is_empty();
    // 交互 lane 排队：逐条列出条目；拿不到原文时才退回计数。
    let queued: Vec<String> = if ui.queued_items.is_empty() {
        (ui.queued > 0)
            .then(|| format!("排队 {}", ui.queued))
            .into_iter()
            .collect()
    } else {
        ui.queued_items
            .iter()
            .map(|text| format!("排队 {}", fit(text, 24)))
            .collect()
    };
    let link = (ui.busy && !completing && !holding).then(|| {
        if ui.name.is_empty() {
            "连接中"
        } else {
            "重连中"
        }
    });
    // 放弃重连后底栏要一直挂着原因；只靠 toast 过几秒就没人知道为什么空了。
    let offline = (link.is_none() && ui.conn_error.is_some()).then_some("未连上 hub");
    let mut labels = Vec::new();
    for q in &queued {
        labels.push(q.as_str());
    }
    if let Some(l) = link {
        labels.push(l);
    }
    if let Some(l) = offline {
        labels.push(l);
    }
    let mut actions = Vec::new();
    if completing {
        actions.extend([("tab", "补全"), ("↑↓", "选择"), ("enter", "发送")]);
    } else if holding {
        actions.extend([("enter", "发送图片"), ("backspace", "移除")]);
    } else if ui.name.is_empty() && !ui.busy {
        actions.extend([("/name", "起名"), ("tab", "本机名")]);
    } else if link.is_none() {
        actions.extend([("/", "命令"), ("^o", "展开通知")]);
    }
    shortcuts(ui, cols, &labels, &actions)
}

pub(super) fn shortcuts(
    ui: &UiState,
    cols: usize,
    labels: &[&str],
    parts: &[(&str, &str)],
) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;
    let mut need_dot = false;
    for &text in labels {
        let w = UnicodeWidthStr::width(text);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            break;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        }
        spans.push(Span::styled(
            text.to_string(),
            Style::default().fg(ui.palette.dim),
        ));
        used += dot + w;
        need_dot = true;
    }
    for (key, desc) in parts {
        let piece = UnicodeWidthStr::width(*key) + 1 + UnicodeWidthStr::width(*desc);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + piece > cols {
            break;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default().fg(ui.palette.accent),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            (*desc).to_string(),
            Style::default().fg(ui.palette.dim),
        ));
        used += dot + piece;
        need_dot = true;
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_hint_omits_notice_shortcuts() {
        let mut ui = super::super::state::bare("mac");
        ui.notice_open.insert(1);
        ui.notice_focus = Some(1);

        assert_eq!(hint(&ui, 80).to_string(), " / 命令 · ^o 展开通知");
    }
}
