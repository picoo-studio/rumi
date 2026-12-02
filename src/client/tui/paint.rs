//! 对齐、折行、裁切。部位共用，少改。

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const PROMPT: &str = "❯ ";
/// 1 列内容间距 + 1 列滚动条 + 1 列右边距。
pub(super) const SCROLLBAR_RESERVE: u16 = 3;
/// 左栏列表行的正文起始列：选中标记 2 列 + 状态字符 1 列 + 间隔 1 列。
/// Cron / Tasks / Notes 三段共用，各自的标记都在这一列对齐。
pub(super) const LIST_LEAD: usize = 4;
/// 详情正文左右各留的空白列数（右侧滚动条预留另计）。
pub(super) const DETAIL_PAD_X: u16 = 2;
/// 补全列表内容区的阅读宽度上限（列）；实际宽度再与终端可用宽度取小。
pub(super) const SUGGEST_MAX_WIDTH: usize = 72;

/// 详情正文区：左侧留 [`DETAIL_PAD_X`]，右侧只留 [`SCROLLBAR_RESERVE`]。
/// 右侧不再叠一层 [`DETAIL_PAD_X`]：预留里已有「1 列内容间距」，重叠会把正文右边缘
/// 比对话页少 2 列，滚动条外的空白从 1 列变 3 列（三页对齐测试按右侧止于 `width - 3` 校验）。
pub(super) fn detail_inner(area: Rect) -> Rect {
    let inset = DETAIL_PAD_X.saturating_add(SCROLLBAR_RESERVE);
    if area.width <= inset {
        return Rect {
            width: area.width.saturating_sub(SCROLLBAR_RESERVE).max(1),
            ..area
        };
    }
    Rect {
        x: area.x.saturating_add(DETAIL_PAD_X),
        width: area.width.saturating_sub(inset),
        ..area
    }
}

pub(super) fn scrollbar(
    frame: &mut Frame,
    area: Rect,
    content_length: usize,
    position: usize,
    palette: &crate::client::theme::Palette,
) {
    let viewport = area.height as usize;
    if area.is_empty() || area.width <= 1 || content_length <= viewport {
        return;
    }
    render_scrollbar(
        frame,
        area,
        content_length,
        position,
        palette,
        palette.accent,
    );
}

pub(super) fn scrollbar_always(
    frame: &mut Frame,
    area: Rect,
    content_length: usize,
    position: usize,
    palette: &crate::client::theme::Palette,
) {
    let viewport = area.height as usize;
    if area.is_empty() || area.width <= 1 {
        return;
    }
    let thumb = if content_length > viewport {
        palette.accent
    } else {
        palette.dim
    };
    render_scrollbar(
        frame,
        area,
        content_length.max(viewport),
        position,
        palette,
        thumb,
    );
}

fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    content_length: usize,
    position: usize,
    palette: &crate::client::theme::Palette,
    thumb_color: ratatui::style::Color,
) {
    let viewport = area.height as usize;
    let bar_area = Rect {
        width: area.width.saturating_sub(1),
        ..area
    };
    let max_scroll = content_length.saturating_sub(viewport);
    // Ratatui 0.29 adds the viewport when calculating the thumb's size.
    let mut state = ScrollbarState::new(max_scroll + 1)
        .position(position.min(max_scroll))
        .viewport_content_length(viewport);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::default().fg(palette.dim))
            .thumb_symbol("│")
            .thumb_style(Style::default().fg(thumb_color)),
        bar_area,
        &mut state,
    );
}

pub(super) fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    wrap_spans_hanging(spans, width, 0)
}

pub(super) fn wrap_spans_hanging(
    spans: Vec<Span<'static>>,
    width: usize,
    hang: usize,
) -> Vec<Vec<Span<'static>>> {
    if width == 0 {
        return vec![spans];
    }
    let hang = hang.min(width.saturating_sub(1));
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut buf = String::new();
    let mut buf_style = Style::default();
    let mut used = 0usize;
    for span in spans {
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            if used + cw > width && used > 0 {
                flush_span(&mut row, &mut buf, buf_style);
                rows.push(std::mem::take(&mut row));
                used = 0;
                if hang > 0 {
                    row.push(Span::raw(" ".repeat(hang)));
                    used = hang;
                }
            }
            if !buf.is_empty() && span.style != buf_style {
                flush_span(&mut row, &mut buf, buf_style);
            }
            buf_style = span.style;
            buf.push(ch);
            used += cw;
        }
    }
    flush_span(&mut row, &mut buf, buf_style);
    if row.is_empty() && rows.is_empty() {
        row.push(Span::raw(String::new()));
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// 折行后的一行：links 与 spans 平行，指向该段文本的链接（笔记正文的 AVG 式可点链接）。
pub(super) struct LinkedRow<T> {
    pub spans: Vec<Span<'static>>,
    pub links: Vec<Option<T>>,
}

/// 与 wrap_spans_hanging 同规则折行，但同步携带链接标记，
/// 折出来的每一行只保留自己那一段链接，供点击命中换算列宽。
pub(super) fn wrap_spans_links_hanging<T: Clone + PartialEq>(
    spans: Vec<Span<'static>>,
    links: Vec<Option<T>>,
    width: usize,
    hang: usize,
) -> Vec<LinkedRow<T>> {
    if width == 0 {
        let mut links = links;
        links.resize(spans.len(), None);
        return vec![LinkedRow { spans, links }];
    }
    let hang = hang.min(width.saturating_sub(1));
    let mut rows: Vec<LinkedRow<T>> = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut row_links: Vec<Option<T>> = Vec::new();
    let mut buf = String::new();
    let mut buf_style = Style::default();
    let mut buf_link: Option<T> = None;
    let mut used = 0usize;
    for (index, span) in spans.into_iter().enumerate() {
        let link = links.get(index).cloned().flatten();
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            if used + cw > width && used > 0 {
                flush_linked(&mut row, &mut row_links, &mut buf, buf_style, &buf_link);
                rows.push(LinkedRow {
                    spans: std::mem::take(&mut row),
                    links: std::mem::take(&mut row_links),
                });
                used = 0;
                if hang > 0 {
                    row.push(Span::raw(" ".repeat(hang)));
                    row_links.push(None);
                    used = hang;
                }
            }
            if !buf.is_empty() && (span.style != buf_style || link != buf_link) {
                flush_linked(&mut row, &mut row_links, &mut buf, buf_style, &buf_link);
            }
            buf_style = span.style;
            buf_link = link.clone();
            buf.push(ch);
            used += cw;
        }
    }
    flush_linked(&mut row, &mut row_links, &mut buf, buf_style, &buf_link);
    if row.is_empty() && rows.is_empty() {
        row.push(Span::raw(String::new()));
        row_links.push(None);
    }
    if !row.is_empty() {
        rows.push(LinkedRow {
            spans: row,
            links: row_links,
        });
    }
    rows
}

fn flush_linked<T: Clone>(
    row: &mut Vec<Span<'static>>,
    row_links: &mut Vec<Option<T>>,
    buf: &mut String,
    style: Style,
    link: &Option<T>,
) {
    if !buf.is_empty() {
        row.push(Span::styled(std::mem::take(buf), style));
        row_links.push(link.clone());
    }
}

fn flush_span(row: &mut Vec<Span<'static>>, buf: &mut String, style: Style) {
    if !buf.is_empty() {
        row.push(Span::styled(std::mem::take(buf), style));
    }
}

pub(super) fn span_width(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

pub(super) fn pad_spans(spans: &mut Vec<Span<'static>>, width: usize) {
    let gap = width.saturating_sub(span_width(spans));
    if gap > 0 {
        spans.push(Span::raw(" ".repeat(gap)));
    }
}

pub(super) fn push_side(
    lines: &mut Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    cols: usize,
    right: bool,
) {
    if right {
        lines.push(align_right(spans, cols));
    } else {
        lines.push(Line::from(spans));
    }
}

pub(super) fn align_right(spans: Vec<Span<'static>>, cols: usize) -> Line<'static> {
    let w: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = cols.saturating_sub(w);
    let mut out = Vec::with_capacity(spans.len() + 1);
    if pad > 0 {
        out.push(Span::raw(" ".repeat(pad)));
    }
    out.extend(spans);
    Line::from(out)
}

pub(super) fn fit(s: &str, max: usize) -> String {
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if w + cw > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

pub(super) fn clip_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if max == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let w = UnicodeWidthStr::width(span.content.as_ref());
        if used + w <= max {
            used += w;
            out.push(span);
            continue;
        }
        let room = max.saturating_sub(used);
        if room > 0 {
            out.push(Span::styled(fit(&span.content, room), span.style));
        }
        break;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn scrollbar_always_renders_one_char_from_right_even_without_overflow() {
        let palette = crate::client::theme::Palette::vivid();
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        terminal
            .draw(|frame| {
                scrollbar_always(frame, frame.area(), 2, 0, &palette);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        for y in 0..6 {
            assert_eq!(buf[(18, y)].symbol(), "│");
            assert_eq!(buf[(18, y)].fg, palette.dim);
            assert_eq!(buf[(19, y)].symbol(), " ");
        }
    }
}

#[cfg(test)]
mod link_wrap_tests {
    use super::*;

    fn spans(parts: &[(&str, Option<&str>)]) -> (Vec<Span<'static>>, Vec<Option<String>>) {
        let mut out = Vec::new();
        let mut links = Vec::new();
        for (text, link) in parts {
            out.push(Span::raw(text.to_string()));
            links.push(link.map(str::to_string));
        }
        (out, links)
    }

    #[test]
    fn linked_wrap_keeps_links_aligned_with_their_text() {
        let (spans, links) = spans(&[("前言 ", None), ("P-计划", Some("P-计划")), (" 尾巴", None)]);
        let rows = wrap_spans_links_hanging(spans, links, 80, 0);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.spans.len(), row.links.len());
        let linked: Vec<(&str, &Option<String>)> = row
            .spans
            .iter()
            .zip(row.links.iter())
            .map(|(span, link)| (span.content.as_ref(), link))
            .collect();
        assert_eq!(
            linked[1],
            ("P-计划", &Some("P-计划".to_string())),
            "链接必须跟着自己的那段文字"
        );
    }

    #[test]
    fn linked_wrap_splits_link_across_rows_and_keeps_both_parts_clickable() {
        let (spans, links) = spans(&[("AIDE上下文", Some("note:AIDE上下文"))]);
        let rows = wrap_spans_links_hanging(spans, links, 4, 0);
        assert!(rows.len() > 1, "宽度小于词条时应折行");
        for row in &rows {
            assert_eq!(row.spans.len(), row.links.len());
            assert!(
                row.links.iter().all(|link| link.is_some()),
                "折行不丢链接：每一段都该带同一个目标"
            );
        }
        let joined: String = rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(joined, "AIDE上下文");
    }

    #[test]
    fn missing_link_entries_default_to_none() {
        let (spans, _) = spans(&[("a", None), ("b", None)]);
        let rows = wrap_spans_links_hanging(spans, Vec::<Option<String>>::new(), 10, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].links.len(), rows[0].spans.len());
        assert!(rows[0].links.iter().all(Option::is_none));
    }
}
