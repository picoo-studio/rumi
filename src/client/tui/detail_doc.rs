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
use unicode_width::UnicodeWidthStr;

use crate::presentation::glossary::{hash_term_start, marked_term_at};
use crate::presentation::links::{
    bare_link_at, cron_name_at, dict_link_from_dest, note_name_at, rule_code_link, task_id_at,
    DictLink, LinkKind,
};
use crate::presentation::markdown::DisplayMarkdown;

use super::markdown::{line_plain, strip_emoji};
use super::paint::{span_width, wrap_spans_links_hanging};
use super::{lead_boundary, UiState};

/// 表格单列低于这个可读宽度时，整表降级为每行一张小卡片。
const MIN_READABLE_COL: usize = 8;
/// URL 显示宽度超过此值时折叠为短标签。
const LONG_URL_WIDTH: usize = 42;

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

/// 把超长 URL 折叠为短标签（如 aide.maxiot.com ↗），保留原目标用于点击打开。
pub(super) fn short_url_label(url: &str) -> String {
    if UnicodeWidthStr::width(url) <= LONG_URL_WIDTH {
        return url.to_string();
    }
    if let Some(after_scheme) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        let host_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let host = after_scheme[..host_end]
            .strip_prefix("www.")
            .unwrap_or(&after_scheme[..host_end]);
        if !host.is_empty() {
            return format!("{host} ↗");
        }
    }
    let prefix: String = url.chars().take(32).collect();
    format!("{prefix}… ↗")
}

/// 渲染笔记全文：剥离 frontmatter、去重首 H1、分层标题、提取目录、窄栏表格降级卡片。
pub(super) fn render_note_doc(
    ui: &UiState,
    note_name: &str,
    text: &str,
    width: usize,
) -> RenderedDoc {
    let (frontmatter, body) = strip_frontmatter(text);
    let (lines, toc) = render_reader_markdown(ui, body, width.max(1), Some(note_name));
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
    let (lines, _) = render_reader_markdown(ui, text, width.max(1), None);
    lines
}

fn heading_matches_note_name(heading: &str, note_name: &str) -> bool {
    let h = heading.trim();
    let n = note_name.trim().strip_suffix(".md").unwrap_or(note_name.trim());
    if h.is_empty() || n.is_empty() {
        return false;
    }
    if h == n {
        return true;
    }
    fn strip_prefix(s: &str) -> &str {
        s.strip_prefix("P-")
            .or_else(|| s.strip_prefix("R-"))
            .or_else(|| s.strip_prefix("A-"))
            .unwrap_or(s)
    }
    let hs = strip_prefix(h);
    let ns = strip_prefix(n);
    hs == ns || n.ends_with(&format!("-{hs}"))
}

struct DraftLine {
    spans: Vec<Span<'static>>,
    links: Vec<Option<DictLink>>,
    hang: usize,
    heading_level: Option<u8>,
}

impl DraftLine {
    fn new(hang: usize) -> Self {
        Self {
            spans: Vec::new(),
            links: Vec::new(),
            hang,
            heading_level: None,
        }
    }

    fn push_linked(&mut self, span: Span<'static>, link: Option<DictLink>) {
        self.spans.push(span);
        self.links.push(link);
    }

    fn extend_linked(
        &mut self,
        pieces: impl IntoIterator<Item = (Span<'static>, Option<DictLink>)>,
    ) {
        for (span, link) in pieces {
            self.push_linked(span, link);
        }
    }

    fn dim_missing_notes(&mut self, dim: Color, missing_note: &dyn Fn(&str) -> bool) {
        let text = line_plain(&self.spans);
        let mut ranges = text
            .char_indices()
            .filter_map(|(start, _)| {
                let (end, name) = note_name_at(&text, start)?;
                missing_note(name.strip_suffix(".md").unwrap_or(name)).then_some((start, end))
            })
            .peekable();
        if ranges.peek().is_none() {
            return;
        }
        let mut offset = 0;
        let spans = std::mem::take(&mut self.spans);
        let links = std::mem::take(&mut self.links);
        for (span, link) in spans.into_iter().zip(links) {
            let content = span.content.as_ref();
            let end = offset + content.len();
            let mut at = offset;
            while let Some(&(start, stop)) = ranges.peek().filter(|(start, _)| *start < end) {
                if at < start {
                    self.push_linked(
                        Span::styled(content[at - offset..start - offset].to_owned(), span.style),
                        link.clone(),
                    );
                }
                let from = at.max(start);
                at = stop.min(end);
                if from < at {
                    self.push_linked(
                        Span::styled(
                            content[from - offset..at - offset].to_owned(),
                            span.style.fg(dim),
                        ),
                        link.clone(),
                    );
                }
                if stop > end {
                    break;
                }
                ranges.next();
            }
            if at == offset {
                self.push_linked(span, link);
            } else if at < end {
                self.push_linked(
                    Span::styled(content[at - offset..].to_owned(), span.style),
                    link,
                );
            }
            offset = end;
        }
    }
}

struct ListState {
    ordered: Option<u64>,
    next: u64,
    item_hang: usize,
}

#[derive(Default, Clone)]
struct TableCell {
    spans: Vec<Span<'static>>,
    links: Vec<Option<DictLink>>,
}

impl TableCell {
    fn push(&mut self, span: Span<'static>, link: Option<DictLink>) {
        self.spans.push(span);
        self.links.push(link);
    }

    fn extend_linked(
        &mut self,
        pieces: impl IntoIterator<Item = (Span<'static>, Option<DictLink>)>,
    ) {
        for (span, link) in pieces {
            self.push(span, link);
        }
    }

    fn clear(&mut self) {
        self.spans.clear();
        self.links.clear();
    }

    fn width(&self) -> usize {
        span_width(&self.spans)
    }

    fn plain(&self) -> String {
        line_plain(&self.spans)
    }
}

struct TableRow {
    is_header: bool,
    cells: Vec<TableCell>,
}

struct TableBuild {
    alignments: Vec<Alignment>,
    rows: Vec<TableRow>,
    in_head: bool,
    current_row: Vec<TableCell>,
    current_cell: TableCell,
}

impl TableBuild {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            in_head: false,
            current_row: Vec::new(),
            current_cell: TableCell::default(),
        }
    }

    fn push_row(&mut self) {
        if self.current_row.is_empty() {
            return;
        }
        self.rows.push(TableRow {
            is_header: self.in_head,
            cells: std::mem::take(&mut self.current_row),
        });
    }
}

fn render_reader_markdown(
    ui: &UiState,
    text: &str,
    width: usize,
    skip_matching_h1: Option<&str>,
) -> (Vec<RenderedLine>, Vec<TocEntry>) {
    let base = Style::default().fg(ui.palette.body);
    let markdown = DisplayMarkdown::new(text);
    let note_links = ui.note_links;
    let snapshot = ui.hub_notes.snapshot();
    let is_missing = |name: &str| snapshot.missing(name).unwrap_or(false);

    let mut out: Vec<RenderedLine> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut draft: Vec<DraftLine> = vec![DraftLine::new(0)];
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
                        out.push(RenderedLine::empty());
                    }
                    continue;
                }
                _ => continue,
            }
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Strong => {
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
                    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
                    at_line_start = true;
                    if !out.is_empty() && !out.last().is_some_and(|l| l.plain.is_empty()) {
                        out.push(RenderedLine::empty());
                    }
                    let lvl = heading_level_num(level);
                    active_heading = Some(lvl);
                    let style = heading_style(ui, lvl);
                    if let Some(line) = draft.last_mut() {
                        line.heading_level = Some(lvl);
                        match lvl {
                            2 => {
                                line.push_linked(
                                    Span::styled(
                                        "▍".to_string(),
                                        Style::default()
                                            .fg(ui.palette.accent)
                                            .add_modifier(Modifier::BOLD),
                                    ),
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
                Tag::BlockQuote(_) => {
                    seen_body = true;
                    ensure_line_start(&mut draft, &mut at_line_start, current_hang(&list_stack));
                    quote_depth = quote_depth.saturating_add(1);
                }
                Tag::List(start) => {
                    seen_body = true;
                    if list_stack.is_empty() {
                        ensure_line_start(&mut draft, &mut at_line_start, 0);
                        if draft.iter().any(|l| !l.spans.is_empty()) || !out.is_empty() {
                            ensure_blank_gap(&mut draft);
                        }
                    }
                    list_stack.push(ListState {
                        ordered: start,
                        next: start.unwrap_or(1),
                        item_hang: 0,
                    });
                    ensure_line_start(&mut draft, &mut at_line_start, current_hang(&list_stack));
                }
                Tag::Item => {
                    seen_body = true;
                    ensure_line_start(&mut draft, &mut at_line_start, 0);
                    item_depth = item_depth.saturating_add(1);
                    write_line_prefix(
                        ui,
                        &mut draft,
                        quote_depth,
                        &mut list_stack,
                        item_depth,
                        true,
                    );
                    at_line_start = false;
                }
                Tag::CodeBlock(_) => {
                    seen_body = true;
                    if table.is_none() {
                        ensure_line_start(&mut draft, &mut at_line_start, 0);
                    }
                    in_code_block = true;
                    styles.push(current_style(&styles).fg(ui.palette.summary));
                }
                Tag::Table(alignments) => {
                    seen_body = true;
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
                    out.push(RenderedLine::empty());
                }
                TagEnd::Paragraph => {
                    if table.is_none() {
                        ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                        if list_stack.is_empty() && quote_depth == 0 {
                            ensure_blank_gap(&mut draft);
                        }
                    }
                }
                TagEnd::BlockQuote(_) => {
                    quote_depth = quote_depth.saturating_sub(1);
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                }
                TagEnd::Item => {
                    item_depth = item_depth.saturating_sub(1);
                    ensure_newline(&mut draft, &mut at_line_start, current_hang(&list_stack));
                }
                TagEnd::List(_) => {
                    list_stack.pop();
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
                        if !out.is_empty() && !out.last().is_some_and(|l| l.plain.is_empty()) {
                            out.push(RenderedLine::empty());
                        }
                        render_table_adaptive(ui, built, width, &is_missing, &mut out);
                        if !out.last().is_some_and(|l| l.plain.is_empty()) {
                            out.push(RenderedLine::empty());
                        }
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
                append_text(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    &cleaned,
                    style,
                    link,
                    note_links,
                );
            }
            Event::Code(code) => {
                seen_body = true;
                append_inline_code(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    code.as_ref(),
                    current_style(&styles),
                    note_links,
                );
            }
            Event::SoftBreak => {
                if in_code_block {
                    if table.is_none() {
                        ensure_newline(&mut draft, &mut at_line_start, 0);
                    } else if let Some(t) = table.as_mut() {
                        t.current_cell.push(Span::raw("\n"), None);
                    }
                } else {
                    append_text(
                        ui,
                        &mut draft,
                        table.as_mut(),
                        &mut list_stack,
                        quote_depth,
                        item_depth,
                        &mut at_line_start,
                        " ",
                        current_style(&styles),
                        link_stack.last().cloned().flatten(),
                        false,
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
                append_text(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    mark,
                    current_style(&styles).fg(ui.palette.summary),
                    link_stack.last().cloned().flatten(),
                    false,
                );
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                seen_body = true;
                append_text(
                    ui,
                    &mut draft,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    raw.as_ref(),
                    current_style(&styles),
                    link_stack.last().cloned().flatten(),
                    note_links,
                );
            }
            _ => {}
        }
    }

    flush_draft(&mut draft, &mut out, &mut toc, width, ui.palette.dim, &is_missing);
    while out.last().is_some_and(|l| l.plain.is_empty()) {
        out.pop();
    }
    (out, toc)
}

fn flush_draft(
    draft: &mut Vec<DraftLine>,
    out: &mut Vec<RenderedLine>,
    toc: &mut Vec<TocEntry>,
    width: usize,
    dim: Color,
    is_missing: &dyn Fn(&str) -> bool,
) {
    let lines = std::mem::take(draft);
    draft.push(DraftLine::new(0));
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
        line.dim_missing_notes(dim, is_missing);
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

fn heading_style(ui: &UiState, level: u8) -> Style {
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

fn current_style(styles: &[Style]) -> Style {
    styles.last().copied().unwrap_or_default()
}

fn current_hang(list_stack: &[ListState]) -> usize {
    list_stack.last().map(|l| l.item_hang).unwrap_or(0)
}

fn ensure_line_start(lines: &mut Vec<DraftLine>, at_line_start: &mut bool, hang: usize) {
    if !*at_line_start {
        lines.push(DraftLine::new(hang));
        *at_line_start = true;
    } else if let Some(line) = lines.last_mut() {
        line.hang = hang;
    }
}

fn ensure_newline(lines: &mut Vec<DraftLine>, at_line_start: &mut bool, hang: usize) {
    if lines.last().is_some_and(|l| !l.spans.is_empty()) {
        lines.push(DraftLine::new(hang));
        *at_line_start = true;
    }
}

fn ensure_blank_gap(lines: &mut Vec<DraftLine>) {
    if !lines.iter().any(|l| !l.spans.is_empty()) {
        return;
    }
    let trailing_empty = lines
        .iter()
        .rev()
        .take_while(|l| l.spans.is_empty())
        .count();
    if trailing_empty < 2 {
        lines.push(DraftLine::new(0));
    }
}

fn write_line_prefix(
    ui: &UiState,
    lines: &mut Vec<DraftLine>,
    quote_depth: usize,
    list_stack: &mut [ListState],
    item_depth: usize,
    emit_marker: bool,
) -> usize {
    let Some(line) = lines.last_mut() else {
        return 0;
    };
    if !line.spans.is_empty() {
        return line.hang;
    }
    let mut hang = 0usize;
    if quote_depth > 0 {
        let text = "│ ".repeat(quote_depth);
        hang += UnicodeWidthStr::width(text.as_str());
        line.push_linked(Span::styled(text, Style::default().fg(ui.palette.dim)), None);
    }
    if emit_marker {
        let depth = list_stack.len().saturating_sub(1);
        if let Some(list) = list_stack.last_mut() {
            if depth > 0 {
                let indent = "  ".repeat(depth);
                hang += indent.len();
                line.push_linked(Span::raw(indent), None);
            }
            let marker = if list.ordered.is_some() {
                let number = list.next;
                list.next = list.next.saturating_add(1);
                format!("{number}. ")
            } else if depth % 2 == 1 {
                "- ".to_string()
            } else {
                "• ".to_string()
            };
            hang += UnicodeWidthStr::width(marker.as_str());
            line.push_linked(
                Span::styled(marker, Style::default().fg(ui.palette.summary)),
                None,
            );
            list.item_hang = hang;
        }
    } else if item_depth > 0 {
        let target = list_stack.last().map(|l| l.item_hang).unwrap_or(hang);
        if target > hang {
            line.push_linked(Span::raw(" ".repeat(target - hang)), None);
            hang = target;
        }
    }
    line.hang = hang;
    hang
}

#[allow(clippy::too_many_arguments)]
fn append_text(
    ui: &UiState,
    lines: &mut Vec<DraftLine>,
    table: Option<&mut TableBuild>,
    list_stack: &mut [ListState],
    quote_depth: usize,
    item_depth: usize,
    at_line_start: &mut bool,
    text: &str,
    style: Style,
    link: Option<DictLink>,
    note_links: bool,
) {
    if let Some(t) = table {
        let pieces = paint_inline_reader(ui, text, style, true, note_links)
            .into_iter()
            .map(|(span, inner)| (span, inner.or_else(|| link.clone())));
        t.current_cell.extend_linked(pieces);
        return;
    }
    if text.contains('\n') {
        let ends_nl = text.ends_with('\n');
        for (idx, part) in text.split('\n').enumerate() {
            if idx > 0 {
                ensure_newline(lines, at_line_start, current_hang(list_stack));
            }
            if part.is_empty() {
                continue;
            }
            append_text_line(
                ui,
                lines,
                list_stack,
                quote_depth,
                item_depth,
                at_line_start,
                part,
                style,
                link.clone(),
                note_links,
            );
        }
        if ends_nl {
            ensure_newline(lines, at_line_start, current_hang(list_stack));
        }
        return;
    }
    append_text_line(
        ui,
        lines,
        list_stack,
        quote_depth,
        item_depth,
        at_line_start,
        text,
        style,
        link,
        note_links,
    );
}

#[allow(clippy::too_many_arguments)]
fn append_text_line(
    ui: &UiState,
    lines: &mut Vec<DraftLine>,
    list_stack: &mut [ListState],
    quote_depth: usize,
    item_depth: usize,
    at_line_start: &mut bool,
    text: &str,
    style: Style,
    link: Option<DictLink>,
    note_links: bool,
) {
    if *at_line_start {
        write_line_prefix(ui, lines, quote_depth, list_stack, item_depth, false);
        *at_line_start = false;
    }
    if let Some(line) = lines.last_mut() {
        let pieces = paint_inline_reader(ui, text, style, true, note_links)
            .into_iter()
            .map(|(span, inner)| (span, inner.or_else(|| link.clone())));
        line.extend_linked(pieces);
    }
}

#[allow(clippy::too_many_arguments)]
fn append_inline_code(
    ui: &UiState,
    lines: &mut Vec<DraftLine>,
    table: Option<&mut TableBuild>,
    list_stack: &mut [ListState],
    quote_depth: usize,
    item_depth: usize,
    at_line_start: &mut bool,
    text: &str,
    base: Style,
    note_links: bool,
) {
    let text = strip_emoji(text, false);
    let mut style = base.fg(ui.palette.summary);
    let pad = !matches!(ui.palette.code_bg, Color::Reset);
    if pad {
        style = style.bg(ui.palette.code_bg);
    }
    let target = if note_links {
        let trimmed = text.trim();
        rule_code_link(trimmed)
            .or_else(|| {
                ui.note_named(&text).map(|name| DictLink {
                    kind: LinkKind::Note,
                    target: name,
                })
            })
            .or_else(|| {
                ui.cron_items
                    .iter()
                    .find(|item| item.name == trimmed || item.id == trimmed)
                    .map(|item| DictLink {
                        kind: LinkKind::Cron,
                        target: if item.name.is_empty() {
                            item.id.clone()
                        } else {
                            item.name.clone()
                        },
                    })
            })
            .or_else(|| {
                task_id_at(trimmed, 0)
                    .filter(|(end, _)| *end == trimmed.len())
                    .map(|(_, id)| DictLink {
                        kind: LinkKind::Task,
                        target: id.to_string(),
                    })
            })
    } else {
        None
    };
    let mut spans = Vec::new();
    if pad {
        spans.push((Span::styled(" ", style), None));
    }
    spans.push((Span::styled(text, style), target));
    if pad {
        spans.push((Span::styled(" ", style), None));
    }
    if let Some(t) = table {
        t.current_cell.extend_linked(spans);
        return;
    }
    if *at_line_start {
        write_line_prefix(ui, lines, quote_depth, list_stack, item_depth, false);
        *at_line_start = false;
    }
    if let Some(line) = lines.last_mut() {
        line.extend_linked(spans);
    }
}

/// 阅读视图行内着色：识别词条、笔记名、定时任务名、任务号与裸 URL（超长 URL 自动折叠为短标签）。
fn paint_inline_reader(
    ui: &UiState,
    text: &str,
    base: Style,
    autolink: bool,
    note_links: bool,
) -> Vec<(Span<'static>, Option<DictLink>)> {
    let mut spans = Vec::new();
    let mut i = 0;
    let mut plain = 0;
    let term_style = base.add_modifier(Modifier::UNDERLINED);
    let url_style = base.fg(ui.palette.mention).add_modifier(Modifier::UNDERLINED);
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch == '【' {
            if let Some((end, name)) = marked_term_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                let link = ui
                    .dictionary
                    .lookup(name)
                    .and_then(|entry| entry.link.clone());
                spans.push((Span::styled(name.to_string(), term_style), link));
                i = end;
                plain = i;
                continue;
            }
        }
        if ch == '#' && lead_boundary(text, i) {
            if let Some((end, entry)) = hash_term_start(text, i)
                .and_then(|start| ui.dictionary.match_at(text, start))
            {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    entry.link.clone(),
                ));
                i = end;
                plain = i;
                continue;
            }
        }
        if autolink && text[i..].starts_with("定时任务「") {
            if let Some((end, name)) = cron_name_at(text, i)
                .filter(|(_, name)| ui.cron_items.iter().any(|item| item.name == *name))
            {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                let name_start = i + "定时任务「".len();
                let name_end = name_start + name.len();
                spans.push((Span::styled(text[i..name_start].to_string(), base), None));
                spans.push((
                    Span::styled(text[name_start..name_end].to_string(), term_style),
                    Some(DictLink {
                        kind: LinkKind::Cron,
                        target: name.to_string(),
                    }),
                ));
                spans.push((Span::styled(text[name_end..end].to_string(), base), None));
                i = end;
                plain = end;
                continue;
            }
        }
        if autolink && note_links {
            if let Some((end, link)) = bare_link_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                let raw = &text[i..end];
                if link.kind == LinkKind::Url {
                    spans.push((Span::styled(short_url_label(raw), url_style), Some(link)));
                } else {
                    spans.push((Span::styled(raw.to_string(), term_style), Some(link)));
                }
                i = end;
                plain = end;
                continue;
            }
        }
        if autolink {
            if let Some((end, entry)) = ui.dictionary.match_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    entry.link.clone(),
                ));
                i = end;
                plain = i;
                continue;
            }
        }
        i += ch.len_utf8();
    }
    if plain < text.len() {
        spans.push((Span::styled(text[plain..].to_string(), base), None));
    }
    if spans.is_empty() {
        spans.push((Span::styled(String::new(), base), None));
    }
    spans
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
        let mut head_line = DraftLine::new(2);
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
        head_line.dim_missing_notes(ui.palette.dim, is_missing);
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
            let mut field_line = DraftLine::new(4);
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
            field_line.dim_missing_notes(ui.palette.dim, is_missing);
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
                let mut dl = DraftLine {
                    spans: cell.spans,
                    links: cell.links,
                    hang: 0,
                    heading_level: None,
                };
                dl.dim_missing_notes(ui.palette.dim, is_missing);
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

fn fit_columns(desired: &[usize], columns: usize, total_width: usize) -> Vec<usize> {
    let overhead = 3 * columns + 1;
    let budget = total_width.saturating_sub(overhead).max(columns);
    let mut widths: Vec<usize> = desired.iter().map(|w| (*w).max(1)).collect();
    let mut sum: usize = widths.iter().sum();
    while sum > budget {
        if let Some((index, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > 1)
            .max_by_key(|(_, w)| *w)
        {
            widths[index] -= 1;
            sum -= 1;
        } else {
            break;
        }
    }
    widths
}

fn border_line(
    widths: &[usize],
    left: char,
    mid: char,
    right: char,
    fill: char,
    style: Style,
) -> Vec<Span<'static>> {
    let mut text = String::new();
    text.push(left);
    for (index, width) in widths.iter().enumerate() {
        if index > 0 {
            text.push(mid);
        }
        for _ in 0..(*width + 2) {
            text.push(fill);
        }
    }
    text.push(right);
    vec![Span::styled(text, style)]
}

fn align_cell(
    mut spans: Vec<Span<'static>>,
    mut links: Vec<Option<DictLink>>,
    width: usize,
    align: Alignment,
) -> (Vec<Span<'static>>, Vec<Option<DictLink>>) {
    let content_width = span_width(&spans);
    let pad = width.saturating_sub(content_width);
    if pad == 0 {
        return (spans, links);
    }
    match align {
        Alignment::Right => {
            spans.insert(0, Span::raw(" ".repeat(pad)));
            links.insert(0, None);
        }
        Alignment::Center => {
            let left = pad / 2;
            let right = pad - left;
            if left > 0 {
                spans.insert(0, Span::raw(" ".repeat(left)));
                links.insert(0, None);
            }
            if right > 0 {
                spans.push(Span::raw(" ".repeat(right)));
                links.push(None);
            }
        }
        Alignment::Left | Alignment::None => {
            spans.push(Span::raw(" ".repeat(pad)));
            links.push(None);
        }
    }
    (spans, links)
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
        assert_eq!(doc.toc[0].title, "职责");
        assert_eq!(doc.toc[1].level, 3);
        assert_eq!(doc.toc[1].title, "细节");
        assert_eq!(doc.toc[2].level, 2);
        assert_eq!(doc.toc[2].title, "回话");
    }

    #[test]
    fn collapses_long_bare_url_while_keeping_full_target() {
        let mut ui = state::bare("tester");
        ui.note_links = true;
        let url = "https://aide.maxiot.com/?tenantCode=TNT221031&portfolioCode=POC250807&sessionId=SES_123456";
        let doc = render_note_doc(&ui, "P-测试", &format!("会话：{url}"), 80);
        let line = doc.lines.first().expect("line");
        assert!(line.plain.contains("aide.maxiot.com ↗"), "{}", line.plain);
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
}
