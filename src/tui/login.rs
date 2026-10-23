//! 登录屏。只画，不改登录逻辑。

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::theme::Palette;

use super::paint::{align_at, align_center, fit};
use super::{LoginPick, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &UiState) {
    let area = frame.area();
    let cols = area.width as usize;
    let shown = if ui.pick == LoginPick::Host {
        ui.host_name.as_str()
    } else {
        ui.login.as_str()
    };
    let at = if ui.pick == LoginPick::Host {
        shown.chars().count()
    } else {
        ui.login_cursor
    };
    let mut input = vec![Span::styled("❯ ", Style::default().fg(ui.palette.accent))];
    input.extend(cursor_spans(
        &ui.palette,
        shown,
        at,
        cols.saturating_sub(4).max(8),
    ));
    let input_w: usize = input
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let input_pad = cols.saturating_sub(input_w) / 2;
    let hint = if ui.busy {
        "连接中"
    } else {
        "↑↓ 选择    enter 进入"
    };
    let mut lines = vec![
        align_center(
            vec![Span::styled(
                "rumi",
                Style::default()
                    .fg(ui.palette.accent)
                    .add_modifier(Modifier::BOLD),
            )],
            cols,
        ),
        Line::from(""),
        align_center(input, cols),
        Line::from(""),
        align_at(
            login_choice(
                &ui.palette,
                ui.pick == LoginPick::Host,
                &format!("本机  {}", ui.host_name),
            ),
            input_pad,
        ),
        align_at(
            login_choice(&ui.palette, ui.pick == LoginPick::Custom, "自己取名"),
            input_pad,
        ),
        Line::from(""),
        align_center(
            vec![Span::styled(hint, Style::default().fg(ui.palette.dim))],
            cols,
        ),
    ];
    if !ui.toast.is_empty() {
        lines.push(align_center(
            vec![Span::styled(
                fit(&ui.toast, cols.saturating_sub(2)),
                Style::default().fg(ui.palette.err),
            )],
            cols,
        ));
    }
    let h = lines.len() as u16;
    let y = area.y
        + (area.height / 2)
            .saturating_sub(2)
            .min(area.height.saturating_sub(h));
    let rect = Rect {
        x: area.x,
        y,
        width: area.width,
        height: h.min(area.height.saturating_sub(y - area.y)),
    };
    frame.render_widget(Paragraph::new(lines), rect);
}

fn login_choice(palette: &Palette, on: bool, label: &str) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            if on { "● " } else { "○ " },
            Style::default().fg(if on { palette.online } else { palette.dim }),
        ),
        Span::styled(
            label.to_string(),
            Style::default().fg(if on { palette.accent } else { palette.dim }),
        ),
    ]
}

fn cursor_spans(palette: &Palette, text: &str, cursor: usize, max: usize) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let (start, end) = window(&chars, cursor, max.max(1));
    let mark = Style::default().bg(palette.accent).fg(palette.ink);
    let mut spans = Vec::new();
    if start > 0 {
        spans.push(Span::styled("‹", Style::default().fg(palette.dim)));
    }
    for (i, ch) in chars.iter().enumerate().take(end).skip(start) {
        if i == cursor {
            spans.push(Span::styled(ch.to_string(), mark));
        } else {
            spans.push(Span::raw(ch.to_string()));
        }
    }
    if cursor == chars.len() {
        spans.push(Span::styled(" ", mark));
    }
    if end < chars.len() {
        spans.push(Span::styled("›", Style::default().fg(palette.dim)));
    }
    spans
}

fn window(chars: &[char], cursor: usize, max: usize) -> (usize, usize) {
    if chars.len() <= max {
        return (0, chars.len());
    }
    let half = max / 2;
    let start = cursor
        .saturating_sub(half)
        .min(chars.len().saturating_sub(max));
    (start, (start + max).min(chars.len()))
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::super::frame::draw;
    use super::super::tests::{cell_x, sample};
    use super::super::{LoginPick, Screen};

    #[test]
    fn login_centers_arrow_and_choice() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.screen = Screen::Login;
        ui.host_name = "mbp".into();
        ui.pick = LoginPick::Host;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let arrow = cell_x(&term, "❯").unwrap();
        assert!(arrow > 24 && arrow < 40, "{arrow}");
        assert_eq!(cell_x(&term, "●"), Some(arrow));
        assert_eq!(cell_x(&term, "○"), Some(arrow));
        assert!(cell_x(&term, "mbp").is_some());
        assert!(cell_x(&term, "取").is_some());
    }
}
