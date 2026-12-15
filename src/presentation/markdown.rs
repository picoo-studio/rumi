use std::borrow::Cow;

use pulldown_cmark::{Options, Parser, TextMergeStream};

pub(crate) struct DisplayMarkdown<'a>(Cow<'a, str>);

impl<'a> DisplayMarkdown<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Self(normalize_note_links(text))
    }

    pub(crate) fn events(&self) -> impl Iterator<Item = pulldown_cmark::Event<'_>> {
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
    use crate::presentation::links::{dict_link_from_dest, LinkKind};
    use pulldown_cmark::{Event, Tag};

    #[test]
    fn display_resolves_note_links_but_keeps_fenced_examples_literal() {
        let markdown = DisplayMarkdown::new("见 [[规则 A]]\n\n~~~md\n[[示例]]\n~~~");
        let links: Vec<_> = markdown
            .events()
            .filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. }) => dict_link_from_dest(&dest_url),
                _ => None,
            })
            .collect();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].kind, LinkKind::Note);
        assert_eq!(links[0].target, "规则 A");
        assert!(markdown
            .events()
            .any(|event| matches!(event, Event::Text(text) if text.as_ref() == "[[示例]]\n")));
    }
}
