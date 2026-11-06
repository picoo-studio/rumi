//! 输入行：光标、占位、ghost。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::paint::PROMPT;
use super::{selected, UiState};

const INPUT_MAX_ROWS: usize = 6;

pub(super) fn lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    let mut rows = input_lines(ui, cols);
    for i in 0..ui.images.len() {
        let label = format!("[📷 clipboard-{}.png]", i + 1);
        let mut row = String::new();
        let mut width = 0;
        for ch in label.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if width + w > cols.max(1) && !row.is_empty() {
                rows.push(Line::styled(
                    std::mem::take(&mut row),
                    Style::default().fg(ui.palette.dim),
                ));
                width = 0;
            }
            row.push(ch);
            width += w;
        }
        rows.push(Line::styled(row, Style::default().fg(ui.palette.dim)));
    }
    rows
}

fn input_lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if ui.input.is_empty() {
        let hold = if ui.name.is_empty() && !ui.busy {
            "/name"
        } else {
            "说点什么"
        };
        return vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(hold, Style::default().fg(ui.palette.dim)),
        ])];
    }
    let (text, cursor) = super::attachments::display(&ui.input, ui.cursor);
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let ghost = if ui.cursor == ui.input.chars().count() {
        ghost_suffix(ui).unwrap_or_default()
    } else {
        String::new()
    };
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    let mut cursor_row = 0usize;
    let push_break = |rows: &mut Vec<Vec<Span<'static>>>, used: &mut usize| {
        if !rows.last().is_some_and(|r| r.is_empty()) {
            rows.push(Vec::new());
        }
        *used = 0;
    };
    for (i, ch) in chars.iter().enumerate() {
        if *ch == '\n' {
            if i == cursor {
                cursor_row = rows.len() - 1;
                rows.last_mut()
                    .unwrap()
                    .push(Span::styled(" ", cursor_style));
            }
            push_break(&mut rows, &mut used);
            if i == cursor {
                cursor_row = rows.len() - 1;
            }
            continue;
        }
        let w = UnicodeWidthChar::width(*ch).unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        if i == cursor {
            cursor_row = rows.len() - 1;
        }
        let style = if i == cursor {
            cursor_style
        } else {
            Style::default()
        };
        rows.last_mut()
            .unwrap()
            .push(Span::styled(ch.to_string(), style));
        used += w;
    }
    if cursor == chars.len() {
        if used + 1 > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        cursor_row = rows.len() - 1;
        rows.last_mut()
            .unwrap()
            .push(Span::styled(" ", cursor_style));
        used += 1;
        for ch in ghost.chars() {
            let w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            if used + w > room && used > 0 {
                push_break(&mut rows, &mut used);
            }
            rows.last_mut().unwrap().push(Span::styled(
                ch.to_string(),
                Style::default().fg(ui.palette.dim),
            ));
            used += w;
        }
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    let total = rows.len();
    let show = INPUT_MAX_ROWS.min(total);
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

fn ghost_suffix(ui: &UiState) -> Option<String> {
    let hit = selected(ui)?;
    if ui.cursor != hit.end {
        return None;
    }
    let typed: Vec<char> = ui
        .input
        .chars()
        .skip(hit.start)
        .take(hit.end - hit.start)
        .collect();
    let repl: Vec<char> = hit.replace.chars().collect();
    if !repl.starts_with(&typed) {
        return None;
    }
    let rest: String = repl[typed.len()..].iter().collect();
    let rest = rest.trim_end();
    if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::super::frame::draw;
    use super::super::tests::{cell_x, frame_text, sample};

    #[test]
    fn adjacent_image_references_render_as_two_tags_at_each_width() {
        for raw in [
            "\"/tmp/a.png\"\"/tmp/b.png\"",
            "'/tmp/a.png'/tmp/b.png",
            "/tmp/a.png /tmp/b.png",
            "/tmp/a.png\n/tmp/b.png",
        ] {
            let mut ui = sample();
            ui.input = raw.into();
            ui.cursor = ui.input.chars().count();
            for cols in [72, 22, 12] {
                let rows = super::lines(&ui, cols);
                let shown: String = rows
                    .iter()
                    .flat_map(|line| line.spans.iter().skip(1).map(|span| span.content.as_ref()))
                    .collect();
                assert_eq!(shown.matches("[📷 ").count(), 2, "{raw}: {shown}");
                assert!(shown.contains("[📷 a.png]"), "{shown}");
                assert!(shown.contains("[📷 b.png]"), "{shown}");
                assert!(!shown.contains("/tmp"), "{shown}");
                assert!(rows.iter().all(|line| line.width() <= cols), "{rows:?}");
            }
            assert_eq!(ui.input, raw);
        }
    }

    #[test]
    fn image_labels_render_without_paths_and_wrap_in_narrow_windows() {
        let mut ui = sample();
        ui.input = "看 '/tmp/private/中文 名称.png' /tmp/private/b.jpg".into();
        ui.cursor = ui.input.chars().count();
        for cols in [72, 22, 12] {
            let rows = super::lines(&ui, cols);
            let shown: String = rows
                .iter()
                .flat_map(|line| line.spans.iter().skip(1).map(|span| span.content.as_ref()))
                .collect();
            assert!(shown.contains("[📷 中文 名称.png]"), "{shown}");
            assert!(shown.contains("[📷 b.jpg]"), "{shown}");
            assert!(!shown.contains("private"), "{shown}");
            assert!(!shown.contains("/tmp"), "{shown}");
            assert!(rows.iter().all(|line| line.width() <= cols), "{rows:?}");
        }
        let rows = super::lines(&ui, 72);
        assert!(rows[0].to_string().contains("[📷 中文 名称.png]"));
        assert!(rows[0].to_string().contains("[📷 b.jpg]"));
    }

    #[test]
    fn clipboard_labels_show_each_filename_and_preserve_image_data() {
        let mut ui = sample();
        ui.images = vec![super::super::tests::image(); 2];
        let original = ui.images.clone();
        for cols in [72, 12] {
            let rows = super::lines(&ui, cols);
            assert!(rows.iter().all(|line| line.width() <= cols), "{rows:?}");
            let shown: String = rows.iter().map(ToString::to_string).collect();
            assert!(shown.contains("[📷 clipboard-1.png]"), "{shown}");
            assert!(shown.contains("[📷 clipboard-2.png]"), "{shown}");
        }
        assert_eq!(ui.images, original);
    }

    #[test]
    fn cursor_tracks_tag_boundaries_in_the_rendered_input() {
        let mut ui = sample();
        ui.input = "/tmp/private/截图.png 后".into();
        let tag_end = "/tmp/private/截图.png".chars().count();
        for (cursor, expected) in [(0, "["), (tag_end, " ")] {
            ui.cursor = cursor;
            let rows = super::lines(&ui, 72);
            let selected: Vec<_> = rows
                .iter()
                .flat_map(|line| &line.spans)
                .filter(|span| span.style.bg == Some(ui.palette.accent))
                .collect();
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].content, expected);
        }
    }

    #[test]
    fn input_wraps_instead_of_clipping() {
        let backend = TestBackend::new(22, 14);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        ui.input = format!("{}多行", "A".repeat(20));
        ui.cursor = ui.input.chars().count();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("AAAAAAAAAAAAAAAAAAAA"), "{text}");
        assert!(text.contains("多行"), "{text}");
        assert!(!text.contains('‹'), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        let top = lines.iter().position(|l| l.contains("AAAA")).unwrap();
        let bot = lines.iter().position(|l| l.contains("多行")).unwrap();
        assert!(bot > top, "top {top} bot {bot}\n{text}");
    }

    #[test]
    fn empty_input_shows_placeholder() {
        let backend = TestBackend::new(72, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert_eq!(cell_x(&term, "❯"), Some(0));
        let ph = cell_x(&term, "说").unwrap();
        assert!(ph < 6, "{ph}");
        let y = super::super::tests::cell_y(&term, "❯").unwrap();
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, y)].bg, ratatui::style::Color::Reset);
        assert_eq!(buf[(0, y - 1)].fg, ui.palette.rule);
        assert_eq!(buf[(0, y + 1)].fg, ui.palette.rule);
        assert_eq!(buf[(0, y - 1)].symbol(), "─");
        assert_eq!(buf[(buf.area.width - 1, y + 1)].symbol(), "─");
    }

    #[test]
    fn unnamed_placeholder_asks_for_a_name() {
        let backend = TestBackend::new(72, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.name.clear();
        ui.bubbles.clear();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("/name"), "{text}");
        assert!(text.contains("起名"), "{text}");
    }
}
