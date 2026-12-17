//! 拼装。上对话，下底栏。改比例才动这里。

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::paint::scrollbar_always;
use super::{composer, status, suggest, sync_comp, tasks, term_links, transcript, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    ui.input_cursor = None;
    ui.followup_cursor = None;
    let area = frame.area();
    if tasks::notes_chat_mode(ui) {
        frame.render_widget(Clear, area);
    }
    term_links::expire_confirmation(ui);
    ui.term_links.hits.clear();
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
    let foot = if let Some(work) = tasks::layout(frame, ui, chunks[0]) {
        draw_chat_body(frame, ui, work);
        foot
    } else {
        footer(ui, area.width)
    };
    if ui.tasks.page == tasks::Page::Current || tasks::notes_detail_chat(ui) {
        let (row, col) = composer::cursor_offset(ui, chunks[1].width as usize);
        let y = chunks[1].y.saturating_add((composer_lead(ui, chunks[1].width) + row) as u16);
        if y < chunks[1].bottom() {
            ui.input_cursor = Some((chunks[1].x.saturating_add(col as u16), y));
        }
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
    if ui.tasks.page == tasks::Page::Current || tasks::notes_chat_mode(ui) {
        term_links::draw_drawer(frame, ui);
        super::progress::draw_drawer(frame, ui);
    }
    super::mull::draw(frame, &mut ui.mull, ui.palette);
    // 追问行聚焦时键盘进追问行，终端光标也跟过去。
    if super::task_followup::focused(ui) {
        ui.input_cursor = ui.followup_cursor;
    }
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

pub(super) fn draw_detail_chat(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    if tasks::notes_detail_chat(ui) {
        // 输入框已在通栏底栏（同 current 页）。对话正文两侧各留 3 列：左邻笔记
        // 滚动条，右邻对话滚动条；滚动条仍贴最右列，右缘正好对齐底栏分割线的
        // 右端。窄列先压左留白，保底 1 列正文。
        let pad = super::paint::NOTES_CHAT_PAD_LEFT
            .min(area.width.saturating_sub(super::paint::NOTES_CHAT_SCROLLBAR_RESERVE + 1));
        draw_chat_body(
            frame,
            ui,
            Rect {
                x: area.x.saturating_add(pad),
                width: area.width.saturating_sub(pad),
                ..area
            },
        );
        return;
    }
    let lines = composer_bar(ui, area.width);
    let visible = lines.len().min(area.height as usize);
    let hidden = lines.len() - visible;
    let chat_height = area.height - visible as u16;
    draw_chat_body(
        frame,
        ui,
        Rect {
            height: chat_height,
            ..area
        },
    );
    if !super::task_followup::focused(ui) {
        let (row, col) = composer::cursor_offset(ui, area.width as usize);
        let line = composer_lead(ui, area.width) + row;
        if line >= hidden {
            ui.input_cursor = Some((
                area.x.saturating_add(col as u16),
                area.y + chat_height + (line - hidden) as u16,
            ));
        }
    }
    frame.render_widget(
        Paragraph::new(lines.into_iter().skip(hidden).collect::<Vec<_>>()),
        Rect {
            y: area.y + chat_height,
            height: visible as u16,
            ..area
        },
    );
}

fn draw_panel(frame: &mut Frame, ui: &mut UiState, area: Rect) {
    let scrollbar_area = area;
    // 笔记详情＋对话把对话正文的右留白放宽到 3 列；其余视图仍是 1 列内容间距。
    let reserve = if tasks::notes_detail_chat(ui) {
        super::paint::NOTES_CHAT_SCROLLBAR_RESERVE
    } else {
        super::paint::SCROLLBAR_RESERVE
    };
    let transcript_area = Rect {
        width: area.width.saturating_sub(reserve),
        ..area
    };
    ui.term_links.clear_frame_marks();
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
    // 笔记详情＋对话与 current 页共用通栏输入框；其余任务页底栏仍是一行提示。
    if ui.tasks.page != tasks::Page::Current && !tasks::notes_detail_chat(ui) {
        let mut lines = Vec::new();
        if term_links::confirmation_pending(ui) {
            lines.extend(term_links::banner_line(ui, cols));
        }
        // 非 current 页的底栏就是一行提示：详情列自己的底栏在正文里画，
        // 两页的底部高度、离窗口的距离都对齐 current 页。
        lines.push(status::hint(ui, cols));
        return lines;
    }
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
    if let Some(banner) = term_links::banner_line(ui, cols).filter(|_| {
        ui.tasks.page == tasks::Page::Current || tasks::notes_detail_chat(ui)
    }) {
        let mut spans = vec![Span::styled("─ ", Style::default().fg(ui.palette.rule))];
        spans.extend(banner.spans);
        let padding = cols.saturating_sub(super::paint::span_width(&spans));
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
    lines
}
