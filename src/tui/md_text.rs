use std::borrow::Cow;

use pulldown_cmark::{Options, Parser, TextMergeStream};

pub(super) struct DisplayMarkdown<'a>(Cow<'a, str>);

impl<'a> DisplayMarkdown<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self(normalize_note_links(text))
    }

    pub(super) fn events(&self) -> impl Iterator<Item = pulldown_cmark::Event<'_>> {
        TextMergeStream::new(Parser::new_ext(
            &self.0,
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
        ))
    }
}

/// AVG 式双链 `[[笔记名]]` 换成 markdown 链接，交给 pulldown-cmark 正常解析。
/// 围栏代码块里的内容原样保留；名字为空或含括号时不当链接。
fn normalize_note_links(text: &str) -> Cow<'_, str> {
    if !text.contains("[[") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 16);
    let mut in_fence = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(open) = rest.find("[[") {
            let Some(close) = rest[open + 2..].find("]]") else {
                break;
            };
            let raw = &rest[open + 2..open + 2 + close];
            let name = raw.trim();
            if name.is_empty() || name.contains(['[', ']', '\n', '\r']) {
                out.push_str(&rest[..open + 2]);
                rest = &rest[open + 2..];
                continue;
            }
            out.push_str(&rest[..open]);
            // 尖括号包住目标，名字里有空格也不会被 markdown 截断。
            out.push('[');
            out.push_str(name);
            out.push_str("](<rumi-note:");
            out.push_str(name);
            out.push_str(">)");
            rest = &rest[open + 2 + close + 2..];
        }
        out.push_str(rest);
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::links::{dict_link_from_dest, LinkKind};
    use pulldown_cmark::{Event, Tag};

    #[test]
    fn display_resolves_note_links_but_keeps_fenced_examples_literal() {
        let md = DisplayMarkdown::new("见 [[规则 A]]\n\n~~~md\n[[示例]]\n~~~");
        let links: Vec<_> = md.events().filter_map(|e| match e {
            Event::Start(Tag::Link { dest_url, .. }) => dict_link_from_dest(&dest_url),
            _ => None,
        }).collect();
        assert_eq!(links.len(), 1);
        assert_eq!((&links[0].kind, links[0].target.as_str()), (&LinkKind::Note, "规则 A"));
        assert!(md.events().any(|e| matches!(e, Event::Text(t) if t.as_ref() == "[[示例]]\n")));
    }
}

/// 去掉 emoji 及其修饰符；`collapse_spaces` 时顺手收掉删除后留下的多余空格。
pub(super) fn strip_emoji(input: &str, collapse_spaces: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut just_removed = false;
    while let Some(ch) = chars.next() {
        if consume_emoji(ch, &mut chars) { just_removed = true; continue; }
        if collapse_spaces && ch == ' ' && just_removed && (out.is_empty() || out.ends_with(' ')) { continue; }
        out.push(ch);
        just_removed = false;
    }
    out
}

fn consume_emoji(first: char, rest: &mut std::iter::Peekable<impl Iterator<Item = char>>) -> bool {
    if matches!(first, '#' | '*' | '0'..='9') && matches!(rest.peek(), Some(&'\u{FE0F}' | &'\u{20E3}')) {
        while matches!(rest.peek(), Some(&'\u{FE0F}' | &'\u{20E3}')) { rest.next(); }
        return true;
    }
    if is_regional(first) {
        if rest.peek().copied().is_some_and(is_regional) { rest.next(); }
        consume_tail(rest);
        return true;
    }
    if is_emoji_base(first) { consume_tail(rest); return true; }
    matches!(first, '\u{FE0E}' | '\u{FE0F}' | '\u{200D}' | '\u{20E3}') || is_tag(first)
}

fn consume_tail(rest: &mut std::iter::Peekable<impl Iterator<Item = char>>) {
    loop {
        match rest.peek().copied() {
            Some(ch) if matches!(ch, '\u{FE0E}' | '\u{FE0F}' | '\u{1F3FB}'..='\u{1F3FF}') || is_tag(ch) => { rest.next(); }
            Some('\u{200D}') => {
                rest.next();
                if let Some(next) = rest.peek().copied().filter(|&c| is_emoji_base(c) || is_regional(c) || matches!(c, '\u{FE0E}' | '\u{FE0F}')) {
                    rest.next();
                    if is_regional(next) && rest.peek().copied().is_some_and(is_regional) { rest.next(); }
                }
            }
            _ => break,
        }
    }
}

fn is_regional(ch: char) -> bool { (0x1F1E6..=0x1F1FF).contains(&(ch as u32)) }
fn is_tag(ch: char) -> bool { (0xE0020..=0xE007F).contains(&(ch as u32)) }
fn is_emoji_base(ch: char) -> bool {
    matches!(ch as u32,
        0x203C | 0x2049 | 0x2139 | 0x231A..=0x231B | 0x2328 | 0x23CF | 0x23E9..=0x23F3
        | 0x23F8..=0x23FA | 0x25AA..=0x25AB | 0x25B6 | 0x25C0 | 0x25FB..=0x25FE
        | 0x2600..=0x27BF | 0x2934..=0x2935 | 0x2B05..=0x2B07 | 0x2B1B..=0x2B1C
        | 0x2B50 | 0x2B55 | 0x1F000..=0x1FAFF)
}

/// 超过显示宽度的 URL 折成 `host ↗` 短标签，原目标仍由调用方保留。
pub(super) fn short_url_label(url: &str) -> String {
    if unicode_width::UnicodeWidthStr::width(url) <= 42 { return url.to_string(); }
    if let Some(after) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let host = after[..end].strip_prefix("www.").unwrap_or(&after[..end]);
        if !host.is_empty() { return format!("{host} ↗"); }
    }
    format!("{}… ↗", url.chars().take(32).collect::<String>())
}

/// 笔记正文首个 H1 是否只是笔记名的另一种写法（P-/R-/A- 前缀或 `-标题` 后缀）。
pub(super) fn heading_matches_note_name(heading: &str, note_name: &str) -> bool {
    let h = heading.trim();
    let n = note_name.trim().strip_suffix(".md").unwrap_or(note_name.trim());
    if h.is_empty() || n.is_empty() { return false; }
    if h == n { return true; }
    fn strip(s: &str) -> &str { s.strip_prefix("P-").or_else(|| s.strip_prefix("R-")).or_else(|| s.strip_prefix("A-")).unwrap_or(s) }
    let (hs, ns) = (strip(h), strip(n));
    hs == ns || n.ends_with(&format!("-{hs}"))
}
