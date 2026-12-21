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

/// 一个词能不能当附件/文件 token：开头必须是路径式（`/`、`~/`、`./`、`../`、`file://`）。
/// 反例：`看看这个/Users/a/b.pdf` 是已输入的字连着一个路径，整词挂标签会把前面的字吞掉。
fn path_start(chars: &[char]) -> bool {
    reference_start(chars) || matches!(chars, ['f', 'i', 'l', 'e', ':', '/', '/', ..])
}

/// 整段内容就是一个附件 token（文件路径／`file://`／裸 URL）：它该独占输入框一行。
pub(super) fn attachment_like(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return false;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if !chars.iter().any(|ch| ch.is_whitespace())
        && (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
    {
        return true;
    }
    let tags = tags(trimmed);
    tags.len() == 1 && tags[0].range.start == 0 && tags[0].range.end == chars.len()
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
        if quote.is_none() && path_start(&chars[start..]) {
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

/// 光标正好贴在某个附件 token 的边界上（紧前或紧后就是 token）。
/// 在这里敲字/删换行会把路径和正文粘成一个词，标签就认不出来了。
pub(super) fn glued_at(input: &str, cursor: usize) -> bool {
    tags(input)
        .iter()
        .any(|tag| tag.range.start == cursor || tag.range.end == cursor)
}

/// 删掉位置 `at` 上的那个换行，是否会把两侧粘成一词（两侧都非空白，且一侧是 token 边界）。
fn erase_would_glue(input: &str, at: usize) -> bool {
    let chars: Vec<char> = input.chars().collect();
    if chars.get(at) != Some(&'\n') {
        return false;
    }
    let non_blank = |ch: Option<&char>| ch.is_some_and(|ch| !ch.is_whitespace());
    if !(non_blank(chars.get(at.wrapping_sub(1))) && non_blank(chars.get(at + 1))) {
        return false;
    }
    tags(input)
        .iter()
        .any(|tag| tag.range.end == at || tag.range.start == at + 1)
}

pub(super) fn erase(input: &mut String, cursor: &mut usize, right: bool) {
    let next = step(input, *cursor, right);
    let raw = (*cursor).min(next)..(*cursor).max(next);
    let mut range = expand(input, raw);
    let ate_tag = tags(input)
        .iter()
        .any(|tag| range.start < tag.range.end && tag.range.start < range.end);
    if ate_tag {
        // 整块吃掉一个附件 token：它独占的行（含留的空白与一个换行）一起收走，不留空行。
        let chars: Vec<char> = input.chars().collect();
        if alone_on_its_line(&chars, &range) {
            range = line_gap(&chars, range);
        }
    } else if erase_would_glue(input, range.start) {
        // 吃掉的是附件与正文之间那个换行：换成一个空格，别把路径和正文粘成一词。
        input.replace_range(byte_at(input, range.start)..byte_at(input, range.end), " ");
        *cursor = range.start + 1;
        return;
    }
    input.replace_range(byte_at(input, range.start)..byte_at(input, range.end), "");
    *cursor = range.start;
}

/// token 之外，它这一行只有空白（我们插入附件时只补过一个换行/空格）。
fn alone_on_its_line(chars: &[char], range: &Range<usize>) -> bool {
    let before = chars[..range.start]
        .iter()
        .rev()
        .take_while(|ch| **ch != '\n')
        .all(|ch| ch.is_whitespace());
    let after = chars[range.end..]
        .iter()
        .take_while(|ch| **ch != '\n')
        .all(|ch| ch.is_whitespace());
    before && after
}

/// 把独占一行的 token 连同它留下的空白与一个换行圈进删除范围。
fn line_gap(chars: &[char], range: Range<usize>) -> Range<usize> {
    let mut end = range.end;
    while end < chars.len() && chars[end] != '\n' {
        end += 1;
    }
    if end < chars.len() {
        return range.start..end + 1;
    }
    // 最后一行：没有行尾换行可吃，改吃它前面的换行，免得正文尾巴多一个空行。
    let mut start = range.start;
    while start > 0 && chars[start - 1] != '\n' {
        start -= 1;
    }
    start = start.saturating_sub(1);
    start..range.end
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
    fn typed_text_glued_to_a_path_is_not_swallowed() {
        // 已输入的字连着一个路径：不当标签，正文不能被附件名覆盖。
        assert_eq!(shown("看看这个/Users/a/b.pdf"), "看看这个/Users/a/b.pdf");
        assert!(!attachment_like("看看这个/Users/a/b.pdf"));
        // 反向：路径后面连着一个词。
        assert!(!attachment_like("/Users/a/b.pdf 看看"));
    }

    #[test]
    fn attachment_like_is_true_only_for_whole_attachments() {
        assert!(attachment_like("/Users/a/b.png"));
        assert!(attachment_like("  /Users/a/My Doc.pdf  "));
        assert!(attachment_like("file:///Users/a/b.pdf"));
        assert!(attachment_like("https://code.maxiot-inc.com/solution/rumi-executor-aide"));
        // 普通的话、带路径的句子都不是“整段一个附件”。
        assert!(!attachment_like("帮我看看 /Users/a/b.png"));
        assert!(!attachment_like("看看 https://x.com/a"));
        assert!(!attachment_like("/Users/a/b.png \n/Users/a/c.png"));
    }

    #[test]
    fn erasing_an_attachment_line_leaves_no_blank_line() {
        let mut input = "开头\n/tmp/a.png\n结尾".to_string();
        let mut cursor = 13; // 在 token 末尾
        erase(&mut input, &mut cursor, false);
        assert_eq!(input, "开头\n结尾");
        assert_eq!(cursor, 3);

        // 附件在末尾：把前面的换行一起吃掉，不留在正文尾巴。
        let mut input = "开头\n/tmp/a.png".to_string();
        let mut cursor = 13;
        erase(&mut input, &mut cursor, false);
        assert_eq!(input, "开头");
        assert_eq!(cursor, 2);
    }

    #[test]
    fn tag_at_start_is_recognized() {
        assert!(starts_with_tag("/Users/a/b.pdf  看看"));
        assert!(starts_with_tag_path("/Users/a/b.pdf  看看"));
        assert!(!starts_with_tag("/reload"));
    }
}
