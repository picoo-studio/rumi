//! Stateless routing-token parsing shared by execution and the TUI.

use rumi_core::protocol::{is_rumi, valid_name, RUMI};

pub(crate) fn leading_room_mention(text: &str) -> Option<(&str, &str)> {
    let address = text.trim_start().strip_prefix('@')?;
    let separator = |c: char| c.is_whitespace() || "，。！？、,!?:：;；".contains(c);
    let end = address.find(separator).unwrap_or(address.len());
    Some((
        &address[..end],
        address[end..].trim_start_matches(separator),
    ))
}

pub(crate) fn room_mention_group(text: &str) -> Option<(Vec<&str>, &str)> {
    let mut body = text;
    let mut names = Vec::new();
    while let Some((target, remaining)) = leading_room_mention(body) {
        let target = if is_rumi(target) { RUMI } else { target };
        if !names.contains(&target) {
            names.push(target);
        }
        body = remaining;
    }
    (names.len() > 1).then_some((names, body))
}

pub(crate) struct Mention {
    pub(crate) token: String,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

pub(crate) fn locate_mention(text: &str, names: &[String]) -> Option<Mention> {
    let mut i = 0;
    while i < text.len() {
        let rel = text[i..].find('@')?;
        let at = i + rel;
        if !lead_boundary(text, at) || in_quote_line(text, at) {
            i = at + 1;
            continue;
        }
        let after = &text[at + 1..];
        if let Some(name) = names
            .iter()
            .find(|n| after.starts_with(n.as_str()) && trail_boundary(text, at + 1 + n.len()))
        {
            return Some(Mention {
                end: skip_punct(text, at + 1 + name.len()),
                token: name.clone(),
                start: at,
            });
        }
        if token_start(text, at) {
            let raw = after.split(char::is_whitespace).next().unwrap_or("");
            let token = raw.trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
            let qualified = rumi_core::protocol::is_device_agent_target(token);
            if !token.is_empty() && (qualified || valid_name(token)) {
                return Some(Mention {
                    end: skip_punct(text, at + 1 + token.len()),
                    token: token.to_string(),
                    start: at,
                });
            }
        }
        i = at + 1;
    }
    None
}

pub(super) fn prompt_text(text: &str) -> String {
    let names = vec![RUMI.to_string(), "llm".to_string(), "rumi".to_string()];
    match locate_mention(text, &names) {
        Some(hit) => mention_body(text, hit.start, hit.end),
        None => text.to_string(),
    }
}

pub(crate) fn mention_body(text: &str, start: usize, end: usize) -> String {
    let before = text[..start].trim();
    let after = text[end..].trim();
    match (before.is_empty(), after.is_empty()) {
        (true, _) => after.to_string(),
        (_, true) => before.to_string(),
        _ => format!("{before} {after}"),
    }
}

/// A reply draft keeps its quoted context above the line; `@` inside that context is
/// the quoted conversation, not an address for this message.
pub(super) fn in_quote_line(text: &str, at: usize) -> bool {
    let start = text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let end = text[at..].find('\n').map(|i| at + i).unwrap_or(text.len());
    rumi_core::protocol::is_quote_line(&text[start..end])
}

pub(super) fn lead_boundary(text: &str, at: usize) -> bool {
    at == 0 || !name_cont(text[..at].chars().next_back().unwrap())
}

pub(super) fn trail_boundary(text: &str, end: usize) -> bool {
    end >= text.len() || !name_cont(text[end..].chars().next().unwrap())
}

pub(super) fn token_start(text: &str, at: usize) -> bool {
    at == 0 || text[..at].chars().next_back().unwrap().is_whitespace()
}

pub(super) fn name_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/')
}

pub(super) fn skip_punct(text: &str, mut end: usize) -> usize {
    while end < text.len() {
        let ch = text[end..].chars().next().unwrap();
        if "，。！？、,.!?:：;；".contains(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    end
}
