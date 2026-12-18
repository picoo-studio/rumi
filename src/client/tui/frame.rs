//! 拼装。上对话，下底栏。改比例才动这里。

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::paint::scrollbar_always;
use super::{composer, status, suggest, sync_comp, transcript, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    ui.input_cursor = None;
    let area = frame.area();
    let note_links = ui.note_links;
    ui.dictionary
        .refresh_from_data_dir(crate::data_dir(), note_links);
    ui.progress.clear_frame_marks();
    sync_comp(ui);
    let foot = footer(ui, area.width);
    let foot_h = (foot.len() as u16).clamp(1, area.height.max(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(foot_h)])
        .split(area);
    draw_chat_body(frame, ui, chunks[0]);
    let (row, col) = composer::cursor_offset(ui, chunks[1].width as usize);
    let y = chunks[1].y.saturating_add((composer_lead(ui, chunks[1].width) + row) as u16);
    if y < chunks[1].bottom() {
        ui.input_cursor = Some((chunks[1].x.saturating_add(col as u16), y));
    }
    frame.render_widget(Paragraph::new(foot), chunks[1]);
    super::progress::draw_hint(
        frame,
        ui,
        Rect::new(
            chunks[1].x,
            chunks[1].bottom().saturating_sub(1),
            chunks[1].width,
            chunks[1].height.min(1),
        ),
    );
    super::progress::draw_drawer(frame, ui);
}

fn draw_chat_body(frame: &mut Frame, ui: &mut UiState, work: Rect) {
    let pool_area = Rect {
        y: work.y + work.height.saturating_sub(1),
        height: work.height.min(1),
        width: work.width.saturating_sub(1),
        ..work
    };
    super::progress::draw_status(frame, ui, pool_area);
    let work = Rect {
        height: work.height.saturating_sub(2),
        ..work
    };
    draw_panel(frame, ui, work);
}

fn draw_panel(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let (left_w, detail_area) = if ui.detail.is_open() && ui.detail.fullscreen {
        (0, Some(area))
    } else if ui.detail.is_open() && area.width >= super::detail::MIN_TOTAL_WIDTH {
        let panel_w = super::detail::panel_width(area.width);
        let left_w = area.width.saturating_sub(panel_w);
        (
            left_w,
            Some(Rect {
                x: area.x.saturating_add(left_w),
                y: area.y,
                width: panel_w,
                height: area.height,
            }),
        )
    } else {
        (area.width, None)
    };
    let scrollbar_area = Rect {
        width: left_w,
        ..area
    };
    let transcript_area = Rect {
        width: left_w.saturating_sub(super::paint::SCROLLBAR_RESERVE),
        ..area
    };
    ui.view_h = transcript_area.height;
    ui.transcript_origin = (transcript_area.x, transcript_area.y);
    ui.transcript_size = (transcript_area.width, transcript_area.height);
    if transcript_area.is_empty() {
        ui.ask_marks.clear();
        ui.reply_marks.clear();
        ui.name_marks.clear();
        ui.notice_marks.clear();
        ui.link_marks.clear();
        ui.selectable_lines.clear();
        super::detail::draw(frame, ui, detail_area);
        return;
    }
    let layout = transcript::layout(ui, transcript_area.width);
    if ui.follow {
        ui.scroll = 0;
    }
    let height = transcript_area.height as usize;
    ui.scroll = ui.scroll.min(layout.total.saturating_sub(height));
    let start = layout.total.saturating_sub(height + ui.scroll);
    let window = layout.window(start, height);
    ui.ask_marks = window
        .marks
        .into_iter()
        .map(|m| super::AskHit {
            x: transcript_area.x.saturating_add(m.col),
            y: transcript_area.y.saturating_add((m.line - start) as u16),
            w: m.w,
            text: m.text,
        })
        .collect();
    ui.reply_marks = window
        .replies
        .into_iter()
        .map(|m| super::ReplyHit {
            x: transcript_area.x.saturating_add(m.col),
            y: transcript_area.y.saturating_add((m.line - start) as u16),
            w: m.w,
            text: m.text,
        })
        .collect();
    ui.name_marks = window
        .names
        .into_iter()
        .map(|m| super::NameHit {
            x: transcript_area.x.saturating_add(m.col),
            y: transcript_area.y.saturating_add((m.line - start) as u16),
            w: m.w,
            name: m.name,
        })
        .collect();
    ui.notice_marks = window
        .notices
        .into_iter()
        .map(|m| super::NoticeHit {
            x: transcript_area.x.saturating_add(m.col),
            y: transcript_area.y.saturating_add((m.line - start) as u16),
            w: m.w,
            key: m.key,
        })
        .collect();
    ui.link_marks = window
        .links
        .into_iter()
        .map(|m| super::LinkHit {
            x: transcript_area.x.saturating_add(m.col),
            y: transcript_area.y.saturating_add((m.line - start) as u16),
            w: m.w,
            link: m.link,
        })
        .collect();

    let content_length = layout.total;
    let window = window.lines;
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
    scrollbar_always(
        frame,
        Rect {
            height: height as u16,
            ..scrollbar_area
        },
        content_length,
        start,
        &ui.palette,
    );
    super::detail::draw(frame, ui, detail_area);
}

pub(super) fn in_transcript(ui: &UiState, x: u16, y: u16) -> bool {
    let (ox, oy) = ui.transcript_origin;
    let (width, height) = ui.transcript_size;
    x >= ox && x < ox.saturating_add(width) && y >= oy && y < oy.saturating_add(height)
}

pub(super) fn in_detail(ui: &UiState, x: u16, y: u16) -> bool {
    ui.detail.is_open()
        && !ui.detail.body_area.is_empty()
        && ui.detail.body_area.contains((x, y).into())
}

pub(super) fn selected_text(ui: &UiState, start: (u16, u16), end: (u16, u16)) -> Option<String> {
    if in_transcript(ui, start.0, start.1) && in_transcript(ui, end.0, end.1) {
        return slice_region_text(
            &ui.selectable_lines,
            ui.transcript_origin,
            ui.transcript_size.0,
            start,
            end,
        );
    }
    if in_detail(ui, start.0, start.1) && in_detail(ui, end.0, end.1) {
        let area = ui.detail.body_area;
        return slice_region_text(
            &ui.detail.selectable_lines,
            (area.x, area.y),
            area.width,
            start,
            end,
        );
    }
    None
}

fn slice_region_text(
    lines: &[String],
    origin: (u16, u16),
    width: u16,
    start: (u16, u16),
    end: (u16, u16),
) -> Option<String> {
    let (ox, oy) = origin;
    let (mut first, mut last) = (start, end);
    if (last.1, last.0) < (first.1, first.0) {
        std::mem::swap(&mut first, &mut last);
    }
    let start_line = first.1.saturating_sub(oy) as usize;
    let end_line = last.1.saturating_sub(oy) as usize;
    let mut result = String::new();
    for line_index in start_line..=end_line {
        let line = lines.get(line_index)?;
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
    line: Line<'a>,
) -> Line<'a> {
    let region = Rect::new(
        ui.transcript_origin.0,
        ui.transcript_origin.1,
        ui.transcript_size.0,
        ui.transcript_size.1,
    );
    highlight_region_selection(
        ui,
        ui.transcript_origin,
        ui.transcript_size.0,
        region,
        line_index,
        line,
    )
}

pub(super) fn highlight_region_selection<'a>(
    ui: &UiState,
    origin: (u16, u16),
    width: u16,
    region: Rect,
    line_index: usize,
    mut line: Line<'a>,
) -> Line<'a> {
    let Some((start, end)) = ui.selection_anchor.zip(ui.selection_end) else {
        return line;
    };
    if !region.contains(start.into()) || !region.contains(end.into()) {
        return line;
    }
    let (ox, oy) = origin;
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
        width as usize
    }
    .min(width as usize);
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
    let mut lines = composer_bar(ui, width);
    lines.push(status::hint(ui, cols));
    lines
}

/// 输入框各行之前，输入栏里还有几行（补全列表与其上的空行、分隔线）。
fn composer_lead(ui: &UiState, width: u16) -> usize {
    let suggest = suggest::lines(ui, width).len();
    if suggest == 0 {
        1
    } else {
        suggest + 2
    }
}

fn composer_bar(ui: &UiState, width: u16) -> Vec<Line<'static>> {
    let cols = width as usize;
    let rule = Line::from(Span::styled(
        "─".repeat(cols),
        Style::default().fg(ui.palette.rule),
    ));
    // 在线人数还没做，先不画。恢复时换回 status::online。
    // let mut lines = vec![status::online(ui, cols)];
    let mut lines = Vec::new();
    let suggest = suggest::lines(ui, width);
    if !suggest.is_empty() {
        lines.push(Line::from(""));
        lines.extend(suggest);
    }
    lines.push(rule.clone());
    lines.extend(composer::lines(ui, cols));
    lines.push(rule);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for y in area.y..area.y.saturating_add(area.height) {
            for x in area.x..area.x.saturating_add(area.width) {
                out.push_str(buffer[(x, y)].symbol());
            }
        }
        out.retain(|c| !c.is_whitespace());
        out
    }

    #[test]
    fn detail_panel_takes_right_side_and_hides_on_narrow_width() {
        let mut ui = super::super::state::bare("tester");
        super::super::detail::open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "正文内容");
        ui.input = "打字".into();
        ui.cursor = 2;

        let mut terminal = Terminal::new(TestBackend::new(100, 20)).expect("terminal");
        terminal
            .draw(|frame| {
                draw_panel(frame, &mut ui, Rect::new(0, 0, 100, 20));
            })
            .expect("draw");
        assert!(ui.detail.area.width > 0);
        assert_eq!(ui.detail.area.x, 36, "面板在右侧：{:?}", ui.detail.area);
        assert_eq!(ui.transcript_size.0, 34);
        assert!(ui.detail.area.width > ui.transcript_size.0);
        let wide = buffer_text(&terminal);
        assert!(wide.contains("笔记·P-决策板"), "{wide}");
        assert!(wide.contains("正文内容"), "{wide}");
        assert_eq!(ui.input, "打字");

        let mut narrow = Terminal::new(TestBackend::new(50, 20)).expect("terminal");
        narrow
            .draw(|frame| {
                draw_panel(frame, &mut ui, Rect::new(0, 0, 50, 20));
            })
            .expect("draw");
        assert!(ui.detail.is_open(), "收窄只隐藏面板，不丢当前对象");
        assert!(ui.detail.area.is_empty(), "隐藏后滚轮不再落在面板上");
        assert_eq!(ui.transcript_size.0, 48);
        assert_eq!(ui.input, "打字");
        assert!(!buffer_text(&narrow).contains("笔记·P-决策板"));
    }

    #[test]
    fn detail_fullscreen_fills_panel_and_supports_region_selection() {
        let mut ui = super::super::state::bare("tester");
        super::super::detail::open_note(&mut ui, "P-决策板");
        ui.detail.seed_note("P-决策板", "第一行abc\n\n第二行def");
        ui.detail.fullscreen = true;

        let mut terminal = Terminal::new(TestBackend::new(50, 12)).expect("terminal");
        terminal
            .draw(|frame| {
                draw_panel(frame, &mut ui, Rect::new(0, 0, 50, 12));
            })
            .expect("draw");
        assert_eq!(ui.detail.area, Rect::new(0, 0, 50, 12));
        assert_eq!(ui.transcript_size.0, 0);
        let body = ui.detail.body_area;
        assert!(!body.is_empty());
        let picked = selected_text(&ui, (body.x, body.y), (body.x + 10, body.y));
        assert!(picked.as_deref().is_some_and(|s| s.contains("第一行")), "{picked:?}");
    }
}
