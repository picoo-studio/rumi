//! 拼装。上对话，下底栏。改比例才动这里。

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use super::paint::scrollbar_always;
use super::{composer, status, suggest, sync_comp, tasks, term_links, transcript, UiState};

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    term_links::expire_confirmation(ui);
    ui.term_links.hits.clear();
    let note_links = ui.note_links;
    ui.dictionary
        .refresh_from_data_dir(crate::data_dir(), note_links);
    ui.progress.clear_frame_marks();
    sync_comp(ui);
    let area = frame.area();
    let foot = footer(ui, area.width);
    let foot_h = (foot.len() as u16).clamp(1, area.height.max(1));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(foot_h)])
        .split(area);
    let Some(work) = tasks::layout(frame, ui, chunks[0]) else {
        frame.render_widget(Paragraph::new(footer(ui, area.width)), chunks[1]);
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
        return;
    };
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
    let scrollbar_area = work;
    let work = Rect {
        width: work.width.saturating_sub(super::paint::SCROLLBAR_RESERVE),
        ..work
    };
    let layout = transcript::layout(ui, work.width);
    ui.term_links.clear_frame_marks();
    if ui.follow {
        ui.scroll = 0;
    }
    let height = work.height as usize;
    ui.scroll = ui.scroll.min(layout.total.saturating_sub(height));
    let start = layout.total.saturating_sub(height + ui.scroll);
    let window = layout.window(start, height);
    let transcript_area = work;
    ui.view_h = transcript_area.height;
    ui.transcript_origin = (transcript_area.x, transcript_area.y);
    ui.transcript_size = (transcript_area.width, transcript_area.height);
    ui.ask_marks = window
        .marks
        .into_iter()
        .map(|m| super::AskHit {
            x: work.x.saturating_add(m.col),
            y: work.y.saturating_add((m.line - start) as u16),
            w: m.w,
            text: m.text,
        })
        .collect();
    ui.reply_marks = window
        .replies
        .into_iter()
        .map(|m| super::ReplyHit {
            x: work.x.saturating_add(m.col),
            y: work.y.saturating_add((m.line - start) as u16),
            w: m.w,
            text: m.text,
        })
        .collect();
    ui.name_marks = window
        .names
        .into_iter()
        .map(|m| super::NameHit {
            x: work.x.saturating_add(m.col),
            y: work.y.saturating_add((m.line - start) as u16),
            w: m.w,
            name: m.name,
        })
        .collect();

    ui.notice_marks = window
        .notices
        .into_iter()
        .map(|m| super::NoticeHit {
            x: work.x.saturating_add(m.col),
            y: work.y.saturating_add((m.line - start) as u16),
            w: m.w,
            key: m.key,
            task_id: m.task_id,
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
    term_links::draw_drawer(frame, ui);
    super::progress::draw_drawer(frame, ui);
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
    if ui.tasks.page != tasks::Page::Current {
        let mut lines = Vec::new();
        if term_links::confirmation_pending(ui) {
            lines.extend(term_links::banner_line(ui, cols));
        }
        // 底部操作行与正文之间留 2 行空白，不再贴着内容。
        lines.push(Line::from(""));
        lines.push(Line::from(""));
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
    let suggest = suggest::lines(ui, width);
    if !suggest.is_empty() {
        lines.push(Line::from(""));
        lines.extend(suggest);
    }
    if let Some(banner) = term_links::banner_line(ui, cols) {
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
    lines.push(status::hint(ui, cols));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use rumi_core::protocol::{CronItem, Phase, Scope, Task};

    fn assert_aligned_scrollbar(
        buf: &ratatui::buffer::Buffer,
        width: u16,
        rows: std::ops::Range<u16>,
    ) {
        let gap_x = width - 3;
        let bar_x = width - 2;
        let edge_x = width - 1;
        let mut saw_bar = false;
        for y in rows {
            if buf[(bar_x, y)].symbol() == "│" {
                saw_bar = true;
                assert_eq!(buf[(gap_x, y)].symbol(), " ", "gap at ({gap_x}, {y})");
                assert_eq!(buf[(edge_x, y)].symbol(), " ", "edge at ({edge_x}, {y})");
            }
        }
        assert!(saw_bar, "expected scrollbar at column {bar_x}");
    }

    fn hint_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    #[test]
    fn tasks_footer_keeps_two_blank_lines_and_drops_redundant_hints() {
        let mut ui = super::super::tests::sample();
        ui.tasks.page = tasks::Page::Tasks;
        let lines = footer(&ui, 120);
        let tail = &lines[lines.len() - 3..];
        assert_eq!(hint_text(&tail[0]).trim(), "");
        assert_eq!(hint_text(&tail[1]).trim(), "");
        let hint = hint_text(&tail[2]);
        assert!(hint.contains("↑↓"), "{hint}");
        assert!(hint.find("选择") < hint.find("追问"), "{hint}");
        assert!(!hint.contains("新任务"), "{hint}");
        assert!(!hint.contains("待决"), "{hint}");
    }

    #[test]
    fn scrollbar_position_and_margins_match_across_all_three_pages() {
        for (width, height) in [(80u16, 16u16), (80, 24), (120, 40)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            // 1. Current page (with right-aligned self bubble filling width)
            let mut ui = super::super::tests::sample();
            for _ in 0..height {
                ui.bubbles.push(super::super::Bubble {
                    job_id: None,
                    scope: Scope::Room,
                    peer: None,
                    kind: super::super::Kind::Human,
                    from: "alice".into(),
                    text: "这是一段足够长的消息用于验证当前页内容与右侧滚动条之间保留一列空白"
                        .into(),
                    status: String::new(),
                    phase: Phase::Done,
                    ts: 1_700_000_000_000,
                    tag: String::new(),
                    task_id: String::new(),
                });
            }
            terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
            assert_aligned_scrollbar(terminal.backend().buffer(), width, 2..height - 3);
            assert_eq!(ui.transcript_origin.0 + ui.transcript_size.0, width - 3);

            // 2. Tasks page (Split)
            let long_detail = (0..height as usize * 2)
                .map(|i| format!("第 {i} 行任务详情内容填充足够长以触发折行并检查右侧边距"))
                .collect::<Vec<_>>()
                .join("\n");
            let task = Task {
                id: "fictional-task".into(),
                job_id: "fictional-task".into(),
                jobs: Vec::new(),
                scope: Scope::Room,
                peer: None,
                from: "alice".into(),
                runner: "rumi".into(),
                execution_device: String::new(),
                context_bytes: Some(0),
                title: "测试任务".into(),
                status: "done".into(),
                result: long_detail.clone(),
                created_ms: 1_700_000_000_000,
                updated_ms: 1_700_000_000_000,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: String::new(),
                source: String::new(),
                cursor: 0,
                steps: Vec::new(),
                goal: long_detail.clone(),
                scope_note: String::new(),
                no_go: Vec::new(),
                acceptance: Vec::new(),
                acceptance_result: Vec::new(),
                external_links: Vec::new(),
                cron: String::new(),
                confirmation: None,
            };
            ui.tasks.sync(vec![task]);
            ui.tasks.page = tasks::Page::Tasks;
            terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
            assert_aligned_scrollbar(terminal.backend().buffer(), width, 3..height - 2);
            assert_eq!(ui.transcript_origin.0 + ui.transcript_size.0, width - 3);

            // 3. Ruminations · Cron 段
            let item = CronItem {
                id: "fictional-cron".into(),
                name: "fictional".into(),
                human: "每天 03:00".into(),
                expr: "0 3 * * *".into(),
                tz: "Asia/Shanghai".into(),
                machine: String::new(),
                runner: String::new(),
                owner: String::new(),
                enabled: true,
                dry_run: false,
                confirm_first: false,
                next_run: 0,
                fail_streak: 0,
                paused_reason: String::new(),
                goal: long_detail,
                steps: Vec::new(),
                acceptance: Vec::new(),
                runs: Vec::new(),
            };
            ui.tasks.cron.items = vec![item];
            ui.tasks.cron.selected = Some("fictional-cron".into());
            ui.tasks.page = tasks::Page::Tasks;
            ui.tasks.focus = tasks::ListFocus::Cron;
            terminal.draw(|frame| draw(frame, &mut ui)).unwrap();
            assert_aligned_scrollbar(terminal.backend().buffer(), width, 3..height - 1);
            assert_eq!(ui.transcript_origin.0 + ui.transcript_size.0, width - 3);
        }
    }
}
