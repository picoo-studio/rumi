use std::ops::Range;
use std::path::Path;

use super::input::byte_at;

pub(super) struct Tag {
    pub(super) range: Range<usize>,
    label: String,
}

fn label(path: &str) -> Option<String> {
    if path.contains("://") || path.contains('\n') {
        return None;
    }
    let path = Path::new(path);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "heic" | "avif"
    ) {
        return None;
    }
    Some(format!("[📷 {}]", path.file_name()?.to_str()?))
}

fn reference_start(mut chars: &[char]) -> bool {
    if matches!(chars.first(), Some('\'' | '"')) {
        chars = &chars[1..];
    }
    matches!(
        chars,
        ['/', ..] | ['~' | '.', '/', ..] | ['.', '.', '/', ..]
    )
}

pub(super) fn tags(input: &str) -> Vec<Tag> {
    let chars: Vec<char> = input.chars().collect();
    let mut tags = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let mut path = String::new();
        let mut quote = None;
        while i < chars.len() {
            let ch = chars[i];
            if quote.is_none() && ch.is_whitespace() {
                break;
            }
            if ch == '\\' && quote != Some('\'') && i + 1 < chars.len() {
                i += 1;
                path.push(chars[i]);
            } else if quote == Some(ch) {
                quote = None;
                if label(&path).is_some() && reference_start(&chars[i + 1..]) {
                    i += 1;
                    break;
                }
            } else if quote.is_none() && matches!(ch, '\'' | '"') {
                if label(&path).is_some() && reference_start(&chars[i..]) {
                    break;
                }
                quote = Some(ch);
            } else {
                path.push(ch);
            }
            i += 1;
        }
        if quote.is_none() {
            if let Some(label) = label(&path) {
                tags.push(Tag {
                    range: start..i,
                    label,
                });
            } else if (path.starts_with("~/")
                || path.starts_with("./")
                || path.starts_with("../")
                || path.trim_start_matches('/').contains('/'))
                && !path.contains("://")
                && !chars[start..i]
                    .iter()
                    .any(|ch| matches!(ch, '\'' | '"' | '\\'))
            {
                // Finder can paste a path with literal spaces rather than shell quoting.
                let mut end = i;
                while end < chars.len() && chars[end] == ' ' {
                    while end < chars.len() && chars[end] == ' ' {
                        end += 1;
                    }
                    let word_start = end;
                    while end < chars.len() && !chars[end].is_whitespace() {
                        end += 1;
                    }
                    let word: String = chars[word_start..end].iter().collect();
                    if word.is_empty()
                        || word.starts_with('/')
                        || word.starts_with("~/")
                        || word.starts_with("./")
                        || word.starts_with("../")
                        || word.contains(['\'', '"', '\\'])
                    {
                        break;
                    }
                    let candidate: String = chars[start..end].iter().collect();
                    if let Some(label) = label(&candidate) {
                        tags.push(Tag {
                            range: start..end,
                            label,
                        });
                        i = end;
                        break;
                    }
                }
            }
        }
    }
    tags
}

pub(super) fn starts_with_image(input: &str) -> bool {
    tags(input).first().is_some_and(|tag| tag.range.start == 0)
}

pub(super) fn starts_with_image_path(input: &str) -> bool {
    reference_start(&input.chars().collect::<Vec<_>>()) && starts_with_image(input)
}

pub(super) fn snap_cursor(input: &str, cursor: usize) -> usize {
    tags(input)
        .into_iter()
        .find(|tag| tag.range.start < cursor && cursor < tag.range.end)
        .map_or(cursor.min(input.chars().count()), |tag| tag.range.end)
}

pub(super) fn display(input: &str, cursor: usize) -> (String, usize) {
    let mut text = String::new();
    let mut raw = 0;
    let mut shown = 0;
    let mut mapped = None;
    for tag in tags(input) {
        let prefix = &input[byte_at(input, raw)..byte_at(input, tag.range.start)];
        if (raw..tag.range.start).contains(&cursor) {
            mapped = Some(shown + cursor - raw);
        }
        text.push_str(prefix);
        shown += tag.range.start - raw;
        if tag.range.contains(&cursor) {
            mapped = Some(shown);
        }
        text.push_str(&tag.label);
        shown += tag.label.chars().count();
        raw = tag.range.end;
    }
    text.push_str(&input[byte_at(input, raw)..]);
    (text, mapped.unwrap_or(shown + cursor.saturating_sub(raw)))
}

pub(super) fn step(input: &str, cursor: usize, right: bool) -> usize {
    for tag in tags(input) {
        if (right && tag.range.contains(&cursor))
            || (!right && tag.range.start < cursor && cursor <= tag.range.end)
        {
            return if right {
                tag.range.end
            } else {
                tag.range.start
            };
        }
    }
    if right {
        (cursor + 1).min(input.chars().count())
    } else {
        cursor.saturating_sub(1)
    }
}

pub(super) fn erase(input: &mut String, cursor: &mut usize, right: bool) {
    let next = step(input, *cursor, right);
    let range = expand(input, (*cursor).min(next)..(*cursor).max(next));
    input.replace_range(byte_at(input, range.start)..byte_at(input, range.end), "");
    *cursor = range.start;
}

pub(super) fn expand(input: &str, mut range: Range<usize>) -> Range<usize> {
    for tag in tags(input) {
        if range.start < tag.range.end && range.end > tag.range.start {
            range.start = range.start.min(tag.range.start);
            range.end = range.end.max(tag.range.end);
        }
    }
    range
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_preserve_raw_references_and_decode_only_the_labels() {
        for (raw, name) in [
            ("/tmp/截图.png", "截图.png"),
            ("'/tmp/中文 名称.png'", "中文 名称.png"),
            ("\"/tmp/中文 名称.PNG\"", "中文 名称.PNG"),
            ("/tmp/中文\\ 名称.png", "中文 名称.png"),
            ("/tmp/中文 名称.png", "中文 名称.png"),
            ("/tmp/my images/中文 名称.png", "中文 名称.png"),
            ("~/Pictures/a.jpeg", "a.jpeg"),
            ("./images/a.webp", "a.webp"),
            ("../images/a.gif", "a.gif"),
        ] {
            let (display, cursor) = display(raw, raw.chars().count());
            assert_eq!(display, format!("[📷 {name}]"), "{raw}");
            assert_eq!(cursor, display.chars().count());
            assert_eq!(tags(raw).len(), 1);
        }
    }

    #[test]
    fn multiple_paths_and_prose_keep_their_boundaries() {
        let raw = "看 /tmp/a.png 和 '/tmp/中文 名称.jpg' 谢谢";
        assert_eq!(
            display(raw, 0).0,
            "看 [📷 a.png] 和 [📷 中文 名称.jpg] 谢谢"
        );
        assert_eq!(tags("/tmp/a.png /tmp/b.png").len(), 2);
        assert_eq!(
            display("看 /tmp/my images/中文 名称.png 和 /tmp/b.png", 0).0,
            "看 [📷 中文 名称.png] 和 [📷 b.png]"
        );
        for raw in [
            "/help",
            "普通文本",
            "https://example.com/a.png",
            "'/tmp/a.png",
        ] {
            assert_eq!(display(raw, 0).0, raw);
        }
        assert!(!starts_with_image("/task a.png"));
    }

    #[test]
    fn navigation_and_deletion_treat_each_tag_as_one_unit() {
        let raw = "前 '/tmp/中文 名称.png' 后";
        let tag = tags(raw).remove(0);
        assert_eq!(step(raw, tag.range.start, true), tag.range.end);
        assert_eq!(step(raw, tag.range.end, false), tag.range.start);
        for (cursor, right) in [(tag.range.start, true), (tag.range.end, false)] {
            let mut input = raw.to_string();
            let mut cursor = cursor;
            erase(&mut input, &mut cursor, right);
            assert_eq!(input, "前  后");
            assert_eq!(cursor, tag.range.start);
        }
        let inside = tag.range.start + 3;
        assert_eq!(expand(raw, inside..tag.range.end), tag.range);
        assert_eq!(display(raw, inside).1, 2);
    }

    #[test]
    fn adjacent_references_have_independent_ranges_and_edit_boundaries() {
        for (first, second) in [
            ("\"/tmp/a.png\"", "\"/tmp/b.png\""),
            ("'/tmp/a.png'", "'/tmp/b.png'"),
            ("\"/tmp/a.png\"", "/tmp/b.png"),
            ("/tmp/a.png", "'/tmp/b.png'"),
            ("'/tmp/中文 名称.png'", "\"~/图片/b.png\""),
        ] {
            let raw = format!("{first}{second}");
            let boundary = first.chars().count();
            let end = raw.chars().count();
            let found = tags(&raw);
            assert_eq!(found.len(), 2, "{raw}");
            assert_eq!(found[0].range, 0..boundary, "{raw}");
            assert_eq!(found[1].range, boundary..end, "{raw}");
            assert_eq!(display(&raw, end).0.matches("[📷 ").count(), 2);
            assert_eq!(step(&raw, end, false), boundary);
            assert_eq!(step(&raw, boundary, false), 0);
            assert_eq!(step(&raw, 0, true), boundary);
            assert_eq!(step(&raw, boundary, true), end);
            assert_eq!(snap_cursor(&raw, boundary + 1), end);
            assert_eq!(expand(&raw, boundary + 1..end), boundary..end);
            for (cursor, right, expected) in [(end, false, first), (0, true, second)] {
                let mut draft = raw.clone();
                let mut cursor = cursor;
                erase(&mut draft, &mut cursor, right);
                assert_eq!(draft, expected, "{raw}");
            }
        }
    }

    #[test]
    fn ambiguous_single_paths_are_not_split_at_extensions_or_quote_fragments() {
        for (raw, name) in [
            ("/tmp/archive.png/actual.png", "actual.png"),
            ("/tmp/a.png/tmp/b.png", "b.png"),
            ("'/tmp/a'\" name\"'.png'", "a name.png"),
            ("'/tmp/a.png'\".backup.png\"", "a.png.backup.png"),
        ] {
            assert_eq!(tags(raw).len(), 1, "{raw}");
            assert_eq!(display(raw, 0).0, format!("[📷 {name}]"), "{raw}");
        }
    }
}
