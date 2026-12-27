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

    fn bare_ui() -> UiState {
        UiState::new(
            crate::theme::load(),
            "tester".to_string(),
            std::path::PathBuf::from("."),
        )
    }

    #[test]
    fn strip_frontmatter_extracts_date_and_summary() {
        let raw = "---\ndate: 2026-12-18\nsummary: \"五件事总览\"\npriority: 99\n---\n\n# 标题\n正文";
        let (fm, body) = strip_frontmatter(raw);
        assert_eq!(fm.date, "2026-12-18");
        assert_eq!(fm.summary, "五件事总览");
        assert_eq!(fm.summary_text().as_deref(), Some("2026-12-18 · 五件事总览"));
        assert!(body.starts_with("# 标题"));
    }

    #[test]
    fn strip_frontmatter_keeps_plain_markdown_untouched() {
        let raw = "# 标题\n\n---\n正文";
        let (fm, body) = strip_frontmatter(raw);
        assert!(fm.summary_text().is_none());
        assert_eq!(body, raw);
    }

    #[test]
    fn dedups_first_h1_matching_note_name_and_collects_toc() {
        let ui = bare_ui();
        let text = "---\ndate: 2026-12-18\nsummary: 口味\n---\n# 口味\n\n## 职责\n内容一\n\n### 细节\n内容二\n\n## 回话\n内容三";
        let doc = render_note_doc(&ui, "R-Rumi-口味", text, 80);
        assert_eq!(doc.frontmatter.date, "2026-12-18");
        assert!(!doc.lines.iter().any(|l| l.plain.trim() == "口味"));
        assert_eq!(doc.toc.len(), 3);
        assert_eq!(doc.toc[0].level, 2);
        assert_eq!(doc.toc[0].title, "01 职责");
        assert_eq!(doc.toc[1].level, 3);
        assert_eq!(doc.toc[1].title, "细节");
        assert_eq!(doc.toc[2].level, 2);
        assert_eq!(doc.toc[2].title, "02 回话");
    }

    #[test]
    fn collapses_long_bare_url_while_keeping_full_target() {
        let ui = bare_ui();
        let url = "https://tracker.example.test/?tenantCode=TNT221031&portfolioCode=POC250807&sessionId=SES_123456";
        let doc = render_note_doc(&ui, "P-测试", &format!("会话：{url}"), 80);
        let line = doc.lines.first().expect("line");
        assert!(line.plain.contains("tracker.example.test ↗"), "{}", line.plain);
        assert!(!line.plain.contains("tenantCode"), "{}", line.plain);
        let found = line.links.iter().flatten().find(|l| l.kind == LinkKind::Url);
        assert_eq!(found.map(|l| l.target.as_str()), Some(url));
    }

    #[test]
    fn wide_table_degrades_to_cards_when_narrow_and_stays_boxed_when_wide() {
        let ui = bare_ui();
        let md = "| 会话 | 状态 | 最后修改 | 累计场景 | 下一步 | 卡片 |\n|---|---|---|---|---|---|\n| 下单 | 进行中 | 未知 | 311 | 等待修复提交后重编验证并推进后续收口 | 2 |";
        let narrow = render_note_doc(&ui, "P-表", md, 55);
        let narrow_text: String = narrow.lines.iter().map(|l| l.plain.as_str()).collect::<Vec<_>>().join("\n");
        assert!(narrow_text.contains("▪ 下单"), "{narrow_text}");
        assert!(narrow_text.contains("状态：进行中"), "{narrow_text}");
        assert!(narrow_text.contains("下一步："), "{narrow_text}");
        assert!(!narrow_text.contains('┌'), "窄栏应降级为卡片：{narrow_text}");

        let wide = render_note_doc(&ui, "P-表", md, 112);
        let wide_text: String = wide.lines.iter().map(|l| l.plain.as_str()).collect::<Vec<_>>().join("\n");
        assert!(wide_text.contains('┌'), "宽栏应保持表格：{wide_text}");
    }

    #[test]
    fn multiline_boxed_table_inserts_row_dividers_while_single_line_stays_compact() {
        let ui = bare_ui();
        let compact = "| 会话 | 状态 |\n| --- | --- |\n| 下单 | 进行中 |\n| 结算 | 进行中 |\n";
        assert_eq!(
            render_note_doc(&ui, "P-紧凑", compact, 60).lines.iter().filter(|l| l.plain.starts_with('├')).count(),
            1
        );
        let multiline = "| 会话 | 下一步 |\n| --- | --- |\n| 下单 | 修复提交后重新构建包并完成真机回归与全量验证 |\n| 结算 | 按规则执行目录迁移并回报待产品口径项 |\n";
        assert_eq!(
            render_note_doc(&ui, "P-多行", multiline, 36).lines.iter().filter(|l| l.plain.starts_with('├')).count(),
            2
        );
    }

    #[test]
    fn renders_blocks_with_single_blank_lines_and_preserved_indentation() {
        let ui = bare_ui();
        let sample = "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n\n- 紧排一\n- 紧排二\n  - 嵌套甲\n  - 嵌套乙\n- 紧排三\n\n分隔段。\n\n- 松散一\n\n- 松散二\n\n> 引用第一行\n> 引用第二行\n\n```rust\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n```\n\n## 标题\n标题后正文。\n\n| 列一 | 列二 |\n| --- | --- |\n| 甲 | 乙 |\n";
        let text = render_markdown_lines(&ui, sample, 120)
            .iter()
            .map(|l| l.plain.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text,
            "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n• 紧排一\n• 紧排二\n  - 嵌套甲\n  - 嵌套乙\n• 紧排三\n\n分隔段。\n\n• 松散一\n\n• 松散二\n\n│ 引用第一行\n│ 引用第二行\n\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n\n▍标题\n标题后正文。\n\n┌──────┬──────┐\n│ 列一 │ 列二 │\n├──────┼──────┤\n│ 甲   │ 乙   │\n└──────┴──────┘"
        );
    }

    #[test]
    fn panel_injected_markdown_headings_drop_the_chapter_serial_and_the_extra_gap() {
        let ui = bare_ui();
        let note = render_note_doc(&ui, "P-对照", "## 职责\n\n正文。\n", 80);
        let note_text = note.lines.iter().map(|l| l.plain.clone()).collect::<Vec<_>>().join("\n");
        assert_eq!(note_text, "▍01 职责\n正文。");
        assert_eq!(note.toc[0].title, "01 职责");

        let content = render_markdown_lines(&ui, "前一段。\n\n## 实际交付物\n\n后一段。\n", 80);
        let content_text = content.iter().map(|l| l.plain.clone()).collect::<Vec<_>>().join("\n");
        assert_eq!(content_text, "前一段。\n\n▍实际交付物\n后一段。");
        let bar = content[2].spans.first().expect("小节标题应有竖条");
        assert!(bar.content.starts_with("▍"));
        assert_eq!(bar.style.fg, Some(ui.palette.mist));
    }

    #[test]
    fn list_item_keyword_is_bolded_and_inline_code_is_softened() {
        let ui = bare_ui();
        let doc = render_note_doc(&ui, "P-样式", "- 建卡仅限：改代码（落 `src/`）\n- 普通条目没有冒号时保持原样\n", 80);
        let kw = doc.lines[0].spans.iter().find(|s| s.content.contains("建卡仅限")).expect("关键词 span");
        assert!(kw.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(kw.style.fg, Some(ui.palette.self_corner));
        let code = doc.lines[0].spans.iter().find(|s| s.content.contains("src/")).expect("行内代码 span");
        assert_eq!(code.style.bg, None);
        assert_eq!(code.style.fg, Some(ui.palette.mist));
    }

    #[test]
    fn inline_code_task_link_uses_unified_link_style() {
        let ui = bare_ui();
        let doc = render_note_doc(&ui, "P-链接", "- 关联：`abcdef12-34` 这张卡\n", 80);
        let (span, _) = doc
            .lines
            .iter()
            .flat_map(|l| l.spans.iter().zip(l.links.iter()))
            .find(|(s, link)| s.content.contains("abcdef12-34") && link.is_some())
            .expect("反引号里的任务号应挂链接");
        assert_eq!(span.style.fg, Some(ui.palette.mention));
        assert!(span.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(span.style.bg, None);
    }
}
