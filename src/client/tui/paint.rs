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
/// 滚动条自身占的列数：贴整页最右列，不计入留白。
const SCROLLBAR_COLS: u16 = 1;
/// 详情正文左侧留白：整页左缘到正文首列的列数。
pub(super) const DETAIL_PAD_LEFT: u16 = 10;
/// 详情正文右侧留白：正文右边缘到滚动条之间的列数（滚动条另占最右 1 列）。
pub(super) const DETAIL_PAD_RIGHT: u16 = 9;
/// Notes+会话组合视图的详情正文左侧留白。
pub(super) const NOTES_CHAT_DETAIL_PAD_LEFT: u16 = 4;
/// Notes+会话组合视图的详情正文右侧留白。
pub(super) const NOTES_CHAT_DETAIL_PAD_RIGHT: u16 = 4;
/// 详情正文的最小内容宽度（列）：窄终端先压留白，压到底仍不够才退化。
pub(super) const DETAIL_MIN_CONTENT: u16 = 20;
/// 补全列表内容区的阅读宽度上限（列）；实际宽度再与终端可用宽度取小。
pub(super) const SUGGEST_MAX_WIDTH: usize = 72;

/// 详情正文区：左边留 [`DETAIL_PAD_LEFT`]（10 列），右边留 [`DETAIL_PAD_RIGHT`]（9 列），
/// 再往右 1 列才是滚动条，滚动条始终贴整页最右列（位置不由本函数决定，本函数只收缩正文）。
/// 满宽时正文宽 = `area.width - (10 + 9 + 1)`。
/// 窄终端按「先减右、再减左」让位，正文内容宽保底 [`DETAIL_MIN_CONTENT`]（20 列）：
/// 右侧留白先压到 0，不够再压左侧；当 `area.width - 1 < 20`（连最小内容宽都放不下）时
/// 退化为「左边距 0、右留白 0、只留最右 1 列滚动条」，返回宽度至少 1 列，不 panic。
pub(super) fn detail_inner(area: Rect) -> Rect {
    detail_inner_with_pads(area, DETAIL_PAD_LEFT, DETAIL_PAD_RIGHT)
}

/// Notes+会话组合视图专用正文区：左/右各 4 列留白，窄终端退化口径与 `detail_inner` 一致。
pub(super) fn notes_chat_detail_inner(area: Rect) -> Rect {
    detail_inner_with_pads(
        area,
        NOTES_CHAT_DETAIL_PAD_LEFT,
        NOTES_CHAT_DETAIL_PAD_RIGHT,
    )
}

fn detail_inner_with_pads(area: Rect, left_pad: u16, right_pad: u16) -> Rect {
    let avail = area.width.saturating_sub(SCROLLBAR_COLS);
    if avail < DETAIL_MIN_CONTENT {
        return Rect {
            width: avail.max(1),
            ..area
        };
    }
    let keep = avail.saturating_sub(DETAIL_MIN_CONTENT);
    let over = left_pad.saturating_add(right_pad).saturating_sub(keep);
    let right = right_pad.saturating_sub(over);
    let left = left_pad.saturating_sub(over.saturating_sub(right_pad));
    Rect {
        x: area.x.saturating_add(left),
        width: area
            .width
            .saturating_sub(left.saturating_add(right).saturating_add(SCROLLBAR_COLS)),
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
                if let Some(i) = word_break_at(&buf, ch, cw, width, hang) {
                    // 正在切断一个 ASCII 词：整词搬到下一行，本行在词前断开
                    let tail = buf.split_off(i);
                    flush_span(&mut row, &mut buf, buf_style);
                    rows.push(std::mem::take(&mut row));
                    buf = tail;
                    used = UnicodeWidthStr::width(buf.as_str());
                    if hang > 0 {
                        row.push(Span::raw(" ".repeat(hang)));
                        used += hang;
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
                if let Some(i) = word_break_at(&buf, ch, cw, width, hang) {
                    // 与 wrap_spans_hanging 同规则：整词搬到下一行，链接标记随行不拆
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

    fn detail_area(x: u16, width: u16) -> Rect {
        Rect {
            x,
            y: 0,
            width,
            height: 10,
        }
    }

    /// 满宽：左 10、右 9、正文宽 = width - 20，滚动条列仍在最右。
    #[test]
    fn detail_inner_standard_width_uses_new_pads() {
        let area = detail_area(0, 120);
        let inner = detail_inner(area);
        assert_eq!(inner.x, DETAIL_PAD_LEFT);
        assert_eq!(inner.width, 120 - 10 - 9 - 1);
        assert_eq!(inner.right() + DETAIL_PAD_RIGHT, area.right() - 1);

        // 起点不平移时同样成立（area.x 参与饱和加法）
        let shifted = detail_inner(detail_area(7, 120));
        assert_eq!(shifted.x, 7 + DETAIL_PAD_LEFT);
        assert_eq!(shifted.width, inner.width);
    }

    /// 正文右边缘 + 右留白 + 1 列滚动条 == area.right()：滚动条列没被侵占。
    #[test]
    fn detail_inner_leaves_scrollbar_column_untouched() {
        for width in [120u16, 80, 44, 40] {
            let area = detail_area(0, width);
            let inner = detail_inner(area);
            let right_gap = area.right() - inner.right() - 1;
            assert_eq!(right_gap, DETAIL_PAD_RIGHT, "width={width}");
            assert_eq!(inner.right() + right_gap + 1, area.right(), "width={width}");
        }
    }

    /// 窄终端：先减右、再减左，内容宽保底 20 列；更窄时走退化分支，宽度仍 >= 1。
    #[test]
    fn detail_inner_narrow_terminal_degrades() {
        // (width, 期望左留白, 期望右留白, 期望正文宽)：右留白先让位，减不够才减左
        let cases = [
            (44u16, 10u16, 9u16, 24u16),
            (40, 10, 9, 20),
            (30, 9, 0, 20),
            (24, 3, 0, 20),
            (22, 1, 0, 20),
            (21, 0, 0, 20),
        ];
        for (width, left, right, content) in cases {
            let area = detail_area(0, width);
            let inner = detail_inner(area);
            assert_eq!(inner.x, left, "width={width}");
            assert_eq!(inner.width, content, "width={width}");
            assert!(inner.width >= DETAIL_MIN_CONTENT, "width={width}");
            // 正文右边缘 + 右留白 + 1 列滚动条 == 页右缘：滚动条列没被侵占
            assert_eq!(inner.right() + right + 1, area.right(), "width={width}");
        }

        // 连 20 列都放不下：左边距 0、只留最右 1 列滚动条
        for width in [20u16, 10, 3, 2] {
            let area = detail_area(0, width);
            let inner = detail_inner(area);
            assert_eq!(inner.x, 0, "width={width}");
            assert_eq!(inner.width, width - 1, "width={width}");
            assert_eq!(inner.right() + 1, area.right(), "width={width}");
        }
    }

    /// 全宽度扫描：不 panic、不返回 0 宽、正文不越界、不占滚动条列。
    #[test]
    fn detail_inner_never_zero_width_or_panic() {
        for width in 0u16..=200 {
            let area = detail_area(3, width);
            let inner = detail_inner(area);
            assert!(inner.width >= 1, "width={width} -> {}", inner.width);
            assert_eq!(inner.y, area.y);
            assert_eq!(inner.height, area.height);
            if width >= 2 {
                assert!(inner.x >= area.x, "width={width} 越到页左缘外");
                assert!(inner.right() < area.right(), "width={width} 侵占了滚动条列");
            }
        }
        // 退化分支与标准分支在 21 列处交接，内容宽不出现 0
        assert_eq!(detail_inner(detail_area(0, 21)).width, 20);
        assert_eq!(detail_inner(detail_area(0, 20)).width, 19);
    }
}
