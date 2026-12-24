//! 详情阅读视图专用文档渲染层：
//! - 剥离 YAML frontmatter 为结构化元信息（date / summary）
//! - 去除与笔记名重复的首个 H1
//! - 拉开 H1 / H2 / H3 视觉层级，并提取目录项（TOC）
//! - 裸露长 URL 与超长链接文字折叠为短标签，同时保留完整目标地址供点击打开
//! - 窄栏下宽表格自动降级为「每行一张小卡片（列名：值）」
//! - 完整保留每一行折行后的链接映射与纯文本，供详情区点击、搜索与选区复制

use pulldown_cmark::{Alignment, Event, HeadingLevel, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;

use crate::presentation::links::{dict_link_from_dest, DictLink, LinkKind};
use crate::presentation::markdown::{
    heading_matches_note_name, short_url_label, strip_emoji, DisplayMarkdown,
};

use super::markdown::{
    align_cell, append_inline_code_mode, append_text_mode, border_line, current_hang,
    current_style, ensure_blank_gap, ensure_line_start, ensure_newline, fit_columns, line_plain,
    write_line_prefix, ListState, MdLine, TableBuild, TableRow,
};
use super::paint::wrap_spans_links_hanging;
use super::UiState;

/// 表格单列低于这个可读宽度时，整表降级为每行一张小卡片。
const MIN_READABLE_COL: usize = 8;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TocEntry {
    pub(super) level: u8,
    pub(super) title: String,
    /// 在渲染后的正文行列表中的索引（不含目录本身）。
    pub(super) line: usize,
}

#[derive(Clone, Debug)]
pub(super) struct RenderedLine {
    pub(super) spans: Vec<Span<'static>>,
    pub(super) links: Vec<Option<DictLink>>,
    pub(super) plain: String,
}

impl RenderedLine {
    pub(super) fn empty() -> Self {
        Self {
            spans: Vec::new(),
            links: Vec::new(),
            plain: String::new(),
        }
    }

    pub(super) fn from_spans_links(
        spans: Vec<Span<'static>>,
        mut links: Vec<Option<DictLink>>,
    ) -> Self {
        links.resize(spans.len(), None);
        let plain = line_plain(&spans);
        Self {
            spans,
            links,
            plain,
        }
    }

    pub(super) fn from_spans(spans: Vec<Span<'static>>) -> Self {
        let len = spans.len();
        Self::from_spans_links(spans, vec![None; len])
    }
}

pub(super) struct RenderedDoc {
    pub(super) frontmatter: Frontmatter,
    pub(super) lines: Vec<RenderedLine>,
    pub(super) toc: Vec<TocEntry>,
}

/// 剥离文件开头的 YAML frontmatter（--- ... ---），解析 date 与 summary。
/// 未闭合或不存在时原样返回全文。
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
            let body = after_open[offset..].trim_start_matches(['\r', '\n']);
            return (fm, body);
        }
        if let Some((key, val)) = line.split_once(':') {
            let key = key.trim();
            let val = unquote_yaml(val.trim());
            match key {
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
    let (lines, toc) = render_reader_markdown(ui, body, width.max(1), Some(note_name), false);
    RenderedDoc {
        frontmatter,
        lines,
        toc,
    }
}

/// 渲染任务/cron 里的 markdown 段落，复用同一套阅读排版（含链接、长 URL 折叠与宽表降级）。
pub(super) fn render_markdown_lines(
    ui: &UiState,
    text: &str,
    width: usize,
) -> Vec<RenderedLine> {
    // 任务卡/cron 的段落是面板自己注入的正文：里面作者写的小节标题是二级，
    // 不能和面板章节（笔记页的「▍01 职责」）长得一样。
    let (lines, _) = render_reader_markdown(ui, text, width.max(1), None, true);
    lines
}

fn render_reader_markdown(
    ui: &UiState,
    text: &str,
    width: usize,
    skip_matching_h1: Option<&str>,
    nested_headings: bool,
) -> (Vec<RenderedLine>, Vec<TocEntry>) {
    let base = Style::default().fg(ui.palette.body);
    let markdown = DisplayMarkdown::new(text);
    let note_links = ui.note_links;
    let snapshot = ui.hub_notes.snapshot();
    let is_missing = |name: &str| snapshot.missing(name).unwrap_or(false);

    let mut out: Vec<RenderedLine> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut draft: Vec<MdLine> = vec![MdLine::new(0)];
    let mut styles = vec![base];
    let mut list_stack: Vec<ListState> = Vec::new();
    let mut quote_depth = 0usize;
    let mut item_depth = 0usize;
    let mut in_code_block = false;
    let mut link_stack: Vec<Option<DictLink>> = vec![None];
    let mut at_line_start = true;
    let mut table: Option<TableBuild> = None;

    let mut seen_body = false;
    let mut active_heading: Option<u8> = None;
    let mut pending_h1_buf: Option<String> = None;
    let mut after_heading = false;
    let mut item_loose: Vec<bool> = Vec::new();
    let mut h2_count: usize = 0;
    let mut item_keyword = false;
    let mut list_loose: Vec<bool> = Vec::new();
    let mut pending_paragraph_gap = false;

    for event in markdown.events() {
        if let Some(buf) = pending_h1_buf.as_mut() {
            match event {
                Event::Text(t) | Event::Code(t) => {
                    buf.push_str(&strip_emoji(t.as_ref(), true));
                    continue;
                }
                Event::SoftBreak | Event::HardBreak => {
                    buf.push(' ');
                    continue;
                }
                Event::End(TagEnd::Heading(_)) => {
                    let title = pending_h1_buf.take().unwrap_or_default();
                    let skip = skip_matching_h1
                        .is_some_and(|name| heading_matches_note_name(&title, name));
                    after_heading = false;
                    if !skip && !title.trim().is_empty() {
                        seen_body = true;
                        let style = Style::default()
                            .fg(ui.palette.accent)
                            .add_modifier(Modifier::BOLD);
                        let line_idx = out.len();
                        toc.push(TocEntry {
                            level: 1,
                            title: title.trim().to_string(),
                            line: line_idx,
                        });
                        for row in wrap_spans_links_hanging(
                            vec![Span::styled(title.trim().to_string(), style)],
                            vec![None],
                            width,
                            0,
                        ) {
                            out.push(RenderedLine::from_spans_links(row.spans, row.links));
                        }
                        after_heading = true;
                    }
                    continue;
                }
                _ => continue,
            }
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Strong => {
                    item_keyword = false;
                    let style = current_style(&styles).add_modifier(Modifier::BOLD);
                    let style = if style.fg == Some(ui.palette.body) {
                        style.fg(ui.palette.self_corner)
                    } else {
                        style
                    };
                    styles.push(style);
                }
                Tag::Emphasis => {
                    styles.push(current_style(&styles).add_modifier(Modifier::ITALIC));
                }
                Tag::Strikethrough => {
                    styles.push(current_style(&styles).add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::Link { dest_url, .. } => {
                    item_keyword = false;
                    link_stack.push(dict_link_from_dest(dest_url.as_ref()));
                    styles.push(
                        current_style(&styles)
                            .fg(ui.palette.mention)
                            .add_modifier(Modifier::UNDERLINED),
                    );
                }
                Tag::Heading { level, .. } => {
                    if !seen_body && level == HeadingLevel::H1 && skip_matching_h1.is_some() {
                        pending_h1_buf = Some(String::new());
                        continue;
                    }
                    seen_body = true;
                    after_heading = false;
                    pending_paragraph_gap = false;
                    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
                    at_line_start = true;
                    let lvl = heading_level_num(level);
                    let had_text_before = !out.is_empty()
                        && !out.last().is_some_and(|l| l.plain.is_empty());
                    if had_text_before {
                        out.push(RenderedLine::empty());
                    }
                    // 二级章节是阅读页最高一级的分组边界：标题前多留一行空白，
                    // 用垂直间距把它和正文段落拉开（终端里不能靠字号放大）。
                    // 面板注入的正文里的小节标题不占这一行：它不该比面板章节更重。
                    if lvl == 2 && had_text_before && !nested_headings {
                        out.push(RenderedLine::empty());
                    }
                    active_heading = Some(lvl);
                    item_keyword = false;
                    let style = heading_style(ui, lvl, nested_headings);
                    if let Some(line) = draft.last_mut() {
                        line.heading_level = Some(lvl);
                        match lvl {
                            // 面板正文里的小节标题（h1/h2）：不编号、竖条压成灰色，
                            // 和面板自己的「▍01 结论」一眼分开。
                            1 | 2 if nested_headings => {
                                let bar = Style::default()
                                    .fg(ui.palette.mist)
                                    .add_modifier(Modifier::BOLD);
                                line.push_linked(Span::styled("▍".to_string(), bar), None);
                                at_line_start = false;
                            }
                            2 => {
                                h2_count += 1;
                                let accent = Style::default()
                                    .fg(ui.palette.accent)
                                    .add_modifier(Modifier::BOLD);
                                line.push_linked(
                                    Span::styled("▍".to_string(), accent),
                                    None,
                                );
                                line.push_linked(
                                    Span::styled(format!("{:02} ", h2_count), accent),
                                    None,
                                );
                                at_line_start = false;
                            }
                            3 => {
                                line.push_linked(
                                    Span::styled(
                                        "▸ ".to_string(),
                                        Style::default().fg(ui.palette.dim),
                                    ),
                                    None,
                                );
                                at_line_start = false;
                            }
                            _ => {}
                        }
                    }
                    styles.push(style);
                }
                Tag::Paragraph => {
                    after_heading = false;
                    if pending_paragraph_gap && !list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                    pending_paragraph_gap = false;
                }
                Tag::BlockQuote(_) => {
                    seen_body = true;
                    after_heading = false;
                    if pending_paragraph_gap && !list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                    pending_paragraph_gap = false;
                    ensure_line_start(&mut draft, &mut at_line_start, current_hang(&list_stack));
                    quote_depth = quote_depth.saturating_add(1);
                }
                Tag::List(start) => {
                    seen_body = true;
                    if list_stack.is_empty() {
                        ensure_line_start(&mut draft, &mut at_line_start, 0);
                        if !after_heading && (draft.iter().any(|l| !l.spans.is_empty()) || !out.is_empty()) {
                            ensure_blank_gap(&mut draft);
                        }
                    }
                    after_heading = false;
                    pending_paragraph_gap = false;
                    list_loose.push(false);
                    list_stack.push(ListState {
                        ordered: start,
                        next: start.unwrap_or(1),
                        item_hang: 0,
                    });
                    ensure_line_start(&mut draft, &mut at_line_start, current_hang(&list_stack));
                }
                Tag::Item => {
                    seen_body = true;
                    after_heading = false;
                    ensure_line_start(&mut draft, &mut at_line_start, 0);
                    if list_loose.last().copied().unwrap_or(false) {
                        ensure_blank_gap(&mut draft);
                    }
                    pending_paragraph_gap = false;
                    item_depth = item_depth.saturating_add(1);
                    item_loose.push(false);
                    write_line_prefix(
                        ui,
                        &mut draft,
                        quote_depth,
                        &mut list_stack,
                        item_depth,
                        true,
                    );
                    at_line_start = false;
                    item_keyword = true;
                }
                Tag::CodeBlock(_) => {
                    seen_body = true;
                    after_heading = false;
                    if pending_paragraph_gap && !list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                    pending_paragraph_gap = false;
                    if table.is_none() {
                        ensure_line_start(&mut draft, &mut at_line_start, 0);
                    }
                    in_code_block = true;
                    styles.push(current_style(&styles).fg(ui.palette.summary));
                }
                Tag::Table(alignments) => {
                    seen_body = true;
                    after_heading = false;
                    if pending_paragraph_gap && !list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                    pending_paragraph_gap = false;
                    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
                    at_line_start = true;
                    table = Some(TableBuild::new(alignments));
                }
                Tag::TableHead => {
                    if let Some(t) = table.as_mut() {
                        t.in_head = true;
                    }
                }
                Tag::TableRow => {
                    if let Some(t) = table.as_mut() {
                        t.current_row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(t) = table.as_mut() {
                        t.current_cell.clear();
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Strong
                | TagEnd::Emphasis
                | TagEnd::Strikethrough
                | TagEnd::Link
                | TagEnd::CodeBlock => {
                    if styles.len() > 1 {
                        styles.pop();
                    }
                    if matches!(tag, TagEnd::Link) {
                        link_stack.pop();
                    }
                    if matches!(tag, TagEnd::CodeBlock) {
                        in_code_block = false;
                        if table.is_none() {
                            ensure_newline(&mut draft, &mut at_line_start, 0);
                            if list_stack.is_empty() {
                                ensure_blank_gap(&mut draft);
                            }
                        }
                    }
                }
                TagEnd::Heading(_) => {
                    if styles.len() > 1 {
                        styles.pop();
                    }
                    active_heading = None;
                    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
                    at_line_start = true;
                    after_heading = true;
                }
                TagEnd::Paragraph => {
                    if table.is_none() {
                        ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                        if list_stack.is_empty() {
                            ensure_blank_gap(&mut draft);
                        } else {
                            if let Some(loose) = item_loose.last_mut() {
                                *loose = true;
                            }
                            pending_paragraph_gap = true;
                        }
                    }
                }
                TagEnd::BlockQuote(_) => {
                    quote_depth = quote_depth.saturating_sub(1);
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                    if list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                }
                TagEnd::Item => {
                    item_keyword = false;
                    item_depth = item_depth.saturating_sub(1);
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                    let was_loose = item_loose.pop().unwrap_or(false);
                    if let Some(flag) = list_loose.last_mut() {
                        *flag |= was_loose;
                    }
                    pending_paragraph_gap = false;
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    list_loose.pop();
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                    if list_stack.is_empty() {
                        ensure_blank_gap(&mut draft);
                    }
                }
                TagEnd::TableCell => {
                    if let Some(t) = table.as_mut() {
                        t.current_row.push(std::mem::take(&mut t.current_cell));
                    }
                }
                TagEnd::TableRow => {
                    if let Some(t) = table.as_mut() {
                        t.push_row();
                    }
                }
                TagEnd::TableHead => {
                    if let Some(t) = table.as_mut() {
                        if !t.current_row.is_empty() {
                            t.push_row();
                        }
                        t.in_head = false;
                    }
                }
                TagEnd::Table => {
                    if let Some(mut built) = table.take() {
                        built.push_row();
                        if !after_heading
                            && !out.is_empty()
                            && !out.last().is_some_and(|l| l.plain.is_empty())
                        {
                            out.push(RenderedLine::empty());
                        }
                        render_table_adaptive(ui, built, width, &is_missing, &mut out);
                        if !out.last().is_some_and(|l| l.plain.is_empty()) {
                            out.push(RenderedLine::empty());
                        }
                        after_heading = false;
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                if !t.trim().is_empty() {
                    seen_body = true;
                }
                let style = current_style(&styles);
                let link = link_stack.last().cloned().flatten();
                let mut cleaned = strip_emoji(t.as_ref(), !in_code_block);
                if active_heading.is_none()
                    && link.as_ref().is_some_and(|l| l.kind == LinkKind::Url)
                    && (cleaned.starts_with("http://") || cleaned.starts_with("https://"))
                {
                    cleaned = short_url_label(&cleaned);
                }
                // 列表条目开头的「关键词：」当小标题：加粗提亮，后面的说明保持正文。
                if item_keyword {
                    item_keyword = false;
                    if active_heading.is_none() && !in_code_block && link.is_none() {
                        if let Some((keyword, rest)) = split_item_keyword(&cleaned) {
                            let keyword_style = style
                                .fg(ui.palette.self_corner)
                                .add_modifier(Modifier::BOLD);
                            append_text_mode(
                                ui,
                                &mut draft,
                                table.as_mut(),
                                &mut list_stack,
                                quote_depth,
                                item_depth,
                                &mut at_line_start,
                                keyword,
                                keyword_style,
                                false,
                                None,
                                note_links,
                                false,
                                true,
                            );
                            if !rest.is_empty() {
                                append_text_mode(
                                    ui,
                                    &mut draft,
                                    table.as_mut(),
                                    &mut list_stack,
                                    quote_depth,
                                    item_depth,
                                    &mut at_line_start,
                                    rest,
                                    style,
                                    false,
                                    None,
                                    note_links,
                                    false,
                                    true,
                                );
                            }
                            continue;
                        }
                    }
                }
                append_text_mode(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    &cleaned,
                    style,
                    false,
                    link,
                    note_links, false, true);
            }
            Event::Code(code) => {
                seen_body = true;
                item_keyword = false;
                append_inline_code_mode(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    code.as_ref(),
                    current_style(&styles),
                    note_links, false);
            }
            Event::SoftBreak => {
                if let Some(t) = table.as_mut() {
                    t.current_cell.push(Span::raw("\n"), None);
                } else if in_code_block {
                    ensure_newline(&mut draft, &mut at_line_start, 0);
                } else {
                    ensure_newline(
                        &mut draft,
                        &mut at_line_start,
                        current_hang(&list_stack),
                    );
                }
            }
            Event::HardBreak => {
                if let Some(t) = table.as_mut() {
                    t.current_cell.push(Span::raw("\n"), None);
                } else {
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                }
            }
            Event::Rule => {
                if table.is_none() {
                    seen_body = true;
                    ensure_line_start(&mut draft, &mut at_line_start, 0);
                    if let Some(line) = draft.last_mut() {
                        line.push_linked(
                            Span::styled("─".repeat(12), Style::default().fg(ui.palette.dim)),
                            None,
                        );
                    }
                    ensure_newline(&mut draft, &mut at_line_start, 0);
                }
            }
            Event::TaskListMarker(checked) => {
                seen_body = true;
                let mark = if checked { "[x] " } else { "[ ] " };
                append_text_mode(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    mark,
                    current_style(&styles).fg(ui.palette.summary),
                    false,
                    link_stack.last().cloned().flatten(),
                    false, false, true);
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                seen_body = true;
                append_text_mode(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    raw.as_ref(),
                    current_style(&styles),
                    false,
                    link_stack.last().cloned().flatten(),
                    note_links, false, true);
            }
            _ => {}
        }
    }

    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
    while out.last().is_some_and(|l| l.plain.is_empty()) {
        out.pop();
    }
    soften_inline_code(ui, &mut out);
    (out, toc)
}

/// 列表条目开头的「关键词：」：在首个冒号处断开，只加粗前面那截小标题。
fn split_item_keyword(text: &str) -> Option<(&str, &str)> {
    const MAX_KEYWORD_COLS: usize = 24;
    let mut width = 0usize;
    for (i, ch) in text.char_indices() {
        if ch == '\n' {
            return None;
        }
        let end = i + ch.len_utf8();
        if ch == '：' || ch == ':' {
            return (width >= 2 && width <= MAX_KEYWORD_COLS)
                .then(|| (&text[..end], &text[end..]));
        }
        width += UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if width > MAX_KEYWORD_COLS {
            return None;
        }
    }
    None
}

/// 阅读页的行内代码降到辅助层级：去掉黑底胶囊、字色压到灰，别抢正文的眼。
/// 代码同时挂了链接时（整名笔记／任务号），统一成正文链接的蓝 + 下划线。
fn soften_inline_code(ui: &UiState, out: &mut [RenderedLine]) {
    let no_code_background = matches!(ui.palette.code_bg, Color::Reset);
    for line in out.iter_mut() {
        let links = &line.links;
        for (idx, span) in line.spans.iter_mut().enumerate() {
            let linked = links.get(idx).is_some_and(|link| link.is_some());
            if no_code_background {
                // Palettes without a capsule background still need linked inline
                // code (note names/task ids) to carry the unified link style.
                if linked {
                    span.style = Style::default()
                        .fg(ui.palette.mention)
                        .add_modifier(Modifier::UNDERLINED);
                }
                continue;
            }
            if span.style.bg != Some(ui.palette.code_bg) {
                continue;
            }
            span.style = if linked {
                Style::default()
                    .fg(ui.palette.mention)
                    .add_modifier(Modifier::UNDERLINED)
            } else {
                Style::default().fg(ui.palette.mist)
            };
        }
    }
}

fn flush_draft(
    draft: &mut Vec<MdLine>,
    out: &mut Vec<RenderedLine>,
    toc: &mut Vec<TocEntry>,
    width: usize,
    dim: Color,
    is_missing: &dyn Fn(&str) -> bool,
) {
    let lines = std::mem::take(draft);
    draft.push(MdLine::new(0));
    let mut trimmed = lines;
    while trimmed.last().is_some_and(|l| l.spans.is_empty()) {
        trimmed.pop();
    }
    for mut line in trimmed {
        if line.spans.is_empty() {
            if !out.last().is_some_and(|l| l.plain.is_empty()) {
                out.push(RenderedLine::empty());
            }
            continue;
        }
        line.dim_missing_notes(dim, &mut |name| is_missing(name));
        if let Some(level) = line.heading_level {
            if level <= 3 {
                let raw = line_plain(&line.spans);
                let title = raw
                    .trim()
                    .trim_start_matches('▍')
                    .trim_start_matches('▸')
                    .trim()
                    .to_string();
                if !title.is_empty() {
                    toc.push(TocEntry {
                        level,
                        title,
                        line: out.len(),
                    });
                }
            }
        }
        for row in wrap_spans_links_hanging(line.spans, line.links, width.max(1), line.hang) {
            out.push(RenderedLine::from_spans_links(row.spans, row.links));
        }
    }
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn heading_style(ui: &UiState, level: u8, nested: bool) -> Style {
    if nested && level <= 2 {
        return Style::default()
            .fg(ui.palette.self_corner)
            .add_modifier(Modifier::BOLD);
    }
    match level {
        1 => Style::default()
            .fg(ui.palette.accent)
            .add_modifier(Modifier::BOLD),
        2 => Style::default()
            .fg(ui.palette.self_corner)
            .add_modifier(Modifier::BOLD),
        _ => Style::default()
            .fg(ui.palette.summary)
            .add_modifier(Modifier::BOLD),
    }
}


fn render_table_adaptive(
    ui: &UiState,
    table: TableBuild,
    width: usize,
    is_missing: &dyn Fn(&str) -> bool,
    out: &mut Vec<RenderedLine>,
) {
    let columns = table.alignments.len().max(
        table
            .rows
            .iter()
            .map(|r| r.cells.len())
            .max()
            .unwrap_or(0),
    );
    if columns == 0 || table.rows.is_empty() {
        return;
    }
    let mut desired = vec![1usize; columns];
    for row in &table.rows {
        for (idx, cell) in row.cells.iter().enumerate() {
            desired[idx] = desired[idx].max(cell.width().max(1));
        }
    }
    let widths = fit_columns(&desired, columns, width.max(1));
    let should_card = columns >= 2
        && (width < columns * 10
            || desired
                .iter()
                .zip(widths.iter())
                .any(|(&d, &w)| d >= MIN_READABLE_COL && w < MIN_READABLE_COL));

    if should_card {
        render_table_as_cards(ui, table, columns, width.max(1), is_missing, out);
    } else {
        render_table_boxed(ui, table, columns, &widths, is_missing, out);
    }
}

fn render_table_as_cards(
    ui: &UiState,
    table: TableBuild,
    columns: usize,
    width: usize,
    is_missing: &dyn Fn(&str) -> bool,
    out: &mut Vec<RenderedLine>,
) {
    let headers: Vec<String> = table
        .rows
        .first()
        .filter(|r| r.is_header)
        .map(|r| {
            (0..columns)
                .map(|c| {
                    r.cells
                        .get(c)
                        .map(|cell| cell.plain().trim().to_string())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_else(|| vec![String::new(); columns]);

    let data_rows: Vec<&TableRow> = table.rows.iter().filter(|r| !r.is_header).collect();
    let title_style = Style::default()
        .fg(ui.palette.self_corner)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(ui.palette.dim);
    let marker_style = Style::default().fg(ui.palette.accent);

    for (row_idx, row) in data_rows.iter().enumerate() {
        let mut head_line = MdLine::new(2);
        head_line.push_linked(Span::styled("▪ ".to_string(), marker_style), None);
        if let Some(first_cell) = row.cells.first() {
            for (span, link) in first_cell.spans.iter().zip(first_cell.links.iter()) {
                let s = if span.style.fg == Some(ui.palette.body) || span.style.fg.is_none() {
                    span.style.patch(title_style)
                } else {
                    span.style.add_modifier(Modifier::BOLD)
                };
                head_line.push_linked(Span::styled(span.content.to_string(), s), link.clone());
            }
        }
        head_line.dim_missing_notes(ui.palette.dim, &mut |name| is_missing(name));
        for wrapped in wrap_spans_links_hanging(head_line.spans, head_line.links, width, 2) {
            out.push(RenderedLine::from_spans_links(wrapped.spans, wrapped.links));
        }

        for col in 1..columns {
            let Some(cell) = row.cells.get(col) else {
                continue;
            };
            if cell.plain().trim().is_empty() {
                continue;
            }
            let mut field_line = MdLine::new(4);
            let col_name = headers.get(col).map(String::as_str).unwrap_or("");
            let prefix = if col_name.is_empty() {
                "  ".to_string()
            } else {
                format!("  {col_name}：")
            };
            field_line.push_linked(Span::styled(prefix, label_style), None);
            for (span, link) in cell.spans.iter().zip(cell.links.iter()) {
                field_line.push_linked(span.clone(), link.clone());
            }
            field_line.dim_missing_notes(ui.palette.dim, &mut |name| is_missing(name));
            for wrapped in wrap_spans_links_hanging(field_line.spans, field_line.links, width, 4) {
                out.push(RenderedLine::from_spans_links(wrapped.spans, wrapped.links));
            }
        }

        if row_idx + 1 < data_rows.len() {
            out.push(RenderedLine::empty());
        }
    }
}

fn render_table_boxed(
    ui: &UiState,
    table: TableBuild,
    columns: usize,
    widths: &[usize],
    is_missing: &dyn Fn(&str) -> bool,
    out: &mut Vec<RenderedLine>,
) {
    let border = Style::default().fg(ui.palette.dim);
    let row_sep = Style::default()
        .fg(ui.palette.dim)
        .add_modifier(Modifier::DIM);

    // 预先折好所有行，判断是否包含多行数据行：多行表在数据行间加淡横线，单行表保持紧凑。
    let mut wrapped_rows = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let mut wrapped_cells = Vec::with_capacity(columns);
        let mut height = 1usize;
        for col in 0..columns {
            let mut cell = row.cells.get(col).cloned().unwrap_or_default();
            if row.is_header {
                for span in &mut cell.spans {
                    span.style = span
                        .style
                        .fg(ui.palette.summary)
                        .add_modifier(Modifier::BOLD);
                }
                cell.links = vec![None; cell.spans.len()];
            } else {
                let mut dl = MdLine {
                    spans: cell.spans,
                    links: cell.links,
                    hang: 0,
                    heading_level: None,
                };
                dl.dim_missing_notes(ui.palette.dim, &mut |name| is_missing(name));
                cell.spans = dl.spans;
                cell.links = dl.links;
            }
            let wrapped =
                wrap_spans_links_hanging(cell.spans, cell.links, widths[col].max(1), 0);
            height = height.max(wrapped.len().max(1));
            wrapped_cells.push(wrapped);
        }
        wrapped_rows.push((row.is_header, wrapped_cells, height));
    }
    let has_multiline_data = wrapped_rows
        .iter()
        .any(|(is_header, _, height)| !is_header && *height > 1);

    out.push(RenderedLine::from_spans(border_line(
        widths, '┌', '┬', '┐', '─', border,
    )));
    let total_rows = wrapped_rows.len();
    for (index, (is_header, wrapped_cells, height)) in wrapped_rows.into_iter().enumerate() {
        for line_no in 0..height {
            let mut line = vec![Span::styled("│", border)];
            let mut line_links: Vec<Option<DictLink>> = vec![None];
            for col in 0..columns {
                line.push(Span::styled(" ", border));
                line_links.push(None);
                let (content, content_links) = wrapped_cells[col]
                    .get(line_no)
                    .map(|r| (r.spans.clone(), r.links.clone()))
                    .unwrap_or_default();
                let align = table
                    .alignments
                    .get(col)
                    .copied()
                    .unwrap_or(Alignment::None);
                let (aligned, aligned_links) =
                    align_cell(content, content_links, widths[col], align);
                line.extend(aligned);
                line_links.extend(aligned_links);
                line.push(Span::styled(" ", border));
                line_links.push(None);
                line.push(Span::styled("│", border));
                line_links.push(None);
            }
            out.push(RenderedLine::from_spans_links(line, line_links));
        }
        if is_header {
            out.push(RenderedLine::from_spans(border_line(
                widths, '├', '┼', '┤', '─', border,
            )));
        } else if has_multiline_data && index + 1 < total_rows {
            out.push(RenderedLine::from_spans(border_line(
                widths, '├', '┼', '┤', '─', row_sep,
            )));
        }
        if index + 1 == total_rows {
            out.push(RenderedLine::from_spans(border_line(
                widths, '└', '┴', '┘', '─', border,
            )));
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tui::state;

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
        let mut ui = state::bare("tester");
        ui.note_links = true;
        let text = "---\ndate: 2026-12-18\nsummary: 口味\n---\n# 口味\n\n## 职责\n内容一\n\n### 细节\n内容二\n\n## 回话\n内容三";
        let doc = render_note_doc(&ui, "R-Rumi-口味", text, 80);
        assert_eq!(doc.frontmatter.date, "2026-12-18");
        assert!(
            !doc.lines.iter().any(|l| l.plain.trim() == "口味"),
            "与笔记名重复的首个 H1 应被去重"
        );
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
        let mut ui = state::bare("tester");
        ui.note_links = true;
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
        let ui = state::bare("tester");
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
        let ui = state::bare("tester");
        let compact = "| 会话 | 状态 |\n| --- | --- |\n| 下单 | 进行中 |\n| 结算 | 进行中 |\n";
        let compact_doc = render_note_doc(&ui, "P-紧凑", compact, 60);
        let compact_seps = compact_doc
            .lines
            .iter()
            .filter(|l| l.plain.starts_with('├'))
            .count();
        assert_eq!(compact_seps, 1, "单行表只在表头下方画一条横线");

        let multiline = "| 会话 | 下一步 |\n| --- | --- |\n| 下单 | 修复提交后重新构建包并完成真机回归与全量验证 |\n| 结算 | 按规则执行目录迁移并回报待产品口径项 |\n";
        let multi_doc = render_note_doc(&ui, "P-多行", multiline, 36);
        let multi_seps = multi_doc
            .lines
            .iter()
            .filter(|l| l.plain.starts_with('├'))
            .count();
        assert_eq!(multi_seps, 2, "多行表在数据行之间应插入淡分隔线");
    }

    #[test]
    fn renders_blocks_with_single_blank_lines_and_preserved_indentation() {
        let ui = super::super::state::bare("tester");
        let sample = "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n\n- 紧排一\n- 紧排二\n  - 嵌套甲\n  - 嵌套乙\n- 紧排三\n\n分隔段。\n\n- 松散一\n\n- 松散二\n\n> 引用第一行\n> 引用第二行\n\n```rust\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n```\n\n## 标题\n标题后正文。\n\n| 列一 | 列二 |\n| --- | --- |\n| 甲 | 乙 |\n";
        let rendered = render_markdown_lines(&ui, sample, 120);
        let text = rendered
            .iter()
            .map(|line| line.plain.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            text,
            "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n• 紧排一\n• 紧排二\n  - 嵌套甲\n  - 嵌套乙\n• 紧排三\n\n分隔段。\n\n• 松散一\n\n• 松散二\n\n│ 引用第一行\n│ 引用第二行\n\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n\n▍标题\n标题后正文。\n\n┌──────┬──────┐\n│ 列一 │ 列二 │\n├──────┼──────┤\n│ 甲   │ 乙   │\n└──────┴──────┘"
        );
    }

    #[test]
    fn panel_injected_markdown_headings_drop_the_chapter_serial_and_the_extra_gap() {
        let ui = super::super::state::bare("tester");
        // 笔记页的 h2 是页面章节：带两位序号、前面留两行空白。
        let note = render_note_doc(&ui, "P-对照", "## 职责\n\n正文。\n", 80);
        let note_text = note
            .lines
            .iter()
            .map(|line| line.plain.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(note_text, "▍01 职责\n正文。", "{note_text}");
        assert_eq!(note.toc[0].title, "01 职责");

        // 任务卡/cron 面板注入的正文里的小节标题是二级：不编号、不多留空白，
        // 不和面板自己的「▍02 任务说明」混成同一层。
        let content = render_markdown_lines(&ui, "前一段。\n\n## 实际交付物\n\n后一段。\n", 80);
        let content_text = content
            .iter()
            .map(|line| line.plain.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            content_text,
            "前一段。\n\n▍实际交付物\n后一段。",
            "{content_text}"
        );
        let bar = content[2].spans.first().expect("小节标题应有竖条");
        assert!(bar.content.starts_with("▍"), "章节竖条应在标题行首：{:?}", bar.content);
        assert_eq!(bar.style.fg, Some(ui.palette.mist), "竖条压成灰色");
    }

    #[test]
    fn list_item_keyword_is_bolded_and_inline_code_is_softened() {
        let mut ui = super::super::state::bare("tester");
        ui.note_links = true;
        let doc = render_note_doc(
            &ui,
            "P-样式",
            "- 建卡仅限：改代码（落 `src/`）\n- 普通条目没有冒号时保持原样\n",
            80,
        );
        let keyword_span = doc.lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("建卡仅限"))
            .expect("应有开头关键词 span");
        assert!(
            keyword_span.style.add_modifier.contains(Modifier::BOLD),
            "条目开头关键词应加粗成小标题：{:?}",
            keyword_span.style
        );
        assert_eq!(keyword_span.style.fg, Some(ui.palette.self_corner));

        let code_span = doc.lines[0]
            .spans
            .iter()
            .find(|span| span.content.contains("src/"))
            .expect("应有行内代码 span");
        assert_eq!(code_span.style.bg, None, "行内代码不再带黑底胶囊");
        assert_eq!(
            code_span.style.fg,
            Some(ui.palette.mist),
            "行内代码字色压到灰，不抢正文"
        );
    }

    #[test]
    fn inline_code_task_link_uses_unified_link_style() {
        let mut ui = super::super::state::bare("tester");
        ui.note_links = true;
        let doc = render_note_doc(&ui, "P-链接", "- 关联：`abcdef12-34` 这张卡\n", 80);
        let linked = doc
            .lines
            .iter()
            .map(|line| line.spans.iter().zip(line.links.iter()))
            .flatten()
            .find(|(span, link)| span.content.contains("abcdef12-34") && link.is_some());
        let Some((span, _)) = linked else {
            panic!("反引号里的任务号应挂链接");
        };
        assert_eq!(span.style.fg, Some(ui.palette.mention));
        assert!(
            span.style.add_modifier.contains(Modifier::UNDERLINED),
            "链接统一为强调色 + 下划线：{:?}",
            span.style
        );
        assert_eq!(span.style.bg, None);
    }
}
