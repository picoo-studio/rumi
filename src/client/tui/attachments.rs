use std::ops::Range;
use std::path::{Path, PathBuf};

use super::input::byte_at;

pub(super) struct Tag {
    pub(super) range: Range<usize>,
    pub(super) label: String,
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "avif",
];

/// 文件路径 token 的显示标签：图片 `[📷 名]`，其余本机文件 `[📄 名]`。
/// 非图片只认带 `/` 的路径式 token，避免把 `v1.2` 这类版本号当成文件；
/// `file://` 文件链接按同一条规则，其余 URL 不挂标签。
fn label(raw: &str) -> Option<String> {
    if raw.contains('\n') {
        return None;
    }
    let file_url = raw.starts_with("file://");
    if raw.contains("://") && !file_url {
        return None;
    }
    let path = if file_url {
        url::Url::parse(raw).ok()?.to_file_path().ok()?
    } else {
        PathBuf::from(raw)
    };
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let name = path.file_name()?.to_str()?;
    if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return Some(format!("[📷 {name}]"));
    }
    if ext.is_empty() || !raw.contains('/') {
        return None;
    }
    Some(format!("[📄 {name}]"))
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

/// 输入里指向临时剪贴板目录的图片 token（粘贴截图落成的临时文件）。
/// 这些 token 发送时读回文件成图片、并从正文里剔除；别的图片路径只是正文。
pub(super) fn clipboard_tags(input: &str, dir: &Path) -> Vec<Tag> {
    let chars: Vec<char> = input.chars().collect();
    tags(input)
        .into_iter()
        .filter(|tag| {
            let raw: String = chars[tag.range.clone()].iter().collect();
            let raw = raw.trim_matches(|ch| ch == '\'' || ch == '"');
            tag.label.starts_with("[📷") && Path::new(raw).starts_with(dir)
        })
        .collect()
}

/// 开头就是文件标签（图片或其他文件）。
pub(super) fn starts_with_tag(input: &str) -> bool {
    tags(input).first().is_some_and(|tag| tag.range.start == 0)
}

pub(super) fn starts_with_tag_path(input: &str) -> bool {
    reference_start(&input.chars().collect::<Vec<_>>()) && starts_with_tag(input)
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

    fn shown(input: &str) -> String {
        display(input, 0).0
    }

    #[test]
    fn file_paths_are_wrapped_in_brackets() {
        assert_eq!(shown("/tmp/a.png"), "[📷 a.png]");
        assert_eq!(
            shown("/Users/briefguo/Documents/个人/政立路报价3.13.pdf  这个呢"),
            "[📄 政立路报价3.13.pdf]  这个呢"
        );
        assert_eq!(shown("看看 /Users/a/My Doc.pdf"), "看看 [📄 My Doc.pdf]");
        assert_eq!(
            shown("file:///Users/a/b.pdf 看看"),
            "[📄 b.pdf] 看看"
        );
        assert_eq!(
            shown("file:///Users/a/My%20Doc.png"),
            "[📷 My Doc.png]"
        );
    }

    #[test]
    fn non_path_text_is_not_wrapped() {
        assert_eq!(shown("看看 报告.pdf"), "看看 报告.pdf");
        assert_eq!(shown("v1.2 与 3.13"), "v1.2 与 3.13");
        assert_eq!(shown("https://x.com/a.pdf"), "https://x.com/a.pdf");
        assert_eq!(shown("/reload"), "/reload");
    }

    #[test]
    fn tag_at_start_is_recognized() {
        assert!(starts_with_tag("/Users/a/b.pdf  看看"));
        assert!(starts_with_tag_path("/Users/a/b.pdf  看看"));
        assert!(!starts_with_tag("/reload"));
    }
}
