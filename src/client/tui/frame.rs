//! 拼装。上对话，下底栏。改比例才动这里。

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::paint::{fit, scrollbar, span_width, PROMPT};
use super::{composer, status, suggest, sync_comp, tasks, term_links, transcript, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    term_links::expire_confirmation(ui);
    ui.term_links.hits.clear();
    ui.progress.hits.clear();
    sync_comp(ui);
    let area = frame.area();
    let foot = footer(ui, area.width);
    let foot_h = (foot.len() as u16).clamp(1, area.height.max(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(foot_h)])
        .split(area);
    let Some(work) = tasks::layout(frame, ui, chunks[0]) else {
        frame.render_widget(Paragraph::new(foot), chunks[1]);
        return;
    };
    let pool_area = Rect {
        y: work.y,
        height: work.height.min(1),
        width: work.width.saturating_sub(1),
        ..work
    };
    frame.render_widget(
        Paragraph::new(super::activity::pool_line(ui, pool_area.width)),
        pool_area,
    );
    let work = Rect {
        y: work.y + work.height.min(2),
        height: work.height.saturating_sub(2),
        ..work
    };
    let scrollbar_area = work;
    let work = Rect {
        width: work.width.saturating_sub(1),
        ..work
    };
    let (mut lines, marks, replies, names, active) = transcript::lines(ui, work.width);
    term_links::append_cards(ui, &mut lines, work.width as usize);
    term_links::reveal_focus(ui, lines.len(), work.height as usize);
    if ui.follow {
        ui.scroll = 0;
    }
    let mut height = work.height as usize;
    let mut pinned;
    let mut start;
    let mut hidden_count;
    loop {
        let scroll = ui.scroll.min(lines.len().saturating_sub(height));
        start = lines.len().saturating_sub(height + scroll);
        let mut hidden = Vec::new();
        for mark in active.iter().rev() {
            if (mark.line < start || mark.line >= start + height)
                && !hidden
                    .iter()
                    .any(|m: &&transcript::ActiveMark| m.name == mark.name)
            {
                hidden.push(mark);
            }
        }
        hidden.reverse();
        hidden_count = hidden.len();
        pinned = active_lines(ui, &hidden, work.width);
        pinned.truncate(work.height as usize);
        let next_height = work.height as usize - pinned.len();
        if next_height == height {
            ui.scroll = scroll;
            break;
        }
        height = next_height;
    }
    if hidden_count <= 1 {
        ui.active_expanded = false;
    }
    let transcript_area = Rect {
        height: height as u16,
        ..work
    };
    let pinned_area = Rect {
        y: work.y + height as u16,
        height: pinned.len() as u16,
        ..work
    };
    ui.active_toggle = (!pinned.is_empty() && hidden_count > 1).then_some(Rect {
        height: 1,
        ..pinned_area
    });
    ui.view_h = transcript_area.height;
    ui.transcript_origin = (transcript_area.x, transcript_area.y);
    ui.transcript_size = (transcript_area.width, transcript_area.height);
    ui.ask_marks = marks
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::AskHit {
                x: work.x.saturating_add(m.col),
                y: work.y.saturating_add((m.line - start) as u16),
                w: m.w,
                text: m.text,
            })
        })
        .collect();
    ui.reply_marks = replies
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::ReplyHit {
                x: work.x.saturating_add(m.col),
                y: work.y.saturating_add((m.line - start) as u16),
                w: m.w,
                text: m.text,
            })
        })
        .collect();
    ui.name_marks = names
        .into_iter()
        .filter_map(|m| {
            if m.line < start || m.line >= start + height {
                return None;
            }
            Some(super::NameHit {
                x: work.x.saturating_add(m.col),
                y: work.y.saturating_add((m.line - start) as u16),
                w: m.w,
                name: m.name,
            })
        })
        .collect();

    term_links::publish_hits(ui, start, height, (work.x, work.y));
    let content_length = lines.len();
    let window: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    ui.selectable_lines = window
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        })
        .collect();
    let window = window
        .into_iter()
        .enumerate()
        .map(|(line, line_content)| highlight_selection(ui, line, line_content))
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(window), transcript_area);
    frame.render_widget(Paragraph::new(pinned), pinned_area);
    scrollbar(
        frame,
        Rect {
            height: height as u16,
            ..scrollbar_area
        },
        content_length,
        start,
        &ui.palette,
    );
    frame.render_widget(Paragraph::new(foot), chunks[1]);
    super::progress::draw_status(
        frame,
        ui,
        Rect {
            height: 1,
            ..chunks[1]
        },
    );
    term_links::draw_drawer(frame, ui);
    super::progress::draw_drawer(frame, ui);
}

fn active_lines(
    ui: &UiState,
    hidden: &[&transcript::ActiveMark],
    width: u16,
) -> Vec<Line<'static>> {
    let indent = UnicodeWidthStr::width(PROMPT).saturating_sub(1);
    let style = Style::default().fg(ui.palette.self_corner);
    let cols = width as usize;
    let mut header = Vec::new();
    if indent > 0 {
        header.push(Span::raw(" ".repeat(indent)));
    }
    let summary = match hidden {
        [] => None,
        [mark] => Some(mark.text.clone()),
        _ => Some(format!(
            "{} {} 人正在执行 · {}",
            if ui.active_expanded { "▼" } else { "▶" },
            hidden.len(),
            if ui.active_expanded {
                "收起".to_string()
            } else {
                hidden
                    .iter()
                    .map(|m| m.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            }
        )),
    };
    if let Some(summary) = summary {
        let remaining = cols.saturating_sub(span_width(&header));
        if remaining > 0 {
            header.push(Span::styled(fit(&summary, remaining), style));
        }
    }
    let mut rows = vec![Line::from(super::paint::clip_spans(header, cols))];
    if hidden.len() > 1 && ui.active_expanded {
        rows.extend(hidden.iter().map(|mark| {
            let mut spans = Vec::new();
            if indent > 0 {
                spans.push(Span::raw(" ".repeat(indent)));
            }
            spans.push(Span::styled(
                fit(&mark.text, cols.saturating_sub(indent).max(1)),
                style,
            ));
            Line::from(spans)
        }));
    }
    rows
}

pub(super) fn click_active(ui: &mut UiState, x: u16, y: u16) -> bool {
    if ui
        .active_toggle
        .is_some_and(|area| area.contains((x, y).into()))
    {
        ui.active_expanded = !ui.active_expanded;
        true
    } else {
        false
    }
}

pub(super) fn in_transcript(ui: &UiState, x: u16, y: u16) -> bool {
    let (ox, oy) = ui.transcript_origin;
    let (width, height) = ui.transcript_size;
    x >= ox && x < ox.saturating_add(width) && y >= oy && y < oy.saturating_add(height)
}

pub(super) fn selected_text(ui: &UiState, start: (u16, u16), end: (u16, u16)) -> Option<String> {
    if !in_transcript(ui, start.0, start.1) || !in_transcript(ui, end.0, end.1) {
        return None;
    }
    let (ox, oy) = ui.transcript_origin;
    let (width, _) = ui.transcript_size;
    let (mut first, mut last) = (start, end);
    if (last.1, last.0) < (first.1, first.0) {
        std::mem::swap(&mut first, &mut last);
    }
    let start_line = first.1.saturating_sub(oy) as usize;
    let end_line = last.1.saturating_sub(oy) as usize;
    let mut result = String::new();
    for line_index in start_line..=end_line {
        let line = ui.selectable_lines.get(line_index)?;
        let from = if line_index == start_line {
            first.0.saturating_sub(ox) as usize
        } else {
            0
        };
        let to = if line_index == end_line {
            last.0.saturating_sub(ox) as usize
        } else {
            width as usize
        };
        result.push_str(&slice_by_columns(line, from, to));
        if line_index != end_line {
            result.push('\n');
        }
    }
    Some(result.trim_end().to_string())
}

fn slice_by_columns(text: &str, from: usize, to: usize) -> String {
    let mut result = String::new();
    let mut column = 0;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        let next = column + width;
        if next > from && column < to {
            result.push(ch);
        }
        column = next;
        if column >= to {
            break;
        }
    }
    result
}

pub(super) fn highlight_selection<'a>(
    ui: &UiState,
    line_index: usize,
    mut line: Line<'a>,
) -> Line<'a> {
    let Some((start, end)) = ui.selection_anchor.zip(ui.selection_end) else {
        return line;
    };
    let (ox, oy) = ui.transcript_origin;
    let (mut first, mut last) = (start, end);
    if (last.1, last.0) < (first.1, first.0) {
        std::mem::swap(&mut first, &mut last);
    }
    let row = oy.saturating_add(line_index as u16);
    if row < first.1 || row > last.1 {
        return line;
    }
    let from = if row == first.1 {
        first.0.saturating_sub(ox) as usize
    } else {
        0
    };
    let to = if row == last.1 {
        last.0.saturating_sub(ox) as usize
    } else {
        ui.transcript_size.0 as usize
    }
    .min(ui.transcript_size.0 as usize);
    let selection_style = if ui.palette.accent == Color::Reset {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().fg(ui.palette.ink).bg(ui.palette.accent)
    };
    let mut column = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        for ch in span.content.chars() {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            let selected = column < to && column + width > from;
            column += width;
            spans.push(if selected {
                Span::styled(ch.to_string(), span.style.patch(selection_style))
            } else {
                Span::styled(ch.to_string(), span.style)
            });
        }
    }
    if to > from && column < to {
        let padding = from.saturating_sub(column);
        if padding > 0 {
            spans.push(Span::raw(" ".repeat(padding)));
        }
        spans.push(Span::styled(
            " ".repeat(to - column.max(from)),
            selection_style,
        ));
    }
    line.spans = spans;
    line
}

fn footer(ui: &UiState, width: u16) -> Vec<Line<'static>> {
    let cols = width as usize;
    if ui.tasks.page == tasks::Page::Tasks {
        let mut lines = Vec::new();
        if term_links::confirmation_pending(ui) {
            lines.extend(term_links::banner_line(ui, cols));
        }
        lines.push(status::hint(ui, cols));
        return lines;
    }
    let rule = Line::from(Span::styled(
        "─".repeat(cols),
        Style::default().fg(ui.palette.rule),
    ));
    // 在线人数还没做，先不画。恢复时换回 status::online。
    // let mut lines = vec![status::online(ui, cols)];
    let mut lines = Vec::new();
    if super::progress::enabled(ui) {
        lines.push(Line::from(""));
    }
    let suggest = suggest::lines(ui, width);
    if !suggest.is_empty() {
        lines.push(Line::from(""));
        lines.extend(suggest);
    }
    if let Some(banner) = term_links::banner_line(ui, cols) {
        let mut spans = vec![Span::styled("─ ", Style::default().fg(ui.palette.rule))];
        spans.extend(banner.spans);
        let padding = cols.saturating_sub(span_width(&spans));
        spans.push(Span::styled(
            "─".repeat(padding),
            Style::default().fg(ui.palette.rule),
        ));
        lines.push(Line::from(super::paint::clip_spans(spans, cols)));
    } else {
        lines.push(rule.clone());
    }
    lines.extend(composer::lines(ui, cols));
    lines.push(rule);
    lines.push(status::hint(ui, cols));
    lines
}

#[cfg(test)]
mod tests {
    use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;
    use ratatui::Terminal;
    use unicode_width::UnicodeWidthStr;

    use super::super::paint::PROMPT;
    use super::super::tests::{cell_x, cell_y, frame_text, sample};
    use super::super::transcript::SPIN;
    use super::super::{handle_key, Bubble, InputHist, Kind, View};
    use super::draw;
    use crate::protocol::{hhmm, Phase, Scope};

    fn add_history(ui: &mut super::UiState) {
        let mut bubble = ui.bubbles[0].clone();
        bubble.text = "历史消息\n".repeat(30);
        ui.bubbles.push(bubble);
    }

    #[test]
    fn selection_preserves_line_style_and_selects_whole_wide_characters() {
        let mut ui = sample();
        ui.transcript_origin = (4, 3);
        ui.transcript_size = (10, 2);
        ui.selection_anchor = Some((5, 3));
        ui.selection_end = Some((7, 3));
        ui.selectable_lines = vec!["中文abc".into()];
        let line = Line::from("中文abc")
            .style(ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::BOLD));
        let highlighted = super::highlight_selection(&ui, 0, line.clone());
        assert_eq!(highlighted.style, line.style);
        assert_eq!(highlighted.spans[0].style.bg, Some(ui.palette.accent));
        assert_eq!(highlighted.spans[1].style.bg, Some(ui.palette.accent));
        assert_eq!(highlighted.spans[2].style.bg, None);
        assert_eq!(
            super::selected_text(&ui, (5, 3), (7, 3)).as_deref(),
            Some("中文")
        );
        ui.selection_anchor = None;
        ui.selection_end = None;
        assert_eq!(super::highlight_selection(&ui, 0, line.clone()), line);
    }

    #[test]
    fn selection_terminal_backend_emits_background_or_no_color_reverse() {
        use crate::client::theme::{ColorLevel, Palette, ThemeKind};
        use ratatui::backend::{Backend, CrosstermBackend};
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};

        for level in [ColorLevel::TrueColor, ColorLevel::None] {
            let mut ui = sample();
            ui.palette = Palette::resolve(ThemeKind::Color, level);
            ui.transcript_origin = (0, 0);
            ui.transcript_size = (8, 1);
            ui.selection_anchor = Some((1, 0));
            ui.selection_end = Some((6, 0));
            for selected in [true, false] {
                if !selected {
                    ui.selection_anchor = None;
                    ui.selection_end = None;
                }
                let area = Rect::new(0, 0, 8, 1);
                let mut buffer = Buffer::empty(area);
                Paragraph::new(super::highlight_selection(&ui, 0, Line::from("abc")))
                    .render(area, &mut buffer);
                let mut output = Vec::new();
                let mut backend = CrosstermBackend::new(&mut output);
                backend
                    .draw((0..8).map(|x| (x, 0, &buffer[(x, 0)])))
                    .unwrap();
                backend.flush().unwrap();
                let output = String::from_utf8(output).unwrap();
                let expected_background = match ui.palette.accent {
                    ratatui::style::Color::Rgb(r, g, b) => format!("48;2;{r};{g};{b}"),
                    ratatui::style::Color::Reset if level == ColorLevel::None => "48;2;".into(),
                    color => panic!("unexpected selection color: {color:?}"),
                };
                assert_eq!(
                    output.contains(&expected_background),
                    selected && level == ColorLevel::TrueColor
                );
                assert_eq!(
                    output.contains("\x1b[7m"),
                    selected && level == ColorLevel::None
                );
                if level == ColorLevel::None {
                    assert!(!output.contains("38;") && !output.contains("48;"));
                }
            }
        }
    }

    #[test]
    fn current_scrollbar_tracks_chat_top_bottom_and_hides_without_overflow() {
        let mut ui = sample();
        ui.bubbles.truncate(1);
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        for y in ui.transcript_origin.1..ui.transcript_origin.1 + ui.transcript_size.1 {
            assert_eq!(terminal.backend().buffer()[(79, y)].symbol(), " ");
        }
        let scrollbar_cell = |terminal: &Terminal<TestBackend>, row| {
            let cell = &terminal.backend().buffer()[(79, row)];
            (cell.symbol().to_string(), cell.fg)
        };
        add_history(&mut ui);
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        let y = ui.transcript_origin.1;
        let bottom = y + ui.transcript_size.1 - 1;
        assert_eq!(ui.transcript_size.0, 79);
        assert!(!super::in_transcript(&ui, 79, y));
        assert_eq!(
            scrollbar_cell(&terminal, bottom),
            ("│".into(), ui.palette.accent)
        );
        assert_eq!(scrollbar_cell(&terminal, y), ("│".into(), ui.palette.dim));
        ui.follow = false;
        ui.scroll = usize::MAX;
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert_eq!(
            scrollbar_cell(&terminal, y),
            ("│".into(), ui.palette.accent)
        );
        assert_eq!(
            scrollbar_cell(&terminal, bottom),
            ("│".into(), ui.palette.dim)
        );
        let mut history = InputHist {
            items: Vec::new(),
            pos: None,
        };
        for _ in 0..40 {
            handle_key(
                &mut ui,
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 79,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                }),
                &mut history,
                None,
                &mut None,
            );
        }
        terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
        assert!(ui.follow && ui.scroll == 0);
        assert_eq!(
            scrollbar_cell(&terminal, bottom),
            ("│".into(), ui.palette.accent)
        );
    }

    #[test]
    fn offscreen_activity_pins_above_input_and_clears_when_done() {
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        let mut ui = sample();
        add_history(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        assert!(text.contains("正在思考中"), "{text}");
        assert!(!text.contains("正在执行"), "{text}");
        assert!(!text.contains("正在执行 正在"), "{text}");
        let y = cell_y(&term, "bob").unwrap();
        assert_eq!(y, ui.transcript_origin.1 + ui.transcript_size.1, "{text}");
        assert!(y < cell_y(&term, "❯").unwrap(), "{text}");
        assert!(ui.active_toggle.is_none());

        ui.bubbles[1].phase = Phase::Done;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&term).contains("正在思考中"));
    }

    #[test]
    fn pinned_activity_keeps_running_text_without_redrawing_pool_circles() {
        let mut ui = sample();
        add_history(&mut ui);
        for width in [8, 20, 32, 72] {
            let mut term = Terminal::new(TestBackend::new(width, 18)).unwrap();
            for status in ["正在思考中", "正在验证", "正在验证较长的执行结果与测试输出"]
            {
                ui.bubbles[1].status = status.into();
                term.draw(|f| draw(f, &mut ui)).unwrap();
                let output = frame_text(&term);
                let pool = super::super::activity::pool_line(&ui, width).to_string();
                let indent = UnicodeWidthStr::width(PROMPT).saturating_sub(1);
                let pool_row = output.lines().find(|row| row.contains(&pool)).unwrap();
                assert_eq!(output.matches(&pool).count(), 1, "{output}");
                if width >= 32 && status == "正在思考中" {
                    assert!(output.contains(status), "{output}");
                }
                assert_eq!(cell_x(&term, "○/○/○"), Some(indent as u16), "{output}");
                assert_eq!(
                    cell_y(&term, &pool),
                    Some(ui.transcript_origin.1 - 2),
                    "{output}"
                );
                assert_eq!(pool_row.trim_end(), pool.trim_end(), "{output}");
                assert!(
                    UnicodeWidthStr::width(pool_row.trim_end()) <= ui.transcript_size.0 as usize
                );
                assert!(!output.contains("正在执行 正在"), "{output}");
            }
        }
    }

    #[test]
    fn pool_aligns_with_names_and_only_its_row_changes_with_execution_state() {
        use crate::protocol::{ExecutionState, TaskPool};

        let mut ui = sample();
        ui.bubbles.truncate(1);
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let baseline = term.backend().buffer().clone();
        let y = ui.transcript_origin.1 - 2;
        let name_x = ui
            .name_marks
            .iter()
            .find(|mark| mark.name == "bob")
            .unwrap()
            .x;
        assert!(y > 0 && y + 1 < ui.transcript_origin.1);
        for row in [y - 1, y + 1] {
            for col in 0..72 {
                assert_eq!(baseline[(col, row)].symbol(), " ");
            }
        }
        assert_eq!(baseline[(name_x, y)].symbol(), "○");
        let geometry = (ui.transcript_origin, ui.transcript_size);
        for state in [
            None,
            Some(ExecutionState::Running),
            Some(ExecutionState::ToolWait {
                tool: "view".into(),
                started_ms: 0,
            }),
        ] {
            ui.task_pool = Some(TaskPool {
                slots: [state.clone(), None, None],
                queued: 123,
                turns: Vec::new(),
            });
            for spin in 0..SPIN.len() {
                ui.spin = spin;
                term.draw(|f| draw(f, &mut ui)).unwrap();
                let buffer = term.backend().buffer();
                assert_eq!((ui.transcript_origin, ui.transcript_size), geometry);
                assert_eq!(
                    buffer[(name_x, y)].symbol(),
                    if state.is_some() { "●" } else { "○" }
                );
                assert!(!super::in_transcript(&ui, name_x, y));
                for row in 0..18 {
                    if row != y {
                        for col in 0..72 {
                            assert_eq!(buffer[(col, row)], baseline[(col, row)]);
                        }
                    }
                }
            }
        }
        for input in ["@", "多行\n输入\n保持顶部位置", ""] {
            ui.input = input.into();
            ui.cursor = input.len();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            assert_eq!(term.backend().buffer()[(name_x, y)].symbol(), "●");
        }
    }

    #[test]
    fn current_pool_has_one_blank_row_above_and_below_and_hit_targets() {
        for (width, height) in [(80, 20), (32, 12)] {
            let mut ui = sample();
            ui.bubbles.truncate(1);
            ui.bubbles[0].kind = Kind::Copilot;
            ui.bubbles[0].phase = Phase::Error;
            ui.bubbles[0].text = "error: boom".into();
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let buffer = term.backend().buffer();
            assert_eq!(cell_y(&term, "Current"), Some(0));
            assert_eq!(cell_y(&term, "○/○/○"), Some(2));
            assert_eq!(ui.transcript_origin.1, 4);
            assert_eq!(cell_y(&term, "bob"), Some(4));
            for y in [1, 3] {
                for x in 0..width {
                    assert_eq!(buffer[(x, y)].symbol(), " ");
                    assert!(!super::in_transcript(&ui, x, y));
                }
            }
            let name = ui.name_marks.iter().find(|m| m.name == "bob").unwrap();
            assert_eq!(name.y, 4);
            assert_eq!(buffer[(name.x, name.y)].symbol(), "b");
            let reply = &ui.reply_marks[0];
            assert_eq!(buffer[(reply.x + 1, reply.y)].symbol(), "↩");
            let ask = &ui.ask_marks[0];
            assert_eq!(buffer[(ask.x + 1, ask.y)].symbol(), "⚠");
            assert!(super::in_transcript(&ui, reply.x, reply.y));
            assert!(super::in_transcript(&ui, ask.x, ask.y));

            let mut hist = InputHist {
                items: Vec::new(),
                pos: None,
            };
            let (x, y) = (reply.x + 1, reply.y);
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                handle_key(
                    &mut ui,
                    Event::Mouse(MouseEvent {
                        kind,
                        column: x,
                        row: y,
                        modifiers: KeyModifiers::NONE,
                    }),
                    &mut hist,
                    None,
                    &mut None,
                );
            }
            assert!(ui.input.starts_with("↩ "), "{}", ui.input);
            assert!(ui.input.contains("error: boom"));
        }
    }

    #[test]
    fn multiple_offscreen_people_expand_and_collapse_on_click() {
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        let mut ui = sample();
        let mut other = ui.bubbles[1].clone();
        other.from = "carol".into();
        other.job_id = Some("other".into());
        other.phase = Phase::Streaming;
        other.status = "正在验证".into();
        ui.bubbles.push(other);
        add_history(&mut ui);
        let mut hist = InputHist {
            items: Vec::new(),
            pos: None,
        };
        for expanded in [true, false] {
            term.clear().unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let toggle = ui.active_toggle.unwrap();
            assert!(!super::in_transcript(&ui, toggle.x, toggle.y));
            for kind in [
                MouseEventKind::Down(MouseButton::Left),
                MouseEventKind::Up(MouseButton::Left),
            ] {
                handle_key(
                    &mut ui,
                    Event::Mouse(MouseEvent {
                        kind,
                        column: toggle.x,
                        row: toggle.y,
                        modifiers: KeyModifiers::NONE,
                    }),
                    &mut hist,
                    None,
                    &mut None,
                );
            }
            assert_eq!(ui.active_expanded, expanded);
            term.clear().unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
            let text = frame_text(&term);
            assert!(text.contains("2 人正在执行"), "{text}");
            assert_eq!(text.contains("正在验证"), expanded, "{text}");
            assert_eq!(text.contains("正在思考中"), expanded, "{text}");
            assert!(ui.input.is_empty());
        }
    }

    #[test]
    fn scrolling_back_pins_activity_below_view_and_respects_current_column() {
        let mut term = Terminal::new(TestBackend::new(72, 18)).unwrap();
        let mut ui = sample();
        let active = ui.bubbles.pop().unwrap();
        add_history(&mut ui);
        ui.bubbles.push(active);
        ui.follow = false;
        ui.scroll = 20;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert_eq!(
            cell_y(&term, "bob"),
            Some(ui.transcript_origin.1 + ui.transcript_size.1)
        );
        ui.follow = true;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(cell_y(&term, "bob").unwrap() < ui.transcript_origin.1 + ui.transcript_size.1);
        ui.view = View::Dm("bob".into());
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(!frame_text(&term).contains("正在思考中"));
    }

    #[test]
    fn pinned_activity_deduplicates_people_and_handles_small_windows() {
        let mut term = Terminal::new(TestBackend::new(32, 9)).unwrap();
        let mut ui = sample();
        let mut other = ui.bubbles[1].clone();
        other.job_id = Some("second".into());
        ui.bubbles.push(other);
        add_history(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        assert!(frame_text(&term).contains("正在思考中"));
        assert!(ui.active_toggle.is_none());
        for height in 0..8 {
            term.resize(ratatui::layout::Rect::new(0, 0, 8, height))
                .unwrap();
            term.draw(|f| draw(f, &mut ui)).unwrap();
        }
    }

    #[test]
    fn pinned_activity_rows_align_with_name_column_for_multi_and_long_names() {
        fn first_non_space_x(term: &Terminal<TestBackend>, y: u16) -> u16 {
            (0..96u16)
                .find(|&x| term.backend().buffer()[(x, y)].symbol() != " ")
                .unwrap_or(0)
        }

        let mut term = Terminal::new(TestBackend::new(96, 22)).unwrap();
        let mut ui = sample();
        let mut other = ui.bubbles[1].clone();
        other.from = "very_very_long_agent_name_for_alignment_check".into();
        other.job_id = Some("other".into());
        other.phase = Phase::Streaming;
        other.status = "正在执行很长很长的校验步骤".into();
        ui.bubbles.push(other);
        add_history(&mut ui);
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let name_x =
            ui.transcript_origin.0 + UnicodeWidthStr::width(PROMPT).saturating_sub(1) as u16;
        let pinned_y = ui.transcript_origin.1 + ui.transcript_size.1;
        assert_eq!(
            first_non_space_x(&term, pinned_y),
            name_x,
            "collapsed pinned summary must align with name column"
        );
        assert!(frame_text(&term).contains("2 人正在执行"));

        ui.active_expanded = true;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let pinned_y = ui.transcript_origin.1 + ui.transcript_size.1;
        for row in [pinned_y, pinned_y + 1, pinned_y + 2] {
            assert_eq!(
                first_non_space_x(&term, row),
                name_x,
                "expanded pinned row {row} must align with name column"
            );
        }
    }

    #[test]
    fn footer_keeps_a_blank_line_before_suggestions() {
        let mut ui = sample();
        ui.input = "@b".into();
        ui.cursor = 2;
        let lines = super::footer(&ui, 40);
        let first_sug = lines.iter().position(|line| {
            line.spans
                .iter()
                .any(|span| span.content.as_ref().contains("@"))
        });
        assert_eq!(lines.first(), Some(&Line::from("")));
        assert!(first_sug.is_some_and(|idx| idx > 0), "{lines:#?}");
    }

    #[test]
    fn room_frame_shows_thinking() {
        let backend = TestBackend::new(72, 18);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let mut text = String::new();
        let buf = term.backend().buffer();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                if x > 0
                    && cell.symbol() == " "
                    && UnicodeWidthStr::width(buf[(x - 1, y)].symbol()) >= 2
                {
                    continue;
                }
                text.push_str(cell.symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("正在思考中"), "{text}");
        assert!(!text.contains("..."), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(SPIN.iter().any(|s| text.contains(s)), "{text}");
        assert!(text.contains("bob · copilot"), "{text}");
        let head = text
            .lines()
            .find(|l| l.contains("bob · copilot"))
            .unwrap_or("");
        assert!(head.contains("正在思考中"), "{head}");
        assert!(!head.contains(&hhmm(1_700_000_000_000)), "{head}");
        assert!(!text.contains("任务开"), "{text}");
        let col = UnicodeWidthStr::width(PROMPT) as u16;
        assert_eq!(cell_x(&term, "bob · copilot").unwrap(), col - 1, "{text}");
        assert!(!text.contains("人在线"), "{text}");
        assert!(!text.contains('●'), "{text}");
    }

    #[test]
    fn at_menu_sits_left_online_sits_right() {
        let backend = TestBackend::new(72, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.clear();
        ui.input = "@".into();
        ui.cursor = 1;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let text = frame_text(&term);
        let menu = cell_x(&term, "@bob").unwrap();
        let agent = cell_x(&term, "@rumi-bot").unwrap();
        let typed = cell_x(&term, "❯").unwrap();
        let at = UnicodeWidthStr::width(PROMPT) as u16;
        assert_eq!(typed, 0, "prompt {typed}\n{text}");
        assert_eq!(menu, at, "mention @ should sit on the typed @\n{text}");
        assert_eq!(agent, menu, "rows should share a column\n{text}");
        assert!(
            cell_y(&term, "@bob").unwrap() < cell_y(&term, "❯").unwrap(),
            "{text}"
        );
        assert!(!text.contains("人在线"), "{text}");
        assert!(!text.contains('●'), "{text}");
    }

    #[test]
    fn own_words_sit_right_input_stays_left() {
        let backend = TestBackend::new(72, 17);
        let mut term = Terminal::new(backend).unwrap();
        let mut ui = sample();
        ui.bubbles.insert(
            0,
            Bubble {
                job_id: None,
                scope: Scope::Room,
                peer: None,
                kind: Kind::Human,
                from: "alice".into(),
                text: "MINE".into(),
                status: String::new(),
                phase: Phase::Done,
                ts: 1_700_000_000_000,
            },
        );
        ui.input = "hi".into();
        ui.cursor = 2;
        term.draw(|f| draw(f, &mut ui)).unwrap();
        let mine = cell_x(&term, "MINE").unwrap();
        let theirs = cell_x(&term, "登").unwrap();
        let typed = cell_x(&term, "hi").unwrap();
        assert!(mine > 36, "mine {mine}");
        assert_eq!(theirs, typed, "peer text should share the input column");
        assert!(typed < 8, "input {typed}");
        assert_eq!(cell_x(&term, "❯"), Some(0));
        assert!(cell_x(&term, "alice").is_none(), "own name still shown");
    }
}
