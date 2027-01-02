//! 对齐、折行、裁切与滚动条。

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::links::LinkSpan;

pub(super) const PROMPT: &str = "❯ ";
/// 1 列内容间距 + 1 列滚动条（滚动条贴最右列，右边距归零）。
pub(super) const SCROLLBAR_RESERVE: u16 = 2;

pub(super) fn scrollbar_always(frame: &mut Frame, area: Rect, content_length: usize, position: usize, palette: &crate::theme::Palette) {
    let viewport = area.height as usize;
    if area.is_empty() || area.width <= 1 { return; }
    let max_scroll = content_length.max(viewport).saturating_sub(viewport);
    let mut state = ScrollbarState::new(max_scroll + 1).position(position.min(max_scroll)).viewport_content_length(viewport);
    // 线条用整列**底色**画：终端行距拉大后字形 `│` 会在行间断开（盖不到行距那格），
    // 底色铺满整格高度所以能连续；无色模式（底色不可用）退回字符 `│`。
    let bg = palette.rule_bg();
    let (track_sym, track_st, thumb_sym, thumb_st) = if matches!(bg, ratatui::style::Color::Reset) {
        let thumb = if content_length > viewport { palette.accent } else { palette.dim };
        ("│", Style::default().fg(palette.dim), "│", Style::default().fg(thumb))
    } else {
        let thumb = if content_length > viewport { palette.accent } else { bg };
        (" ", Style::default().bg(bg), " ", Style::default().bg(thumb))
    };
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight).begin_symbol(None).end_symbol(None)
            .track_symbol(Some(track_sym)).track_style(track_st)
            .thumb_symbol(thumb_sym).thumb_style(thumb_st),
        area, &mut state,
    );
}

pub(super) fn wrap_spans_hanging(spans: Vec<Span<'static>>, width: usize, hang: usize) -> Vec<Vec<Span<'static>>> {
    wrap_link_spans(spans.into_iter().map(|span| LinkSpan { span, url: None, keep: false }), width, hang)
        .into_iter().map(|row| row.into_iter().map(|s| s.span).collect()).collect()
}

pub(super) fn wrap_link_spans(spans: impl IntoIterator<Item = LinkSpan>, width: usize, hang: usize) -> Vec<Vec<LinkSpan>> {
    if width == 0 { return vec![spans.into_iter().collect()]; }
    let hang = hang.min(width.saturating_sub(1));
    let (mut rows, mut row, mut buf, mut buf_style, mut used) = (Vec::new(), Vec::new(), String::new(), Style::default(), 0usize);

    let mut buf_url = None;
    let flush = |row: &mut Vec<LinkSpan>, buf: &mut String, style: Style, url: &Option<std::sync::Arc<str>>| {
        if !buf.is_empty() {
            row.push(LinkSpan::styled(std::mem::take(buf), style).web(url.clone()));
        }
    };
    let push_row = |rows: &mut Vec<Vec<LinkSpan>>, row: &mut Vec<LinkSpan>| -> usize {
        rows.push(std::mem::take(row));
        if hang > 0 { row.push(LinkSpan::raw(" ".repeat(hang))); hang } else { 0 }
    };

    for span in spans {
        if span.keep && used > hang {
            let w = UnicodeWidthStr::width(span.content.as_ref());
            if used + w > width && hang + w <= width {
                flush(&mut row, &mut buf, buf_style, &buf_url);
                used = push_row(&mut rows, &mut row);
            }
        }
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
            if used + cw > width && used > 0 {
                if let Some(i) = word_break_at(&buf, ch, cw, width, hang, !row.is_empty())
                    .or_else(|| kinsoku_break_at(&buf, !row.is_empty(), ch, cw, width, hang))
                {
                    let tail = buf.split_off(i);
                    flush(&mut row, &mut buf, buf_style, &buf_url);
                    used = push_row(&mut rows, &mut row) + UnicodeWidthStr::width(tail.as_str());
                    buf = tail;
                } else if buf.is_empty() && is_no_line_start(ch) {
                    if let Some((prev_ch, prev_style, prev_w, prev_url)) = pop_kinsoku(&mut row, cw, width, hang) {
                        used = push_row(&mut rows, &mut row) + prev_w;
                        buf.push(prev_ch);
                        buf_style = prev_style;
                        buf_url = prev_url;
                    } else {
                        flush(&mut row, &mut buf, buf_style, &buf_url);
                        used = push_row(&mut rows, &mut row);
                    }
                } else {
                    flush(&mut row, &mut buf, buf_style, &buf_url);
                    used = push_row(&mut rows, &mut row);
                }
            }
            if buf.is_empty() || span.style != buf_style || match (&span.url, &buf_url) { (None, None) => false, (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b), _ => true } {
                flush(&mut row, &mut buf, buf_style, &buf_url);
                buf_style = span.style;
                buf_url.clone_from(&span.url);
            }
            buf.push(ch);
            used += cw;
        }
    }
    flush(&mut row, &mut buf, buf_style, &buf_url);
    if row.is_empty() && rows.is_empty() {
        row.push(LinkSpan::raw(String::new()));
    }
    if !row.is_empty() {
        rows.push(row);
    }
    pull_widow(&mut rows, hang);
    rows
}

/// 末行只剩一个字时，把上一行末字挪下来：宁可上一行短一列，也不要孤字行。
fn pull_widow(rows: &mut [Vec<LinkSpan>], hang: usize) {
    if rows.len() < 2 { return; }
    let (prev, last) = rows.split_at_mut(rows.len() - 1);
    let (prev, last) = (&mut prev[prev.len() - 1], &mut last[0]);
    if span_width(last).saturating_sub(hang) > 2 { return; }
    let Some(sp) = prev.last_mut() else { return };
    let Some(ch) = sp.content.chars().next_back().filter(|c| !c.is_whitespace()) else { return };
    let (style, url) = (sp.style, sp.url.clone());
    let mut cut = sp.content.to_string();
    cut.pop();
    sp.content = cut.into();
    if sp.content.is_empty() { prev.pop(); }
    let at = usize::from(last.first().is_some_and(|s| !s.content.is_empty() && s.content.chars().all(|c| c == ' ')));
    last.insert(at, LinkSpan::styled(ch.to_string(), style).web(url));
}

/// ASCII 串（代码、路径、命令）按整块换行：退到当前非空白 ASCII 串的起点，不拦腰断词。
fn word_break_at(buf: &str, ch: char, cw: usize, width: usize, hang: usize, row_has: bool) -> Option<usize> {
    if !ch.is_ascii_alphanumeric() { return None; }
    let bytes = buf.as_bytes();
    let end = bytes.len();
    if end == 0 || !bytes[end - 1].is_ascii() || bytes[end - 1].is_ascii_whitespace() { return None; }
    let mut start = end;
    while start > 0 && bytes[start - 1].is_ascii() && !bytes[start - 1].is_ascii_whitespace() { start -= 1; }
    ((start > 0 || row_has) && hang + UnicodeWidthStr::width(&buf[start..]) + cw <= width).then_some(start)
}

fn is_no_line_start(ch: char) -> bool { matches!(ch, '。' | '，' | '、' | '；' | '：' | '！' | '？' | '）' | '」' | '』' | '》' | '】' | '〕' | '〉' | '”' | '’') }

fn kinsoku_break_at(buf: &str, row_has: bool, ch: char, cw: usize, width: usize, hang: usize) -> Option<usize> {
    if !is_no_line_start(ch) { return None; }
    let (idx, prev) = buf.char_indices().next_back()?;
    if idx == 0 && !row_has { return None; }
    let prev_w = UnicodeWidthChar::width(prev).unwrap_or(0).max(1);
    (hang + prev_w + cw <= width).then_some(idx)
}

fn pop_kinsoku(row: &mut Vec<LinkSpan>, cw: usize, width: usize, hang: usize) -> Option<(char, Style, usize, Option<std::sync::Arc<str>>)> {
    let last = row.last()?;
    if last.content.chars().all(|c| c == ' ') || (row.len() == 1 && last.content.chars().count() <= 1) {
        return None;
    }
    let prev = last.content.chars().next_back()?;
    let prev_w = UnicodeWidthChar::width(prev).unwrap_or(0).max(1);
    if hang + prev_w + cw > width { return None; }
    let style = last.style;
    let url = last.url.clone();
    let last_mut = row.last_mut()?;
    last_mut.content.to_mut().pop();
    if last_mut.content.is_empty() { row.pop(); }
    Some((prev, style, prev_w, url))
}

pub(super) fn span_width(spans: &[LinkSpan]) -> usize { spans.iter().map(|s| UnicodeWidthStr::width(s.content.as_ref())).sum() }

pub(super) fn fit(s: &str, max: usize) -> String {
    if max == 0 { return String::new(); }
    if UnicodeWidthStr::width(s) <= max { return s.to_string(); }
    let (mut out, mut w) = (String::new(), 0usize);
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if w + cw > max.saturating_sub(1) { break; }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

pub(super) fn clip_spans(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if max == 0 { return Vec::new(); }
    let (mut out, mut used) = (Vec::new(), 0usize);
    for span in spans {
        let w = UnicodeWidthStr::width(span.content.as_ref());
        if used + w <= max {
            used += w;
            out.push(span);
            continue;
        }
        let room = max.saturating_sub(used);
        if room > 0 { out.push(Span::styled(fit(&span.content, room), span.style)); }
        break;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap_rows(text: &str, width: usize) -> Vec<String> {
        wrap_spans_hanging(vec![Span::raw(text.to_string())], width, 0)
            .iter().map(|row| row.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn scrollbar_is_a_background_strip_not_a_glyph() {
        // 终端行距拉大后字符 `│` 盖不到行距那格→线断开；改用整列底色（铺满整格高度）画。
        use ratatui::{Terminal, backend::TestBackend};
        let p = crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor);
        let mut term = Terminal::new(TestBackend::new(4, 6)).unwrap();
        term.draw(|f| scrollbar_always(f, f.area(), 20, 0, &p)).unwrap();
        let buf = term.backend().buffer();
        for y in 0..6 {
            let c = buf[(3, y)].clone();
            assert_eq!(c.symbol(), " ", "滚动条是底色列，不是字形：y={y}");
            assert!(c.bg == p.rule_bg() || c.bg == p.accent, "轨道 rule_bg、滑块 accent：y={y} bg={:?}", c.bg);
        }
        assert!((0..6).any(|y| buf[(3, y)].bg == p.accent), "内容超过一屏时要有滑块");
        assert!((0..6).any(|y| buf[(3, y)].bg == p.rule_bg()), "滑块下面要有轨道");
    }

    #[test]
    fn widow_char_pulls_one_char_down_the_previous_row() {
        let rows = wrap_rows("一二三四五六七", 12);
        assert_eq!(rows, vec!["一二三四五".to_string(), "六七".to_string()]);
    }

    #[test]
    fn keeps_code_spans_whole_and_breaks_ascii_tokens_at_boundaries() {
        let rows = |spans: Vec<LinkSpan>, w: usize| -> Vec<String> {
            wrap_link_spans(spans, w, 0).iter().map(|r| r.iter().map(|s| s.content.as_ref()).collect()).collect()
        };
        let kept = vec![
            LinkSpan::raw("中文前缀中文前缀".to_string()),
            LinkSpan::styled("spawn_mcp_restore()".to_string(), Style::default()).keep(),
        ];
        assert_eq!(rows(kept, 30), vec!["中文前缀中文前缀".to_string(), "spawn_mcp_restore()".to_string()]);

        let tokens = rows(vec![LinkSpan::raw("看这个路径 src/main.rs:162-176 对吧".to_string())], 24);
        assert!(tokens.iter().any(|r| r.trim() == "src/main.rs:162-176 对吧"), "路径/命令按整块换行：{tokens:?}");
        assert!(tokens.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 24), "{tokens:?}");
    }

    #[test]
    fn wrap_word_long_word_and_cjk_punctuation() {
        let rows = wrap_rows("中文标题 · inflight", 12);
        assert!(rows.iter().any(|r| r.contains("inflight")));
        assert!(rows.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 12));

        let word = "a".repeat(30);
        let long = wrap_rows(&word, 10);
        assert!(long.len() >= 3 && long.concat() == word && long.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 10));

        let cjk = wrap_rows("模式产物测试。", 12);
        assert!(cjk.len() == 2 && !cjk[1].starts_with('。') && cjk.concat() == "模式产物测试。");
    }
}
