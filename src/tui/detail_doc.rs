//! 详情阅读视图文档层：剥离 YAML frontmatter，复用 `markdown::render_reader` 统一排版。

pub(super) use super::markdown::{RenderedLine, TocEntry};
use super::markdown::{render_reader, MdMode};
use super::UiState;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Frontmatter {
    pub(super) date: String,
    pub(super) summary: String,
}

impl Frontmatter {
    pub(super) fn summary_text(&self) -> Option<String> {
        match (self.date.is_empty(), self.summary.is_empty()) {
            (true, true) => None,
            (false, true) => Some(self.date.clone()),
            (true, false) => Some(self.summary.clone()),
            (false, false) => Some(format!("{} · {}", self.date, self.summary)),
        }
    }
}

pub(super) struct RenderedDoc {
    pub(super) frontmatter: Frontmatter,
    pub(super) lines: Vec<RenderedLine>,
    pub(super) toc: Vec<TocEntry>,
}

/// 剥离文件开头的 YAML frontmatter（--- ... ---），解析 date 与 summary。
pub(super) fn strip_frontmatter(text: &str) -> (Frontmatter, &str) {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let after_open = if let Some(rest) = trimmed.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("---\r\n") {
        rest
    } else {
        return (Frontmatter::default(), text);
    };
    let mut fm = Frontmatter::default();
    let mut offset = 0usize;
    for raw_line in after_open.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        offset += raw_line.len();
        let stripped = line.trim();
        if stripped == "---" || stripped == "..." {
            return (fm, after_open[offset..].trim_start_matches(['\r', '\n']));
        }
        if let Some((key, val)) = line.split_once(':') {
            let val = unquote_yaml(val.trim());
            match key.trim() {
                "date" if fm.date.is_empty() => fm.date = val,
                "summary" if fm.summary.is_empty() => fm.summary = val,
                _ => {}
            }
        }
    }
    (Frontmatter::default(), text)
}

fn unquote_yaml(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// 渲染笔记全文：剥离 frontmatter、去重首 H1、分层标题、提取目录、窄栏表格降级卡片。
pub(super) fn render_note_doc(
    ui: &UiState,
    note_name: &str,
    text: &str,
    width: usize,
) -> RenderedDoc {
    let (frontmatter, body) = strip_frontmatter(text);
    let (lines, toc) = render_reader(ui, body, &MdMode::reader(width, Some(note_name), false));
    RenderedDoc {
        frontmatter,
        lines,
        toc,
    }
}

/// 渲染任务面板里的 markdown 段落，复用同一套阅读排版。
pub(super) fn render_markdown_lines(ui: &UiState, text: &str, width: usize) -> Vec<RenderedLine> {
    let (lines, _) = render_reader(ui, text, &MdMode::reader(width, None, true));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::links::LinkKind;
    use ratatui::style::Modifier;

    fn bare_ui() -> UiState { UiState::new(crate::theme::load(), "tester".into(), ".".into()) }
    fn join_plain(lines: &[RenderedLine]) -> String { lines.iter().map(|l| l.plain.as_str()).collect::<Vec<_>>().join("\n") }

    #[test]
    fn strip_frontmatter_and_plain_markdown() {
        let (fm, body) = strip_frontmatter("---\ndate: 2026-12-18\nsummary: \"五件事总览\"\npriority: 99\n---\n\n# 标题\n正文");
        assert_eq!((fm.date.as_str(), fm.summary.as_str()), ("2026-12-18", "五件事总览"));
        assert_eq!(fm.summary_text().as_deref(), Some("2026-12-18 · 五件事总览"));
        assert!(body.starts_with("# 标题"));
        let raw = "# 标题\n\n---\n正文";
        let (fm2, body2) = strip_frontmatter(raw);
        assert!(fm2.summary_text().is_none() && body2 == raw);
    }

    #[test]
    fn note_h1_dedup_toc_and_headings() {
        let ui = bare_ui();
        let doc = render_note_doc(&ui, "R-Rumi-口味", "---\ndate: 2026-12-18\nsummary: 口味\n---\n# 口味\n\n## 职责\n内容一\n\n### 细节\n内容二\n\n## 回话\n内容三", 80);
        assert!(!doc.lines.iter().any(|l| l.plain.trim() == "口味"));
        let toc: Vec<_> = doc.toc.iter().map(|t| (t.level, t.title.as_str())).collect();
        assert_eq!(toc, vec![(2, "01 职责"), (3, "细节"), (2, "02 回话")]);
        let content = render_markdown_lines(&ui, "前一段。\n\n## 实际交付物\n\n后一段。\n", 80);
        assert_eq!(join_plain(&content), "前一段。\n\n▍实际交付物\n后一段。");
        assert_eq!(content[2].spans[0].style.fg, Some(ui.palette.mist));
    }

    #[test]
    fn links_keywords_and_inline_code_styles() {
        let ui = bare_ui();
        let url = "https://tracker.example.test/?tenantCode=TNT221031&portfolioCode=POC250807&sessionId=SES_123456";
        let line = &render_note_doc(&ui, "P-测试", &format!("会话：{url}"), 80).lines[0];
        assert!(line.plain.contains("tracker.example.test ↗") && !line.plain.contains("tenantCode"));
        assert_eq!(line.links.iter().flatten().find(|l| l.kind == LinkKind::Url).map(|l| l.target.as_str()), Some(url));

        let doc = render_note_doc(&ui, "P-样式", "- 建卡仅限：改代码（落 `src/`）\n- 关联：`abcdef12-34`\n", 80);
        let kw = doc.lines[0].spans.iter().find(|s| s.content.contains("建卡仅限")).unwrap();
        assert!(kw.style.add_modifier.contains(Modifier::BOLD) && kw.style.fg == Some(ui.palette.self_corner));
        let code = doc.lines[0].spans.iter().find(|s| s.content.contains("src/")).unwrap();
        assert_eq!((code.style.bg, code.style.fg), (None, Some(ui.palette.mist)));
        let (span, _) = doc.lines[1].spans.iter().zip(doc.lines[1].links.iter()).find(|(s, l)| s.content.contains("abcdef12-34") && l.is_some()).unwrap();
        assert!(span.style.add_modifier.contains(Modifier::UNDERLINED) && span.style.fg == Some(ui.palette.mention));
    }

    #[test]
    fn tables_and_blocks_layout() {
        let ui = bare_ui();
        let md = "| 会话 | 状态 | 最后修改 | 累计场景 | 下一步 | 卡片 |\n|---|---|---|---|---|---|\n| 下单 | 进行中 | 未知 | 311 | 等待修复提交后重编验证并推进后续收口 | 2 |";
        let narrow = join_plain(&render_note_doc(&ui, "P-表", md, 55).lines);
        assert!(narrow.contains("▪ 下单") && narrow.contains("状态：进行中") && !narrow.contains('┌'));
        assert!(join_plain(&render_note_doc(&ui, "P-表", md, 112).lines).contains('┌'));

        let compact = "| 会话 | 状态 |\n| --- | --- |\n| 下单 | 进行中 |\n| 结算 | 进行中 |\n";
        assert_eq!(render_note_doc(&ui, "P-紧凑", compact, 60).lines.iter().filter(|l| l.plain.starts_with('├')).count(), 1);
        let multi = "| 会话 | 下一步 |\n| --- | --- |\n| 下单 | 修复提交后重新构建包并完成真机回归与全量验证 |\n| 结算 | 按规则执行目录迁移并回报待产品口径项 |\n";
        assert_eq!(render_note_doc(&ui, "P-多行", multi, 36).lines.iter().filter(|l| l.plain.starts_with('├')).count(), 2);

        let sample = "第一段第一行\n第一段第二行\n\n第二段。\n\n- 紧排\n  - 嵌套\n\n> 引用\n\n```rust\nfn main() {}\n```\n\n## 标题\n正文\n\n| 列一 | 列二 |\n| --- | --- |\n| 甲 | 乙 |\n";
        assert_eq!(
            join_plain(&render_markdown_lines(&ui, sample, 120)),
            "第一段第一行\n第一段第二行\n\n第二段。\n\n• 紧排\n  - 嵌套\n\n│ 引用\n\nfn main() {}\n\n▍标题\n正文\n\n┌──────┬──────┐\n│ 列一 │ 列二 │\n├──────┼──────┤\n│ 甲   │ 乙   │\n└──────┴──────┘"
        );
    }
}
