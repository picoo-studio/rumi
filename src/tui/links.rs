#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum LinkKind { Url, Note, Task }

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DictLink {
    pub kind: LinkKind,
    pub target: String,
}

pub(super) fn dict_link_from_dest(dest: &str) -> Option<DictLink> {
    let v = dest.trim().trim_matches(|c| c == '<' || c == '>');
    let (kind, rest) = if let Some(s) = v.strip_prefix("rumi-note:") {
        (LinkKind::Note, s.replace("%20", " "))
    } else if let Some(s) = v.strip_prefix("rumi-task:") {
        (LinkKind::Task, s.replace("%20", " "))
    } else if v.starts_with("http://") || v.starts_with("https://") {
        (LinkKind::Url, v.to_string())
    } else {
        return None;
    };
    let target = rest.trim().to_string();
    (!target.is_empty()).then_some(DictLink { kind, target })
}

fn is_ref_word(ch: char) -> bool { ch.is_alphanumeric() || matches!(ch, '_' | '-') }

/// 任务号形态（如 `1a23fc527d1-5b3`）：首段 ≥6 位小写 hex 且含字母，`-` 后 1–6 位小写 hex。
pub(super) fn task_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) || text[..at].chars().next_back().is_some_and(is_ref_word) {
        return None;
    }
    let bytes = text.as_bytes();
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut i = at;
    while i < bytes.len() && is_hex(bytes[i]) { i += 1; }
    let head = &text[at..i];
    if head.len() < 6 || !head.bytes().any(|b| b.is_ascii_alphabetic()) || bytes.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    let tail = i;
    while i < bytes.len() && is_hex(bytes[i]) { i += 1; }
    if i == tail || i - tail > 6 || bytes.get(i).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-') {
        return None;
    }
    Some((i, &text[at..i]))
}

pub(super) fn note_name_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    let prefix = ["R-", "P-", "A-", "Archive-"].into_iter().find(|p| rest.starts_with(p))?;
    if text[..at].ends_with(is_ref_word) { return None; }
    let name = &rest[prefix.len()..];
    let len = name.find(|c: char| !c.is_alphanumeric() && c != '-').unwrap_or(name.len());
    if len == 0 || name[len..].starts_with(is_ref_word) { return None; }
    let end = at + prefix.len() + len;
    let end = if text[end..].starts_with(".md") && !text[end + 3..].starts_with(is_ref_word) { end + 3 } else { end };
    Some((end, &text[at..end]))
}

pub(super) fn url_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    if !(rest.starts_with("http://") || rest.starts_with("https://"))
        || text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric())
    { return None; }
    let mut end = rest.find(|c: char| c.is_whitespace() || !c.is_ascii()).unwrap_or(rest.len());
    while let Some(ch) = rest[..end].chars().next_back().filter(|&c| ".,;:!?)]}".contains(c)) {
        end -= ch.len_utf8();
    }
    (end > "https://".len()).then(|| (at + end, &text[at..at + end]))
}

pub(super) fn bare_link_at(text: &str, at: usize) -> Option<(usize, DictLink)> {
    let (end, target, kind) = if let Some((end, id)) = task_id_at(text, at) {
        (end, id, LinkKind::Task)
    } else {
        let (end, url) = url_at(text, at)?;
        (end, url, LinkKind::Url)
    };
    Some((end, DictLink { kind, target: target.to_string() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_ids_and_note_links_keep_boundaries() {
        let text = "（c-1a2afa0cb9f-1e11）与 1a2b294b51f-d0d";
        assert_eq!(task_id_at(text, text.find("1a2b").unwrap()).unwrap().1, "1a2b294b51f-d0d");
        assert_eq!(dict_link_from_dest("rumi-note:R-Rumi%20口径").unwrap(), DictLink { kind: LinkKind::Note, target: "R-Rumi 口径".into() });
    }
}
