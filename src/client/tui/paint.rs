//! 对齐、折行、裁切。部位共用，少改。

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const PROMPT: &str = "❯ ";
/// 1 列内容间距 + 1 列滚动条（滚动条贴最右列，右边距归零）。
pub(super) const SCROLLBAR_RESERVE: u16 = 2;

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
    // 直接用整块 area：VerticalRight 落在 area 最右列，右侧不再留空白列。
    let bar_area = area;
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
                if let Some(i) = word_break_at(&buf, ch, cw, width, hang)
                    .or_else(|| kinsoku_break_at(&buf, !row.is_empty(), ch, cw, width, hang))
                {
                    // 正在切断一个 ASCII 词，或避头点标点要掉到下一行行首：
                    // 把词尾或前一字连同当前字符一起搬到下一行。
                    let tail = buf.split_off(i);
                    flush_span(&mut row, &mut buf, buf_style);
                    rows.push(std::mem::take(&mut row));
                    buf = tail;
                    used = UnicodeWidthStr::width(buf.as_str());
                    if hang > 0 {
                        row.push(Span::raw(" ".repeat(hang)));
                        used += hang;
                    }
                } else if buf.is_empty() && is_no_line_start(ch) {
                    if let Some((prev_ch, prev_style, prev_w)) =
                        pop_kinsoku_from_row(&mut row, ch, cw, width, hang)
                    {
                        rows.push(std::mem::take(&mut row));
                        used = 0;
                        if hang > 0 {
                            row.push(Span::raw(" ".repeat(hang)));
                            used = hang;
                        }
                        buf.push(prev_ch);
                        buf_style = prev_style;
                        used += prev_w;
                    } else {
                        flush_span(&mut row, &mut buf, buf_style);
                        rows.push(std::mem::take(&mut row));
                        used = 0;
                        if hang > 0 {
                            row.push(Span::raw(" ".repeat(hang)));
                            used = hang;
                        }
                    }
                } else {
                    flush_span(&mut row, &mut buf, buf_style);
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                    if hang > 0 {
                        row.push(Span::raw(" ".repeat(hang)));
                        used = hang;
                    }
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
                if let Some(i) = word_break_at(&buf, ch, cw, width, hang)
                    .or_else(|| kinsoku_break_at(&buf, !row.is_empty(), ch, cw, width, hang))
                {
                    // 与 wrap_spans_hanging 同规则：整词或避头点前一字搬到下一行，链接标记随行不拆
                    let tail = buf.split_off(i);
                    flush_linked(&mut row, &mut row_links, &mut buf, buf_style, &buf_link);
                    rows.push(LinkedRow {
                        spans: std::mem::take(&mut row),
                        links: std::mem::take(&mut row_links),
                    });
                    buf = tail;
                    used = UnicodeWidthStr::width(buf.as_str());
                    if hang > 0 {
                        row.push(Span::raw(" ".repeat(hang)));
                        row_links.push(None);
                        used += hang;
                    }
                } else if buf.is_empty() && is_no_line_start(ch) {
                    if let Some((prev_ch, prev_style, prev_link, prev_w)) =
                        pop_kinsoku_from_linked_row(&mut row, &mut row_links, ch, cw, width, hang)
                    {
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
                        buf.push(prev_ch);
                        buf_style = prev_style;
                        buf_link = prev_link;
                        used += prev_w;
                    } else {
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
                } else {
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

/// buf 尾部是不完整的 ASCII 词时返回该词字节起点；整段都是词或末尾非词字符返回 None。
fn trailing_word_start(buf: &str) -> Option<usize> {
    let bytes = buf.as_bytes();
    let end = bytes.len();
    if end == 0 || !bytes[end - 1].is_ascii_alphanumeric() {
        return None;
    }
    let mut start = end - 1;
    while start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
        start -= 1;
    }
    if start > 0 {
        Some(start)
    } else {
        None
    }
}

/// 满行断点在 ASCII 词中间时，返回该词在 buf 内的起点（仅当整词能连同 ch 一起搬到下一行）。
fn word_break_at(buf: &str, ch: char, cw: usize, width: usize, hang: usize) -> Option<usize> {
    if !ch.is_ascii_alphanumeric() {
        return None;
    }
    let start = trailing_word_start(buf)?;
    if hang + UnicodeWidthStr::width(&buf[start..]) + cw <= width {
        Some(start)
    } else {
        None
    }
}

/// 中文/全角闭标点避头点：这些字符软换行时不得孤零零掉到下一行行首。
fn is_no_line_start(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，' | '、' | '；' | '：' | '！' | '？' | '）' | '」' | '』' | '》' | '】' | '〕' | '〉' | '”' | '’'
    )
}

/// 满行断点落在避头点标点前时，把 buf 末尾最后一个字符连同标点一起带到下一行。
fn kinsoku_break_at(
    buf: &str,
    row_has_content: bool,
    ch: char,
    cw: usize,
    width: usize,
    hang: usize,
) -> Option<usize> {
    if !is_no_line_start(ch) {
        return None;
    }
    let (idx, prev) = buf.char_indices().next_back()?;
    if idx == 0 && !row_has_content {
        return None;
    }
    let prev_w = UnicodeWidthChar::width(prev).unwrap_or(0).max(1);
    if hang + prev_w + cw <= width {
        Some(idx)
    } else {
        None
    }
}

/// 跨 span 避头点：buf 为空时从当前行最后一个 span 末尾借一个字符带到下一行。
fn pop_kinsoku_from_row(
    row: &mut Vec<Span<'static>>,
    ch: char,
    cw: usize,
    width: usize,
    hang: usize,
) -> Option<(char, Style, usize)> {
    if !is_no_line_start(ch) {
        return None;
    }
    let last = row.last()?;
    if last.content.chars().all(|c| c == ' ') {
        return None;
    }
    let char_count = last.content.chars().count();
    if row.len() == 1 && char_count <= 1 {
        return None;
    }
    let prev = last.content.chars().next_back()?;
    let prev_w = UnicodeWidthChar::width(prev).unwrap_or(0).max(1);
    if hang + prev_w + cw > width {
        return None;
    }
    let style = last.style;
    let last_mut = row.last_mut()?;
    last_mut.content.to_mut().pop();
    if last_mut.content.is_empty() {
        row.pop();
    }
    Some((prev, style, prev_w))
}

fn pop_kinsoku_from_linked_row<T: Clone>(
    row: &mut Vec<Span<'static>>,
    row_links: &mut Vec<Option<T>>,
    ch: char,
    cw: usize,
    width: usize,
    hang: usize,
) -> Option<(char, Style, Option<T>, usize)> {
    if !is_no_line_start(ch) {
        return None;
    }
    let last = row.last()?;
    if last.content.chars().all(|c| c == ' ') {
        return None;
    }
    let char_count = last.content.chars().count();
    if row.len() == 1 && char_count <= 1 {
        return None;
    }
    let prev = last.content.chars().next_back()?;
    let prev_w = UnicodeWidthChar::width(prev).unwrap_or(0).max(1);
    if hang + prev_w + cw > width {
        return None;
    }
    let style = last.style;
    let link = row_links.last().cloned().flatten();
    let last_mut = row.last_mut()?;
    last_mut.content.to_mut().pop();
    if last_mut.content.is_empty() {
        row.pop();
        row_links.pop();
    }
    Some((prev, style, link, prev_w))
}

pub(super) fn span_width(spans: &[Span]) -> usize {
    spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// 折行行里可点链接的列区间：(起始列, 宽, 链接)，供点击命中换算。
pub(super) fn link_cells<T: Clone>(row: &LinkedRow<T>) -> Vec<(u16, u16, T)> {
    let mut cells = Vec::new();
    let mut col = 0u16;
    for (span, link) in row.spans.iter().zip(row.links.iter()) {
        let span_width = span_width(std::slice::from_ref(span)) as u16;
        if let Some(link) = link {
            if span_width > 0 {
                cells.push((col, span_width, link.clone()));
            }
        }
        col = col.saturating_add(span_width);
    }
    cells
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
    if max == 0 {
        return String::new();
    }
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

    fn wrap_rows(text: &str, width: usize) -> Vec<String> {
        wrap_spans(vec![Span::raw(text.to_string())], width)
            .iter()
            .map(|row| row.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect()
    }

    /// 满行正好落在 ASCII 词中间时整词搬到下一行：`inflight` 不再被切成 `· i` / `nflight`。
    #[test]
    fn wrap_keeps_ascii_word_whole() {
        let text = "中文标题 · inflight";
        // 12 列：逐字符贪心时第一行停在 "中文标题 · i"（宽 12），下一行以 "nflight" 起
        let width = 12;
        let rows = wrap_rows(text, width);
        assert!(
            rows.iter().any(|row| row.contains("inflight")),
            "词被拆行：{rows:?}"
        );
        for pair in rows.windows(2) {
            let (head, tail) = (&pair[0], &pair[1]);
            assert!(
                !(head.ends_with('i') && tail.starts_with("nflight")),
                "词被切断：{rows:?}"
            );
        }
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= width,
                "超宽行：{row:?}"
            );
        }
    }

    /// 词本身比行宽还宽时回落逐字符断，不推超宽行、不死循环。
    #[test]
    fn wrap_falls_back_for_word_wider_than_row() {
        let word = "a".repeat(30);
        let width = 10;
        let rows = wrap_rows(&word, width);
        assert!(rows.len() >= 3, "行数过少：{rows:?}");
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= width,
                "超宽行：{row:?}"
            );
        }
        assert_eq!(rows.concat(), word, "字符丢失或重排：{rows:?}");
    }

    /// 中文闭标点（避头点）软换行时不能孤零零掉到下一行行首。
    #[test]
    fn wrap_prevents_orphan_cjk_closing_punctuation() {
        // 5 个中文字符宽 10，第 6 个字符是「。」：宽 10 时不能让「。」单独占第二行。
        let text = "模式产物测试。";
        let rows = wrap_rows(text, 12);
        assert!(rows.len() == 2, "应折成两行：{rows:?}");
        assert!(
            !rows[1].starts_with('。'),
            "句号不应孤立在行首：{rows:?}"
        );
        assert_eq!(rows.concat(), text, "字符不能丢失：{rows:?}");

        // 跨 span 场景（如行内加粗后紧跟句号）同样遵守避头点。
        let linked = wrap_spans_links_hanging::<String>(
            vec![
                Span::raw("模式产物测试".to_string()),
                Span::raw("。".to_string()),
            ],
            vec![None, None],
            12,
            0,
        );
        let texts: Vec<String> = linked
            .iter()
            .map(|r| r.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(texts.len() == 2, "跨 span 应折成两行：{texts:?}");
        assert!(
            !texts[1].starts_with('。'),
            "跨 span 句号不应孤立在行首：{texts:?}"
        );
        assert_eq!(texts.concat(), text);
    }
}
