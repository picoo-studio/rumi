use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum LinkKind {
    Url,
    Note,
    Task,
    External,
    Cmd,
    ExecutorActionConfirm,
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

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkRule {
    #[serde(rename = "match")]
    kind: MatchKind,
    pattern: String,
    url_template: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum MatchKind {
    Prefix,
    Regex,
}

struct CompiledRule {
    bare: Regex,
    exact: Regex,
    url_template: String,
}

#[derive(Default)]
pub(crate) struct LinkResolver(Vec<CompiledRule>);

static RESOLVER: OnceLock<LinkResolver> = OnceLock::new();

pub(crate) fn install(resolver: LinkResolver) {
    let _ = RESOLVER.set(resolver);
}

impl LinkResolver {
    pub(crate) fn add(&mut self, rule: LinkRule) -> Result<(), String> {
        if rule.pattern.is_empty() {
            return Err("匹配模式不能为空".into());
        }
        if allowed_scheme(&rule.url_template).is_none() {
            return Err("URL 模板必须以白名单内的固定 scheme 开头".into());
        }
        let pattern = match rule.kind {
            MatchKind::Prefix => format!("{}(\\S*)", regex::escape(&rule.pattern)),
            MatchKind::Regex => rule.pattern,
        };
        let bare = Regex::new(&format!(r"\A(?:{pattern})")).map_err(|e| e.to_string())?;
        let exact = Regex::new(&format!(r"\A(?:{pattern})\z")).map_err(|e| e.to_string())?;
        if bare.is_match("") {
            return Err("匹配模式不能匹配空文本".into());
        }
        self.0.push(CompiledRule {
            bare,
            exact,
            url_template: rule.url_template,
        });
        Ok(())
    }

    fn resolve(&self, value: &str, exact: bool) -> Option<(usize, DictLink)> {
        self.0.iter().rev().find_map(|rule| {
            let pattern = if exact { &rule.exact } else { &rule.bare };
            let captures = pattern.captures(value)?;
            let end = captures.get(0)?.end();
            if end == 0 || (!exact && value[end..].starts_with(is_ascii_ref_word)) {
                return None;
            }
            let mut url = String::new();
            captures.expand(&rule.url_template, &mut url);
            Some((end, link_from_rule_url(&url)?))
        })
    }

    pub(crate) fn dest(&self, value: &str) -> Option<DictLink> {
        let value = dest_value(value);
        self.resolve(value, true)
            .map(|(_, link)| link)
            .or_else(|| builtin_dest(value))
    }

    pub(crate) fn rule_at(&self, text: &str, at: usize) -> Option<(usize, DictLink)> {
        let value = text.get(at..)?;
        if text[..at].ends_with(is_ascii_ref_word) {
            return None;
        }
        self.resolve(value, false)
            .map(|(len, link)| (at + len, link))
    }
}

fn is_ascii_ref_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')
}

fn allowed_scheme(value: &str) -> Option<&str> {
    let (scheme, _) = value.split_once(':')?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    (first.is_ascii_alphabetic()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !matches!(scheme, "javascript" | "data" | "file" | "vbscript")
        && (matches!(scheme, "http" | "https" | "rumi-note" | "rumi-task")
            || value.starts_with(&format!("{scheme}://"))))
    .then_some(scheme)
}

fn link_from_rule_url(value: &str) -> Option<DictLink> {
    if value.chars().any(char::is_control) {
        return None;
    }
    let scheme = allowed_scheme(value)?;
    let parsed = url::Url::parse(value).ok()?;
    match scheme {
        "http" | "https" if value.split_once("://")?.0 == scheme => Some(DictLink {
            kind: LinkKind::Url,
            target: parsed.into(),
        }),
        "rumi-note" | "rumi-task" => builtin_dest(value),
        _ if value.starts_with(&format!("{scheme}://"))
            && parsed.host_str().is_some_and(|h| !h.is_empty())
            && parsed.username().is_empty()
            && parsed.password().is_none() =>
        {
            Some(DictLink {
                kind: LinkKind::External,
                target: parsed.into(),
            })
        }
        _ => None,
    }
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

/// Markdown destinations use executor rules before built-in links.
pub(crate) fn dict_link_from_dest(dest: &str) -> Option<DictLink> {
    match RESOLVER.get() {
        Some(resolver) => resolver.dest(dest),
        None => builtin_dest(dest_value(dest)),
    }
}

fn dest_value(dest: &str) -> &str {
    dest.trim().trim_matches(|ch| ch == '<' || ch == '>')
}

fn builtin_dest(value: &str) -> Option<DictLink> {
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
    rule_link_at(text, at).or_else(|| builtin_bare_at(text, at))
}

pub(crate) fn rule_link_at(text: &str, at: usize) -> Option<(usize, DictLink)> {
    RESOLVER.get()?.rule_at(text, at)
}

pub(crate) fn rule_code_link(value: &str) -> Option<DictLink> {
    RESOLVER
        .get()?
        .resolve(value.trim(), true)
        .map(|(_, link)| link)
}

pub(crate) fn builtin_bare_at(text: &str, at: usize) -> Option<(usize, DictLink)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(kind: MatchKind, pattern: &str, url_template: &str) -> LinkRule {
        LinkRule {
            kind,
            pattern: pattern.into(),
            url_template: url_template.into(),
        }
    }

    #[test]
    fn executor_rule_takes_priority_over_builtin_destinations_and_bare_links() {
        let mut resolver = LinkResolver::default();
        let original = "https://example.test/123";
        assert_eq!(resolver.dest(original).unwrap().kind, LinkKind::Url);
        assert_eq!(builtin_bare_at(original, 0).unwrap().1.kind, LinkKind::Url);
        resolver
            .add(rule(
                MatchKind::Prefix,
                "https://example.test/",
                "rumi-task:$1",
            ))
            .unwrap();
        let expected = DictLink {
            kind: LinkKind::Task,
            target: "123".into(),
        };
        assert_eq!(resolver.dest(original), Some(expected.clone()));
        assert_eq!(
            resolver.rule_at(original, 0),
            Some((original.len(), expected))
        );
        assert_eq!(
            resolver.dest("rumi-note:old%20note").unwrap().target,
            "old note"
        );
    }

    #[test]
    fn executor_rule_urls_are_restricted_before_and_after_expansion() {
        let mut resolver = LinkResolver::default();
        for template in ["$1", "file://$1", "javascript:$1", "cmd:$1"] {
            assert!(resolver
                .add(rule(MatchKind::Regex, "(.+)", template))
                .is_err());
        }
        assert!(resolver
            .add(rule(MatchKind::Regex, "(", "custom://session/$1"))
            .is_err());
        resolver
            .add(rule(MatchKind::Regex, r"SESSION:(.+)", "custom://$1"))
            .unwrap();
        assert!(resolver.dest("SESSION:/").is_none());
        assert!(resolver.dest("SESSION:host/\u{1b}").is_none());
        assert_eq!(
            resolver.dest("SESSION:host/1").unwrap().target,
            "custom://host/1"
        );
        assert_eq!(
            resolver.dest("SESSION:host/1").unwrap().kind,
            LinkKind::External
        );
    }
}
