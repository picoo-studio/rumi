//! 输入行：光标、占位、ghost。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::paint::PROMPT;
use super::{selected, UiState};

pub(super) const INPUT_MAX_ROWS: usize = 6;

thread_local! {
    static LAST_CURSOR: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// 输入框光标在 `lines()` 结果里的位置：(第几行, 列)。与绘制共用同一套折行。
pub(super) fn cursor_offset(ui: &UiState, cols: usize) -> (usize, usize) {
    let _ = lines(ui, cols);
    LAST_CURSOR.with(|c| c.get())
}

pub(super) fn lines(ui: &UiState, cols: usize) -> Vec<Line<'static>> {
    let mut rows = input_lines(ui, cols);
    // 粘贴的截图不再在这里另起行：它们以临时路径占位落在 ui.input 里，
    // 跟正文一起渲染。只有重放挂起含图消息时 ui.images 才有东西。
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
    let hold = if ui.name.is_empty() && !ui.busy {
        "/name"
    } else if ui.setup.is_some() {
        "输入答案后回车"
    } else {
        "说点什么"
    };
    let (text, cursor) = super::attachments::display(&ui.input, ui.cursor);
    let ghost = if ui.cursor == ui.input.chars().count() {
        ghost_suffix(ui).unwrap_or_default()
    } else {
        String::new()
    };
    draw_lines(ui, cols, &text, cursor, hold, &ghost, INPUT_MAX_ROWS)
}

/// 光标与折行的唯一一份实现。
fn draw_lines(
    ui: &UiState,
    cols: usize,
    text: &str,
    cursor: usize,
    hold: &str,
    ghost: &str,
    max_rows: usize,
) -> Vec<Line<'static>> {
    let prompt_w = UnicodeWidthStr::width(PROMPT).max(1);
    let room = cols.saturating_sub(prompt_w).max(1);
    let cursor_style = Style::default().bg(ui.palette.accent).fg(ui.palette.ink);
    if text.is_empty() {
        LAST_CURSOR.with(|c| c.set((0, prompt_w)));
        return vec![Line::from(vec![
            Span::styled(PROMPT, Style::default().fg(ui.palette.accent)),
            Span::styled(" ", cursor_style),
            Span::styled(hold.to_string(), Style::default().fg(ui.palette.dim)),
        ])];
    }
    let chars: Vec<char> = text.chars().collect();
    let cursor = cursor.min(chars.len());
    let mut rows: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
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
                cursor_col = used;
                rows.last_mut()
                    .unwrap()
                    .push(Span::styled(" ", cursor_style));
            }
            rows.push(Vec::new());
            used = 0;
            continue;
        }
        let w = UnicodeWidthChar::width(*ch).unwrap_or(0).max(1);
        if used + w > room && used > 0 {
            push_break(&mut rows, &mut used);
        }
        if i == cursor {
            cursor_row = rows.len() - 1;
            cursor_col = used;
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
        cursor_col = used;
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
    let show = max_rows.max(1).min(total);
    let start = if total <= show {
        0
    } else {
        cursor_row
            .saturating_sub(show - 1)
            .min(total.saturating_sub(show))
    };
    let lines: Vec<Line<'static>> = rows
        .into_iter()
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
        .collect();
    LAST_CURSOR.with(|c| c.set((cursor_row.saturating_sub(start), prompt_w + cursor_col)));
    lines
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
