const HEADERS: &[&str] = &[
    "authorization:",
    "proxy-authorization:",
    "cookie:",
    "set-cookie:",
    "x-api-key:",
    "api-key:",
    "x-rumi-token:",
];
const KEYS: &[&str] = &["api_key=", "apikey=", "token=", "password=", "secret="];
const PREFIXES: &[&str] = &[
    "Bearer ",
    "bearer ",
    "sk-",
    "ghp_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
];

#[derive(Clone, Copy)]
enum LogKind {
    Gateway,
    Tool,
}

pub(crate) fn gateway_log(text: &str) -> String {
    redact(text, LogKind::Gateway)
}

pub(crate) fn tool_log(text: &str) -> String {
    redact(text, LogKind::Tool)
}

fn redact(text: &str, kind: LogKind) -> String {
    text.lines()
        .map(|line| redact_line(line, kind))
        .collect::<Vec<_>>()
        .join("\n")
}

fn redact_line(line: &str, kind: LogKind) -> String {
    let lower = line.trim_start().to_ascii_lowercase();
    let is_tool = matches!(kind, LogKind::Tool);
    if HEADERS.iter().any(|prefix| lower.starts_with(prefix))
        || (is_tool && (lower.starts_with("x-auth-secret:") || lower.starts_with("token:")))
    {
        let name = line.split(':').next().unwrap_or("header");
        return format!("{name}: [REDACTED]");
    }
    let mut text = if is_tool {
        redact_urls(line)
    } else {
        line.to_owned()
    };
    for key in KEYS.iter().copied().chain(is_tool.then_some("magic_link=")) {
        text = if is_tool {
            redact_value(&text, &text.to_ascii_lowercase(), key, |ch| {
                ch == '&' || tool_prefix_end(ch)
            })
        } else {
            redact_value(&text, &text, key, gateway_key_end)
        }
    }
    for prefix in PREFIXES {
        text = redact_value(
            &text,
            &text,
            prefix,
            if is_tool {
                tool_prefix_end
            } else {
                gateway_prefix_end
            },
        );
    }
    text
}

fn gateway_key_end(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '&' | ',' | '"' | '\'' | ')' | ']')
}

fn gateway_prefix_end(ch: char) -> bool {
    gateway_key_end(ch) || matches!(ch, ':' | ';' | '/')
}

fn tool_prefix_end(ch: char) -> bool {
    ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ',' | ';')
}

fn redact_value(text: &str, search: &str, marker: &str, ends_value: fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(offset) = search[cursor..].find(marker) {
        let start = cursor + offset + marker.len();
        out.push_str(&text[cursor..start]);
        out.push_str("[REDACTED]");
        cursor = text[start..]
            .find(ends_value)
            .map_or(text.len(), |offset| start + offset);
    }
    out.push_str(&text[cursor..]);
    out
}

fn redact_urls(mut text: &str) -> String {
    const SCHEMES: &[&str] = &["https://", "http://", "wss://", "ws://"];
    let mut out = String::with_capacity(text.len());
    while let Some(ch) = text.chars().next() {
        if let Some(scheme) = SCHEMES.iter().find(|scheme| {
            text.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        }) {
            out.push_str("[url]");
            let url_tail = &text[scheme.len()..];
            let end = url_tail
                .find(|ch: char| {
                    ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '>')
                })
                .unwrap_or(url_tail.len());
            text = &url_tail[end..];
        } else {
            out.push(ch);
            text = &text[ch.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_profiles_keep_their_token_boundaries() {
        let input = "  Authorization: dummy\nsk-placeholder/endpoint, token=value&next=1";
        assert_eq!(
            gateway_log(input),
            "  Authorization: [REDACTED]\nsk-[REDACTED]/endpoint, token=[REDACTED]&next=1"
        );
        assert_eq!(
            tool_log(input),
            "  Authorization: [REDACTED]\nsk-[REDACTED], token=[REDACTED]&next=1"
        );
    }

    #[test]
    fn only_tool_logs_hide_urls_and_recognize_extra_keys() {
        let input = "网址（HTTPS://example.com/a) TOKEN=dummy; magic_link=dummy";
        assert_eq!(gateway_log(input), input);
        assert_eq!(
            tool_log(input),
            "网址（[url]) TOKEN=[REDACTED]; magic_link=[REDACTED]"
        );
    }
}
