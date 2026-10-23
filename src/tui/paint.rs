//! 对齐、折行、裁切。部位共用，少改。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const PROMPT: &str = "❯ ";

pub(super) fn wrap_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Vec<Span<'static>>> {
    if width == 0 {
        return vec![spans];
    }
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

pub(super) fn align_at(spans: Vec<Span<'static>>, pad: usize) -> Line<'static> {
    let mut out = Vec::with_capacity(spans.len() + 1);
    if pad > 0 {
        out.push(Span::raw(" ".repeat(pad)));
    }
    out.extend(spans);
    Line::from(out)
}

pub(super) fn align_center(spans: Vec<Span<'static>>, cols: usize) -> Line<'static> {
    let w: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let pad = cols.saturating_sub(w) / 2;
    let mut out = Vec::with_capacity(spans.len() + 1);
    if pad > 0 {
        out.push(Span::raw(" ".repeat(pad)));
    }
    out.extend(spans);
    Line::from(out)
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
