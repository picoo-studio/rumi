#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum LinkKind {
    Url,
    Note,
    Task,
    Cmd,
    SessionWriteConfirm,
    Other(String),
}

impl LinkKind {
    fn parse(kind: &str) -> Self {
        match kind {
            "url" => Self::Url,
            "note" => Self::Note,
            "task" => Self::Task,
            "cmd" => Self::Cmd,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DictLink {
    pub kind: LinkKind,
    pub target: String,
}

/// 笔记 frontmatter `links:` 里的一种登记，转成可点的词条链接。
///
/// 只认能落地的三类：note 跳篇、task 跳卡、url 开浏览器；
/// 其余 kind（pr、branch、llm 一类只是标记）忽略，不报错也不画死链。
pub(crate) fn dict_link_from_frontmatter(kind: &str, target: &str) -> Option<DictLink> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let kind = match kind.trim().to_ascii_lowercase().as_str() {
        "note" => LinkKind::Note,
        "task" => LinkKind::Task,
        "url" => LinkKind::Url,
        _ => return None,
    };
    Some(DictLink {
        kind,
        target: target.to_string(),
    })
}

pub(super) fn parse_link(raw: &str) -> Option<DictLink> {
    let mut value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(rest) = value
        .strip_prefix("link:")
        .or_else(|| value.strip_prefix("Link:"))
        .or_else(|| value.strip_prefix("LINK:"))
    {
        value = rest.trim();
    }
    let (kind, target) = value.split_once(':')?;
    let kind = kind.trim().to_ascii_lowercase();
    let target = target.trim();
    if kind.is_empty() || target.is_empty() || target.chars().any(char::is_control) {
        return None;
    }
    Some(DictLink {
        kind: LinkKind::parse(&kind),
        target: target.to_string(),
    })
}

/// markdown 链接目标转成可点链接：只认笔记、任务和网页三类。
pub(crate) fn dict_link_from_dest(dest: &str) -> Option<DictLink> {
    let value = dest.trim().trim_matches(|ch| ch == '<' || ch == '>');
    if let Some(name) = value.strip_prefix("rumi-note:") {
        let name = name.replace("%20", " ");
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        return Some(DictLink {
            kind: LinkKind::Note,
            target: name.to_string(),
        });
    }
    if let Some(id) = value.strip_prefix("rumi-task:") {
        let id = id.replace("%20", " ");
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        return Some(DictLink {
            kind: LinkKind::Task,
            target: id.to_string(),
        });
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        return Some(DictLink {
            kind: LinkKind::Url,
            target: value.to_string(),
        });
    }
    None
}

/// 任务号形态（如 `1a23fc527d1-5b3`）：首段 6 位以上小写 hex 且含字母，`-` 后 1–6 位小写 hex。
/// 两侧要求非词字符，`2026-12-04`、`SI261124-0076157` 一类不会误认。
pub(crate) fn task_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }
    let bytes = text.as_bytes();
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut i = at;
    while i < bytes.len() && is_hex(bytes[i]) {
        i += 1;
    }
    let head = &text[at..i];
    if head.len() < 6 || !head.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if i >= bytes.len() || bytes[i] != b'-' {
        return None;
    }
    i += 1;
    let tail = i;
    while i < bytes.len() && is_hex(bytes[i]) {
        i += 1;
    }
    if i == tail || i - tail > 6 {
        return None;
    }
    if bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return None;
    }
    Some((i, &text[at..i]))
}

fn is_ref_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-')
}

pub(crate) fn note_name_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    let prefix = ["R-", "P-", "A-", "Archive-"]
        .into_iter()
        .find(|prefix| rest.starts_with(prefix))?;
    if text[..at].ends_with(is_ref_word) {
        return None;
    }
    let name = &rest[prefix.len()..];
    let len = name
        .find(|ch: char| !ch.is_alphanumeric() && ch != '-')
        .unwrap_or(name.len());
    if len == 0 || name[len..].starts_with(is_ref_word) {
        return None;
    }
    let end = at + prefix.len() + len;
    let end = if text[end..].starts_with(".md") && !text[end + 3..].starts_with(is_ref_word) {
        end + 3
    } else {
        end
    };
    Some((end, &text[at..end]))
}

/// 裸网址形态：以 http:// 或 https:// 起头，到空白或非 ASCII 字符止，尾部标点剪掉。
pub(crate) fn url_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    let rest = &text[at..];
    if !(rest.starts_with("http://") || rest.starts_with("https://")) {
        return None;
    }
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut end = rest.len();
    for (index, ch) in rest.char_indices() {
        if ch.is_whitespace() || !ch.is_ascii() {
            end = index;
            break;
        }
    }
    while let Some(ch) = rest[..end].chars().next_back() {
        if ".,;:!?)]}".contains(ch) {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    if end <= "https://".len() {
        return None;
    }
    Some((at + end, &text[at..at + end]))
}

pub(crate) fn bare_link_at(text: &str, at: usize) -> Option<(usize, DictLink)> {
    let (end, target, kind) = if let Some((end, id)) = task_id_at(text, at) {
        (end, id, LinkKind::Task)
    } else {
        let (end, url) = url_at(text, at)?;
        (end, url, LinkKind::Url)
    };
    Some((
        end,
        DictLink {
            kind,
            target: target.to_string(),
        },
    ))
}
