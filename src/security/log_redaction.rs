use std::borrow::Cow;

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
    redact(text, LogKind::Gateway).into_owned()
}

pub(crate) fn tool_log(text: &str) -> String {
    tool_log_view(text).into_owned()
}

pub(crate) fn tool_log_owned(text: String) -> String {
    match tool_log_view(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(redacted) => redacted,
    }
}

pub(crate) fn tool_log_view(text: &str) -> Cow<'_, str> {
    redact(text, LogKind::Tool)
}

fn redact(text: &str, kind: LogKind) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\n') {
        return redact_line(text, kind);
    }
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        if index != 0 {
            out.push('\n');
        }
        out.push_str(&redact_line(line, kind));
    }
    Cow::Owned(out)
}

fn redact_line(line: &str, kind: LogKind) -> Cow<'_, str> {
    let trimmed = line.trim_start();
    let starts_with = |prefix: &str| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    let is_tool = matches!(kind, LogKind::Tool);
    if HEADERS.iter().any(|prefix| starts_with(prefix))
        || (is_tool && (starts_with("x-auth-secret:") || starts_with("token:")))
    {
        let name = line.split(':').next().unwrap_or("header");
        return Cow::Owned(format!("{name}: [REDACTED]"));
    }
    let mut text = if is_tool {
        redact_urls(line)
    } else {
        Cow::Borrowed(line)
    };
    if is_tool {
        let mut lower = text.to_ascii_lowercase();
        for key in KEYS.iter().copied().chain(["magic_link="]) {
            if let Some(redacted) =
                redact_value(&text, &lower, key, |ch| ch == '&' || tool_prefix_end(ch))
            {
                text = Cow::Owned(redacted);
                lower.clear();
                lower.push_str(&text);
                lower.make_ascii_lowercase();
            }
        }
    } else {
        for key in KEYS {
            if let Some(redacted) = redact_value(&text, &text, key, gateway_key_end) {
                text = Cow::Owned(redacted);
            }
        }
    }
    for prefix in PREFIXES {
        if let Some(redacted) = redact_value(
            &text,
            &text,
            prefix,
            if is_tool {
                tool_prefix_end
            } else {
                gateway_prefix_end
            },
        ) {
            text = Cow::Owned(redacted);
        }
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

fn redact_value(
    text: &str,
    search: &str,
    marker: &str,
    ends_value: fn(char) -> bool,
) -> Option<String> {
    let mut offset = search.find(marker)?;
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    loop {
        let start = cursor + offset + marker.len();
        out.push_str(&text[cursor..start]);
        out.push_str("[REDACTED]");
        cursor = text[start..]
            .find(ends_value)
            .map_or(text.len(), |offset| start + offset);
        let Some(next) = search[cursor..].find(marker) else {
            break;
        };
        offset = next;
    }
    out.push_str(&text[cursor..]);
    Some(out)
}

fn redact_urls(text: &str) -> Cow<'_, str> {
    const SCHEMES: &[&str] = &["https://", "http://", "wss://", "ws://"];
    let mut out = None;
    let mut copied = 0;
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(['h', 'H', 'w', 'W']) {
        cursor += offset;
        let tail = &text[cursor..];
        if let Some(scheme) = SCHEMES.iter().find(|scheme| {
            tail.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        }) {
            let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
            out.push_str(&text[copied..cursor]);
            out.push_str("[url]");
            let url_tail = &tail[scheme.len()..];
            let end = url_tail
                .find(|ch: char| {
                    ch.is_ascii_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '>')
                })
                .unwrap_or(url_tail.len());
            cursor += scheme.len() + end;
            copied = cursor;
        } else {
            cursor += 1;
        }
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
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

    #[test]
    fn unchanged_receipt_lines_are_borrowed() {
        let line = r#"{"title":"订单 with 状态","status":"IDLE"}"#;
        for kind in [LogKind::Tool, LogKind::Gateway] {
            assert!(matches!(redact_line(line, kind), Cow::Borrowed(text) if text == line));
        }
    }

    #[test]
    fn owned_tool_receipt_reuses_unchanged_json_but_preserves_redaction() {
        let input = r#"{"title":"订单","status":"IDLE"}"#.to_owned();
        let original = input.as_ptr();
        let output = tool_log_owned(input);
        assert_eq!(output.as_ptr(), original);
        assert_eq!(output, r#"{"title":"订单","status":"IDLE"}"#);
        assert_eq!(
            tool_log_owned("会话\r\nTOKEN=placeholder\r\n".to_owned()),
            "会话\nTOKEN=[REDACTED]"
        );
        assert_eq!(
            tool_log_owned(r#"{"detail":"token=placeholder"}"#.to_owned()),
            r#"{"detail":"token=[REDACTED]"}"#
        );
    }

    #[test]
    fn tool_redaction_preserves_order_and_line_endings_after_replacements() {
        assert_eq!(
            tool_log(
                "订单: HTTP://example.com/a) ws://example.com/b\r\n\r\n\
                      API_KEY=first&TOKEN=password=value; TOKEN=next ghp_dummy"
            ),
            "订单: [url]) [url]\n\n\
             API_KEY=[REDACTED]&TOKEN=[REDACTED]; TOKEN=[REDACTED] ghp_[REDACTED]"
        );
    }
}
