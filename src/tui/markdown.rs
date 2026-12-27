//! TUI Markdown 统一渲染器：聊天正文与详情阅读视图共用一套事件循环与表格渲染。

use pulldown_cmark::{Alignment, Event, HeadingLevel, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::links::{bare_link_at, dict_link_from_dest, note_name_at, task_id_at, DictLink, LinkKind};
use super::md_text::{heading_matches_note_name, short_url_label, strip_emoji, DisplayMarkdown};
use super::paint::{span_width, wrap_spans_links_hanging};
use super::{is_rumi, lead_boundary, token_start, trail_boundary, valid_name, UiState, RUMI};

const MIN_READABLE_COL: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TocEntry {
    pub(super) level: u8,
    pub(super) title: String,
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
        Self { spans: Vec::new(), links: Vec::new(), plain: String::new() }
    }
    pub(super) fn from_spans_links(spans: Vec<Span<'static>>, mut links: Vec<Option<DictLink>>) -> Self {
        links.resize(spans.len(), None);
        let plain = line_plain(&spans);
        Self { spans, links, plain }
    }
    pub(super) fn from_spans(spans: Vec<Span<'static>>) -> Self {
        let len = spans.len();
        Self::from_spans_links(spans, vec![None; len])
    }
}

pub(super) struct MdMode<'a> {
    pub(super) reader: bool,
    pub(super) skip_matching_h1: Option<&'a str>,
    pub(super) nested_headings: bool,
    pub(super) note_links: bool,
    pub(super) mentions: bool,
    pub(super) short_urls: bool,
    pub(super) width: usize,
}

impl<'a> MdMode<'a> {
    pub(super) fn chat(width: usize) -> Self {
        Self { reader: false, skip_matching_h1: None, nested_headings: false, note_links: false, mentions: true, short_urls: false, width }
    }
    pub(super) fn reader(width: usize, skip_matching_h1: Option<&'a str>, nested_headings: bool) -> Self {
        Self { reader: true, skip_matching_h1, nested_headings, note_links: true, mentions: false, short_urls: true, width: width.max(1) }
    }
}

pub(super) struct MdLine {
    pub(super) spans: Vec<Span<'static>>,
    pub(super) hang: usize,
    pub(super) links: Vec<Option<DictLink>>,
    pub(super) heading_level: Option<u8>,
}

impl MdLine {
    fn new(hang: usize) -> Self {
        Self { spans: Vec::new(), hang, links: Vec::new(), heading_level: None }
    }
    fn push(&mut self, span: Span<'static>, link: Option<DictLink>) {
        self.spans.push(span);
        self.links.push(link);
    }
    fn extend(&mut self, pieces: impl IntoIterator<Item = (Span<'static>, Option<DictLink>)>) {
        for (span, link) in pieces { self.push(span, link); }
    }
    fn set(&mut self, spans: Vec<Span<'static>>, mut links: Vec<Option<DictLink>>) {
        links.resize(spans.len(), None);
        self.spans = spans;
        self.links = links;
    }
    fn dim_missing_notes(&mut self, dim: Color, missing: &dyn Fn(&str) -> bool) {
        let text = line_plain(&self.spans);
        let mut ranges = text
            .char_indices()
            .filter_map(|(s, _)| {
                let (e, name) = note_name_at(&text, s)?;
                missing(name.strip_suffix(".md").unwrap_or(name)).then_some((s, e))
            })
            .peekable();
        if ranges.peek().is_none() { return; }
        let (mut off, spans, links) = (0, std::mem::take(&mut self.spans), std::mem::take(&mut self.links));
        for (span, link) in spans.into_iter().zip(links) {
            let content = span.content.as_ref();
            let end = off + content.len();
            let mut at = off;
            while let Some(&(start, stop)) = ranges.peek().filter(|(s, _)| *s < end) {
                if at < start { self.push(Span::styled(content[at - off..start - off].to_owned(), span.style), link.clone()); }
                let from = at.max(start);
                at = stop.min(end);
                if from < at { self.push(Span::styled(content[from - off..at - off].to_owned(), span.style.fg(dim)), link.clone()); }
                if stop > end { break; }
                ranges.next();
            }
            if at == off { self.push(span, link); }
            else if at < end { self.push(Span::styled(content[at - off..].to_owned(), span.style), link); }
            off = end;
        }
    }
}

pub(super) fn line_plain(spans: &[Span<'static>]) -> String {
    spans.iter().map(|s| s.content.as_ref()).collect()
}

struct ListState { ordered: Option<u64>, next: u64, item_hang: usize }

#[derive(Clone, Default)]
struct TableCell { spans: Vec<Span<'static>>, links: Vec<Option<DictLink>> }
impl TableCell {
    fn push(&mut self, span: Span<'static>, link: Option<DictLink>) { self.spans.push(span); self.links.push(link); }
    fn extend(&mut self, pieces: impl IntoIterator<Item = (Span<'static>, Option<DictLink>)>) {
        for (span, link) in pieces { self.push(span, link); }
    }
    fn width(&self) -> usize { span_width(&self.spans) }
    fn plain(&self) -> String { line_plain(&self.spans) }
}

struct TableRow { cells: Vec<TableCell>, is_header: bool }
struct TableBuild {
    alignments: Vec<Alignment>,
    rows: Vec<TableRow>,
    in_head: bool,
    current_row: Vec<TableCell>,
    current_cell: TableCell,
}
impl TableBuild {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self { alignments, rows: Vec::new(), in_head: false, current_row: Vec::new(), current_cell: TableCell::default() }
    }
    fn push_row(&mut self) {
        if !self.current_cell.spans.is_empty() { self.current_row.push(std::mem::take(&mut self.current_cell)); }
        if !self.current_row.is_empty() { self.rows.push(TableRow { cells: std::mem::take(&mut self.current_row), is_header: self.in_head }); }
    }
}

pub(super) fn render(ui: &UiState, text: &str, width: usize) -> Vec<Line<'static>> {
    let w = width.max(12);
    let mode = MdMode::chat(w);
    let mut b = MdBuilder::new(ui, Style::default().fg(ui.palette.body), &mode, None);
    b.run(text);
    while b.lines.last().is_some_and(|l| l.spans.is_empty()) && b.lines.len() > 1 { b.lines.pop(); }
    let mut out = Vec::new();
    for line in b.lines {
        if line.spans.is_empty() { out.push(Line::default()); }
        else {
            for row in wrap_spans_links_hanging(line.spans, line.links, w, line.hang) {
                out.push(Line::from(row.spans));
            }
        }
    }
    out
}

pub(super) fn wrap_lines(spans: Vec<Span<'static>>, width: usize, hang: usize) -> Vec<Line<'static>> {
    super::paint::wrap_spans_hanging(spans, width, hang).into_iter().map(Line::from).collect()
}

pub(super) fn render_reader(ui: &UiState, text: &str, mode: &MdMode<'_>) -> (Vec<RenderedLine>, Vec<TocEntry>) {
    let is_missing = |name: &str| ui.note_named(name).is_none();
    let mut b = MdBuilder::new(ui, Style::default().fg(ui.palette.body), mode, Some(&is_missing));
    b.out = Some(Vec::new());
    b.run(text);
    b.flush_reader();
    let mut out = b.out.unwrap_or_default();
    while out.last().is_some_and(|l| l.plain.is_empty()) { out.pop(); }
    soften_inline_code(ui, &mut out);
    (out, b.toc)
}

#[cfg(test)]
pub(super) fn paint_markdown(ui: &UiState, text: &str, base: Style, width: usize) -> Vec<MdLine> {
    let mode = MdMode::chat(width);
    let mut b = MdBuilder::new(ui, base, &mode, None);
    b.run(text);
    while b.lines.last().is_some_and(|l| l.spans.is_empty()) && b.lines.len() > 1 { b.lines.pop(); }
    b.lines
}

struct MdBuilder<'a> {
    ui: &'a UiState,
    mode: &'a MdMode<'a>,
    missing: Option<&'a dyn Fn(&str) -> bool>,
    lines: Vec<MdLine>,
    out: Option<Vec<RenderedLine>>,
    toc: Vec<TocEntry>,
    styles: Vec<Style>,
    list_stack: Vec<ListState>,
    quote_depth: usize,
    item_depth: usize,
    in_code_block: bool,
    link_stack: Vec<Option<DictLink>>,
    at_line_start: bool,
    table: Option<TableBuild>,
    active_heading: Option<u8>,
    pending_h1: Option<String>,
    seen_body: bool,
    after_heading: bool,
    item_loose: Vec<bool>,
    list_loose: Vec<bool>,
    pending_gap: bool,
    h2_count: usize,
    item_keyword: bool,
}

impl<'a> MdBuilder<'a> {
    fn new(ui: &'a UiState, base: Style, mode: &'a MdMode<'a>, missing: Option<&'a dyn Fn(&str) -> bool>) -> Self {
        Self {
            ui, mode, missing, lines: vec![MdLine::new(0)], out: None, toc: Vec::new(),
            styles: vec![base], list_stack: Vec::new(), quote_depth: 0, item_depth: 0,
            in_code_block: false, link_stack: vec![None], at_line_start: true, table: None,
            active_heading: None, pending_h1: None, seen_body: false, after_heading: false,
            item_loose: Vec::new(), list_loose: Vec::new(), pending_gap: false, h2_count: 0, item_keyword: false,
        }
    }

    fn style(&self) -> Style { *self.styles.last().unwrap_or(&Style::default()) }
    fn hang(&self) -> usize { self.list_stack.last().map(|l| l.item_hang).unwrap_or(0) }

    fn ensure_start(&mut self, hang: usize) {
        if !self.at_line_start || self.lines.last().is_none_or(|l| !l.spans.is_empty()) {
            self.lines.push(MdLine::new(hang));
        } else if let Some(l) = self.lines.last_mut() { l.hang = hang; }
        self.at_line_start = true;
    }

    fn ensure_nl(&mut self, hang: usize) {
        if self.lines.last().is_none_or(|l| !l.spans.is_empty()) {
            self.lines.push(MdLine::new(hang));
        } else if let Some(l) = self.lines.last_mut() { l.hang = hang; }
        self.at_line_start = true;
    }

    fn ensure_gap(&mut self) {
        if !self.lines.iter().any(|l| !l.spans.is_empty()) { return; }
        let trailing = self.lines.iter().rev().take_while(|l| l.spans.is_empty()).count();
        if trailing < 2 { self.lines.push(MdLine::new(0)); }
        else { for _ in 2..trailing { self.lines.pop(); } }
    }

    fn flush_reader(&mut self) {
        let Some(out) = self.out.as_mut() else { return; };
        let mut trimmed = std::mem::take(&mut self.lines);
        self.lines.push(MdLine::new(0));
        while trimmed.last().is_some_and(|l| l.spans.is_empty()) { trimmed.pop(); }
        let dim = self.ui.palette.dim;
        for mut line in trimmed {
            if line.spans.is_empty() {
                if !out.last().is_some_and(|l| l.plain.is_empty()) { out.push(RenderedLine::empty()); }
                continue;
            }
            if let Some(f) = self.missing { line.dim_missing_notes(dim, f); }
            if let Some(level) = line.heading_level.filter(|&l| l <= 3) {
                let title = line_plain(&line.spans).trim().trim_start_matches(['▍', '▸']).trim().to_string();
                if !title.is_empty() { self.toc.push(TocEntry { level, title, line: out.len() }); }
            }
            for row in wrap_spans_links_hanging(line.spans, line.links, self.mode.width.max(1), line.hang) {
                out.push(RenderedLine::from_spans_links(row.spans, row.links));
            }
        }
        self.at_line_start = true;
    }

    fn write_prefix(&mut self, emit_marker: bool) {
        let Some(line) = self.lines.last_mut() else { return; };
        if !line.spans.is_empty() { return; }
        let mut hang = 0usize;
        if self.quote_depth > 0 {
            let text = "│ ".repeat(self.quote_depth);
            hang += UnicodeWidthStr::width(text.as_str());
            line.push(Span::styled(text, Style::default().fg(self.ui.palette.dim)), None);
        }
        if emit_marker {
            let depth = self.list_stack.len().saturating_sub(1);
            if let Some(list) = self.list_stack.last_mut() {
                if depth > 0 { let indent = "  ".repeat(depth); hang += indent.len(); line.push(Span::raw(indent), None); }
                let marker = if list.ordered.is_some() {
                    let n = list.next; list.next = list.next.saturating_add(1); format!("{n}. ")
                } else if depth % 2 == 1 { "- ".to_string() } else { "• ".to_string() };
                hang += UnicodeWidthStr::width(marker.as_str());
                line.push(Span::styled(marker, Style::default().fg(self.ui.palette.summary)), None);
                list.item_hang = hang;
            }
        } else if self.item_depth > 0 {
            let target = self.list_stack.last().map(|l| l.item_hang).unwrap_or(hang);
            if target > hang { line.push(Span::raw(" ".repeat(target - hang)), None); hang = target; }
        }
        line.hang = hang;
    }

    fn append_text(&mut self, text: &str, style: Style, link: Option<DictLink>, note_links: bool) {
        if let Some(table) = self.table.as_mut() {
            let pieces = paint_inline(self.ui, text, style, false, false, self.mode.mentions, self.mode.short_urls)
                .into_iter().map(|(s, inner)| (s, inner.or_else(|| link.clone())));
            table.current_cell.extend(pieces);
            return;
        }
        if text.contains('\n') {
            let (ends_nl, hang) = (text.ends_with('\n'), self.hang());
            let mut parts = text.split('\n').peekable();
            while let Some(part) = parts.next() {
                if !part.is_empty() { self.append_line(part, style, link.clone(), note_links); }
                if parts.peek().is_some() { self.lines.push(MdLine::new(hang)); self.at_line_start = true; }
            }
            if ends_nl { self.ensure_nl(hang); }
        } else {
            self.append_line(text, style, link, note_links);
        }
    }

    fn append_line(&mut self, part: &str, style: Style, link: Option<DictLink>, note_links: bool) {
        if self.at_line_start { self.write_prefix(false); self.at_line_start = false; }
        if let Some(line) = self.lines.last_mut() {
            let pieces = paint_inline(self.ui, part, style, true, note_links, self.mode.mentions, self.mode.short_urls)
                .into_iter().map(|(s, inner)| (s, inner.or_else(|| link.clone())));
            line.extend(pieces);
        }
    }

    fn append_code(&mut self, raw: &str) {
        let text = strip_emoji(raw, false);
        let pad = !matches!(self.ui.palette.code_bg, Color::Reset);
        let mut style = self.style().fg(self.ui.palette.summary);
        if pad { style = style.bg(self.ui.palette.code_bg); }
        let target = if self.mode.note_links {
            let trimmed = text.trim();
            self.ui.note_named(&text).map(|name| DictLink { kind: LinkKind::Note, target: name })
                .or_else(|| task_id_at(trimmed, 0).filter(|(e, _)| *e == trimmed.len()).map(|(_, id)| DictLink { kind: LinkKind::Task, target: id.to_string() }))
        } else { None };
        let mut spans = Vec::new();
        if pad { spans.push((Span::styled(" ", style), None)); }
        let mut inner = if self.mode.mentions {
            paint_inline(self.ui, &text, style, false, false, true, false).into_iter().map(|(s, _)| s).collect()
        } else { vec![Span::styled(text, style)] };
        if pad { for s in &mut inner { s.style = s.style.bg(self.ui.palette.code_bg); } }
        spans.extend(inner.into_iter().map(|s| (s, target.clone())));
        if pad { spans.push((Span::styled(" ", style), None)); }
        if let Some(table) = self.table.as_mut() { table.current_cell.extend(spans); return; }
        if self.at_line_start { self.write_prefix(false); self.at_line_start = false; }
        if let Some(line) = self.lines.last_mut() { line.extend(spans); }
    }

    fn run(&mut self, text: &str) {
        let markdown = DisplayMarkdown::new(text);
        for event in markdown.events() {
            if let Some(buf) = self.pending_h1.as_mut() {
                match event {
                    Event::Text(t) | Event::Code(t) => { buf.push_str(&strip_emoji(t.as_ref(), true)); continue; }
                    Event::SoftBreak | Event::HardBreak => { buf.push(' '); continue; }
                    Event::End(TagEnd::Heading(_)) => {
                        let title = self.pending_h1.take().unwrap_or_default();
                        let skip = self.mode.skip_matching_h1.is_some_and(|n| heading_matches_note_name(&title, n));
                        self.after_heading = false;
                        if !skip && !title.trim().is_empty() {
                            self.seen_body = true;
                            let style = Style::default().fg(self.ui.palette.accent).add_modifier(Modifier::BOLD);
                            if let Some(out) = self.out.as_mut() {
                                self.toc.push(TocEntry { level: 1, title: title.trim().to_string(), line: out.len() });
                                for row in wrap_spans_links_hanging(vec![Span::styled(title.trim().to_string(), style)], vec![None], self.mode.width, 0) {
                                    out.push(RenderedLine::from_spans_links(row.spans, row.links));
                                }
                            }
                            self.after_heading = true;
                        }
                        continue;
                    }
                    _ => continue,
                }
            }
            match event {
                Event::Start(tag) => self.on_start(tag),
                Event::End(tag) => self.on_end(tag),
                Event::Text(t) => {
                    if !t.trim().is_empty() { self.seen_body = true; }
                    let (style, link) = (self.style(), self.link_stack.last().cloned().flatten());
                    let mut cleaned = strip_emoji(t.as_ref(), !self.in_code_block);
                    if self.mode.reader && self.active_heading.is_none()
                        && link.as_ref().is_some_and(|l| l.kind == LinkKind::Url)
                        && (cleaned.starts_with("http://") || cleaned.starts_with("https://"))
                    { cleaned = short_url_label(&cleaned); }
                    if self.item_keyword {
                        self.item_keyword = false;
                        if self.active_heading.is_none() && !self.in_code_block && link.is_none() {
                            if let Some((kw, rest)) = split_item_keyword(&cleaned) {
                                let kw_style = style.fg(self.ui.palette.self_corner).add_modifier(Modifier::BOLD);
                                self.append_text(kw, kw_style, None, self.mode.note_links);
                                if !rest.is_empty() { self.append_text(rest, style, None, self.mode.note_links); }
                                continue;
                            }
                        }
                    }
                    self.append_text(&cleaned, style, link, self.mode.note_links);
                }
                Event::Code(c) => { self.seen_body = true; self.item_keyword = false; self.append_code(c.as_ref()); }
                Event::SoftBreak => {
                    if let Some(t) = self.table.as_mut() { t.current_cell.push(Span::raw("\n"), None); }
                    else { self.ensure_nl(if self.in_code_block { 0 } else { self.hang() }); }
                }
                Event::HardBreak => {
                    if let Some(t) = self.table.as_mut() { t.current_cell.push(Span::raw("\n"), None); }
                    else { self.ensure_nl(self.hang()); }
                }
                Event::Rule if self.table.is_none() => {
                    self.seen_body = true;
                    self.ensure_start(0);
                    if let Some(l) = self.lines.last_mut() { l.push(Span::styled("─".repeat(12), Style::default().fg(self.ui.palette.dim)), None); }
                    self.ensure_nl(0);
                }
                Event::TaskListMarker(checked) => {
                    self.seen_body = true;
                    let mark = if checked { "[x] " } else { "[ ] " };
                    self.append_text(mark, self.style().fg(self.ui.palette.summary), self.link_stack.last().cloned().flatten(), false);
                }
                Event::Html(raw) | Event::InlineHtml(raw) => {
                    self.seen_body = true;
                    let cleaned = strip_emoji(raw.as_ref(), !self.in_code_block && !self.mode.reader);
                    self.append_text(&cleaned, self.style(), self.link_stack.last().cloned().flatten(), self.mode.note_links);
                }
                Event::InlineMath(m) | Event::DisplayMath(m) => {
                    let cleaned = strip_emoji(m.as_ref(), !self.in_code_block);
                    self.append_text(&cleaned, self.style().fg(self.ui.palette.summary), self.link_stack.last().cloned().flatten(), self.mode.note_links);
                }
                _ => {}
            }
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Strong => {
                self.item_keyword = false;
                let s = self.style().add_modifier(Modifier::BOLD);
                self.styles.push(if s.fg == Some(self.ui.palette.body) { s.fg(self.ui.palette.self_corner) } else { s });
            }
            Tag::Emphasis => self.styles.push(self.style().add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => self.styles.push(self.style().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.item_keyword = false;
                self.link_stack.push(dict_link_from_dest(dest_url.as_ref()));
                self.styles.push(self.style().fg(self.ui.palette.mention).add_modifier(Modifier::UNDERLINED));
            }
            Tag::Heading { level, .. } => {
                if self.mode.reader && !self.seen_body && level == HeadingLevel::H1 && self.mode.skip_matching_h1.is_some() {
                    self.pending_h1 = Some(String::new());
                    return;
                }
                self.seen_body = true; self.after_heading = false; self.pending_gap = false; self.item_keyword = false;
                if self.out.is_some() {
                    self.flush_reader();
                    let lvl = heading_level_num(level);
                    let had = self.out.as_ref().is_some_and(|o| !o.is_empty() && !o.last().is_some_and(|l| l.plain.is_empty()));
                    if had { self.out.as_mut().unwrap().push(RenderedLine::empty()); }
                    if lvl == 2 && had && !self.mode.nested_headings { self.out.as_mut().unwrap().push(RenderedLine::empty()); }
                    self.active_heading = Some(lvl);
                    if let Some(line) = self.lines.last_mut() {
                        line.heading_level = Some(lvl);
                        let p = self.ui.palette;
                        match lvl {
                            1 | 2 if self.mode.nested_headings => {
                                line.push(Span::styled("▍", Style::default().fg(p.mist).add_modifier(Modifier::BOLD)), None);
                                self.at_line_start = false;
                            }
                            2 => {
                                self.h2_count += 1;
                                let st = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
                                line.push(Span::styled("▍", st), None);
                                line.push(Span::styled(format!("{:02} ", self.h2_count), st), None);
                                self.at_line_start = false;
                            }
                            3 => { line.push(Span::styled("▸ ", Style::default().fg(p.dim)), None); self.at_line_start = false; }
                            _ => {}
                        }
                    }
                    let st = if self.mode.nested_headings && lvl <= 2 { Style::default().fg(self.ui.palette.self_corner).add_modifier(Modifier::BOLD) }
                        else { match lvl {
                            1 => Style::default().fg(self.ui.palette.accent).add_modifier(Modifier::BOLD),
                            2 => Style::default().fg(self.ui.palette.self_corner).add_modifier(Modifier::BOLD),
                            _ => Style::default().fg(self.ui.palette.summary).add_modifier(Modifier::BOLD),
                        }};
                    self.styles.push(st);
                } else {
                    self.ensure_start(0);
                    if self.lines.iter().any(|l| !l.spans.is_empty()) { self.ensure_gap(); }
                    self.styles.push(self.style().fg(self.ui.palette.summary).add_modifier(Modifier::BOLD));
                }
            }
            Tag::Paragraph => {
                self.after_heading = false;
                if self.pending_gap && !self.list_stack.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
            }
            Tag::BlockQuote(_) => {
                self.seen_body = true; self.after_heading = false;
                if self.pending_gap && !self.list_stack.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                self.ensure_start(self.hang());
                self.quote_depth = self.quote_depth.saturating_add(1);
            }
            Tag::List(start) => {
                self.seen_body = true;
                if self.list_stack.is_empty() {
                    self.ensure_start(0);
                    let has_prev = self.lines.iter().any(|l| !l.spans.is_empty()) || self.out.as_ref().is_some_and(|o| !o.is_empty());
                    if !self.after_heading && has_prev { self.ensure_gap(); }
                }
                self.after_heading = false; self.pending_gap = false;
                self.list_loose.push(false);
                self.list_stack.push(ListState { ordered: start, next: start.unwrap_or(1), item_hang: 0 });
                self.ensure_start(self.hang());
            }
            Tag::Item => {
                self.seen_body = true; self.after_heading = false;
                self.ensure_start(0);
                if self.list_loose.last().copied().unwrap_or(false) { self.ensure_gap(); }
                self.pending_gap = false;
                self.item_depth = self.item_depth.saturating_add(1);
                self.item_loose.push(false);
                self.write_prefix(true);
                self.at_line_start = false;
                self.item_keyword = self.mode.reader;
            }
            Tag::CodeBlock(_) => {
                self.seen_body = true; self.after_heading = false;
                if self.pending_gap && !self.list_stack.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                if self.table.is_none() { self.ensure_start(0); }
                self.in_code_block = true;
                self.styles.push(self.style().fg(self.ui.palette.summary));
            }
            Tag::Table(alignments) => {
                self.seen_body = true; self.after_heading = false;
                if self.pending_gap && !self.list_stack.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                if self.out.is_some() { self.flush_reader(); } else { self.ensure_start(0); }
                self.table = Some(TableBuild::new(alignments));
            }
            Tag::TableHead => if let Some(t) = self.table.as_mut() { t.in_head = true; },
            Tag::TableRow => if let Some(t) = self.table.as_mut() { t.current_row.clear(); },
            Tag::TableCell => if let Some(t) = self.table.as_mut() { t.current_cell = TableCell::default(); },
            _ => {}
        }
    }

    fn on_end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link | TagEnd::CodeBlock => {
                if self.styles.len() > 1 { self.styles.pop(); }
                if matches!(tag, TagEnd::Link) { self.link_stack.pop(); }
                if matches!(tag, TagEnd::CodeBlock) {
                    self.in_code_block = false;
                    if self.table.is_none() {
                        self.ensure_nl(0);
                        if self.list_stack.is_empty() { self.ensure_gap(); }
                    }
                }
            }
            TagEnd::Heading(_) => {
                if self.styles.len() > 1 { self.styles.pop(); }
                self.active_heading = None;
                if self.out.is_some() { self.flush_reader(); } else { self.ensure_nl(0); }
                self.after_heading = true;
            }
            TagEnd::Paragraph if self.table.is_none() => {
                self.ensure_nl(self.hang());
                if self.list_stack.is_empty() { self.ensure_gap(); }
                else { if let Some(l) = self.item_loose.last_mut() { *l = true; } self.pending_gap = true; }
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.ensure_nl(self.hang());
                if self.list_stack.is_empty() { self.ensure_gap(); }
            }
            TagEnd::Item => {
                self.item_keyword = false;
                self.item_depth = self.item_depth.saturating_sub(1);
                self.ensure_nl(self.hang());
                let loose = self.item_loose.pop().unwrap_or(false);
                if let Some(f) = self.list_loose.last_mut() { *f |= loose; }
                self.pending_gap = false;
            }
            TagEnd::List(_) => {
                self.list_stack.pop(); self.list_loose.pop();
                self.ensure_nl(self.hang());
                if self.list_stack.is_empty() { self.ensure_gap(); }
            }
            TagEnd::TableCell => if let Some(t) = self.table.as_mut() { t.current_row.push(std::mem::take(&mut t.current_cell)); },
            TagEnd::TableRow => if let Some(t) = self.table.as_mut() { t.push_row(); },
            TagEnd::TableHead => if let Some(t) = self.table.as_mut() { if !t.current_row.is_empty() { t.push_row(); } t.in_head = false; },
            TagEnd::Table => {
                if let Some(mut built) = self.table.take() {
                    built.push_row();
                    let missing = self.missing;
                    let miss = |n: &str| missing.is_some_and(|f| f(n));
                    if let Some(out) = self.out.as_mut() {
                        if !self.after_heading && !out.is_empty() && !out.last().is_some_and(|l| l.plain.is_empty()) {
                            out.push(RenderedLine::empty());
                        }
                        out.append(&mut render_table_adaptive(self.ui, built, self.mode.width, &miss));
                        if !out.last().is_some_and(|l| l.plain.is_empty()) { out.push(RenderedLine::empty()); }
                        self.after_heading = false;
                    } else {
                        for rl in render_table_boxed(self.ui, built, self.mode.width, false, &miss) {
                            self.ensure_start(0);
                            if let Some(line) = self.lines.last_mut() { line.set(rl.spans, rl.links); line.hang = 0; }
                            self.at_line_start = false;
                            self.ensure_nl(0);
                        }
                        self.ensure_gap();
                    }
                }
            }
            _ => {}
        }
    }
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level { HeadingLevel::H1 => 1, HeadingLevel::H2 => 2, HeadingLevel::H3 => 3, HeadingLevel::H4 => 4, HeadingLevel::H5 => 5, HeadingLevel::H6 => 6 }
}

fn split_item_keyword(text: &str) -> Option<(&str, &str)> {
    const MAX: usize = 24;
    let mut w = 0usize;
    for (i, ch) in text.char_indices() {
        if ch == '\n' { return None; }
        let end = i + ch.len_utf8();
        if ch == '：' || ch == ':' { return (w >= 2 && w <= MAX).then(|| (&text[..end], &text[end..])); }
        w += UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if w > MAX { return None; }
    }
    None
}

fn soften_inline_code(ui: &UiState, out: &mut [RenderedLine]) {
    let no_bg = matches!(ui.palette.code_bg, Color::Reset);
    let link_style = Style::default().fg(ui.palette.mention).add_modifier(Modifier::UNDERLINED);
    for line in out.iter_mut() {
        for (idx, span) in line.spans.iter_mut().enumerate() {
            let linked = line.links.get(idx).is_some_and(Option::is_some);
            if no_bg { if linked { span.style = link_style; } continue; }
            if span.style.bg == Some(ui.palette.code_bg) {
                span.style = if linked { link_style } else { Style::default().fg(ui.palette.mist) };
            }
        }
    }
}

fn marked_term_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let body = text.get(at..)?.strip_prefix('【')?;
    let close = body.find('】')?;
    let name = &body[..close];
    (!name.is_empty() && !name.contains(['【', '】', '\n'])).then_some((at + '【'.len_utf8() + close + '】'.len_utf8(), name))
}

fn paint_inline(ui: &UiState, text: &str, base: Style, autolink: bool, note_links: bool, mentions: bool, short_urls: bool) -> Vec<(Span<'static>, Option<DictLink>)> {
    let (mut spans, mut i, mut plain) = (Vec::new(), 0, 0);
    let term_style = base.add_modifier(Modifier::UNDERLINED);
    let url_style = base.fg(ui.palette.mention).add_modifier(Modifier::UNDERLINED);
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if mentions && ch == '@' && lead_boundary(text, i) {
            if let Some((end, color)) = mention_at(ui, text, i) {
                if plain < i { spans.push((Span::styled(text[plain..i].to_string(), base), None)); }
                spans.push((Span::styled(text[i..end].to_string(), base.fg(color)), None));
                i = end; plain = end; continue;
            }
        }
        if ch == '【' {
            if let Some((end, name)) = marked_term_at(text, i) {
                if plain < i { spans.push((Span::styled(text[plain..i].to_string(), base), None)); }
                spans.push((Span::styled(name.to_string(), term_style), None));
                i = end; plain = i; continue;
            }
        }
        if autolink && note_links {
            if let Some((end, link)) = bare_link_at(text, i) {
                if plain < i { spans.push((Span::styled(text[plain..i].to_string(), base), None)); }
                let raw = &text[i..end];
                let span = if short_urls && link.kind == LinkKind::Url { Span::styled(short_url_label(raw), url_style) } else { Span::styled(raw.to_string(), term_style) };
                spans.push((span, Some(link)));
                i = end; plain = end; continue;
            }
        }
        i += ch.len_utf8();
    }
    if plain < text.len() { spans.push((Span::styled(text[plain..].to_string(), base), None)); }
    if spans.is_empty() { spans.push((Span::styled(String::new(), base), None)); }
    spans
}

fn mention_at(ui: &UiState, text: &str, at: usize) -> Option<(usize, Color)> {
    let after = &text[at + 1..];
    if after.is_empty() { return None; }
    if let Some(name) = ["llm", RUMI].iter().find(|n| after.starts_with(**n) && trail_boundary(text, at + 1 + n.len())) {
        return Some((at + 1 + name.len(), ui.palette.mention));
    }
    if !token_start(text, at) { return None; }
    let token = after.split(char::is_whitespace).next().unwrap_or("").trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
    if token.is_empty() || token.contains('/') || token.contains('@') || (!is_rumi(token) && !valid_name(token)) { return None; }
    Some((at + 1 + token.len(), ui.palette.mention))
}

fn table_cols_and_widths(table: &TableBuild, width: usize) -> (usize, Vec<usize>, Vec<usize>) {
    let cols = table.alignments.len().max(table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0));
    let mut desired = vec![1usize; cols];
    for row in &table.rows {
        for (i, cell) in row.cells.iter().enumerate() { desired[i] = desired[i].max(cell.width().max(1)); }
    }
    let budget = width.max(1).saturating_sub(3 * cols + 1).max(cols);
    let mut widths = desired.clone();
    let mut sum: usize = widths.iter().sum();
    while sum > budget {
        if let Some((i, _)) = widths.iter().enumerate().filter(|(_, w)| **w > 1).max_by_key(|(_, w)| *w) {
            widths[i] -= 1; sum -= 1;
        } else { break; }
    }
    (cols, desired, widths)
}

fn render_table_adaptive(ui: &UiState, table: TableBuild, width: usize, is_missing: &dyn Fn(&str) -> bool) -> Vec<RenderedLine> {
    let (cols, desired, widths) = table_cols_and_widths(&table, width);
    if cols == 0 || table.rows.is_empty() { return Vec::new(); }
    let card = cols >= 2 && (width < cols * 10 || desired.iter().zip(&widths).any(|(&d, &w)| d >= MIN_READABLE_COL && w < MIN_READABLE_COL));
    if !card { return render_table_boxed(ui, table, width, true, is_missing); }
    let headers: Vec<String> = table.rows.first().filter(|r| r.is_header)
        .map(|r| (0..cols).map(|c| r.cells.get(c).map(|cell| cell.plain().trim().to_string()).unwrap_or_default()).collect())
        .unwrap_or_else(|| vec![String::new(); cols]);
    let data: Vec<&TableRow> = table.rows.iter().filter(|r| !r.is_header).collect();
    let title_style = Style::default().fg(ui.palette.self_corner).add_modifier(Modifier::BOLD);
    let (label_style, marker_style) = (Style::default().fg(ui.palette.dim), Style::default().fg(ui.palette.accent));
    let mut out = Vec::new();
    for (ri, row) in data.iter().enumerate() {
        let mut head = MdLine::new(2);
        head.push(Span::styled("▪ ", marker_style), None);
        if let Some(first) = row.cells.first() {
            for (s, l) in first.spans.iter().zip(&first.links) {
                let st = if s.style.fg == Some(ui.palette.body) || s.style.fg.is_none() { s.style.patch(title_style) } else { s.style.add_modifier(Modifier::BOLD) };
                head.push(Span::styled(s.content.to_string(), st), l.clone());
            }
        }
        head.dim_missing_notes(ui.palette.dim, is_missing);
        for w in wrap_spans_links_hanging(head.spans, head.links, width.max(1), 2) { out.push(RenderedLine::from_spans_links(w.spans, w.links)); }
        for col in 1..cols {
            let Some(cell) = row.cells.get(col).filter(|c| !c.plain().trim().is_empty()) else { continue };
            let mut field = MdLine::new(4);
            let name = headers.get(col).map(String::as_str).unwrap_or("");
            field.push(Span::styled(if name.is_empty() { "  ".into() } else { format!("  {name}：") }, label_style), None);
            for (s, l) in cell.spans.iter().zip(&cell.links) { field.push(s.clone(), l.clone()); }
            field.dim_missing_notes(ui.palette.dim, is_missing);
            for w in wrap_spans_links_hanging(field.spans, field.links, width.max(1), 4) { out.push(RenderedLine::from_spans_links(w.spans, w.links)); }
        }
        if ri + 1 < data.len() { out.push(RenderedLine::empty()); }
    }
    out
}

fn render_table_boxed(ui: &UiState, table: TableBuild, width: usize, row_div: bool, is_missing: &dyn Fn(&str) -> bool) -> Vec<RenderedLine> {
    let (cols, _, widths) = table_cols_and_widths(&table, width);
    if cols == 0 { return Vec::new(); }
    let border = Style::default().fg(ui.palette.dim);
    let row_sep = border.add_modifier(Modifier::DIM);
    let mut wrapped = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let (mut cells, mut h) = (Vec::with_capacity(cols), 1usize);
        for col in 0..cols {
            let mut cell = row.cells.get(col).cloned().unwrap_or_default();
            if row.is_header {
                for s in &mut cell.spans { s.style = s.style.fg(ui.palette.summary).add_modifier(Modifier::BOLD); }
                cell.links = vec![None; cell.spans.len()];
            } else {
                let mut dl = MdLine::new(0);
                dl.set(cell.spans, cell.links);
                dl.dim_missing_notes(ui.palette.dim, is_missing);
                cell.spans = dl.spans; cell.links = dl.links;
            }
            let w = wrap_spans_links_hanging(cell.spans, cell.links, widths[col].max(1), 0);
            h = h.max(w.len().max(1));
            cells.push(w);
        }
        wrapped.push((row.is_header, cells, h));
    }
    let multiline = row_div && wrapped.iter().any(|(hd, _, h)| !hd && *h > 1);
    let total = wrapped.len();
    let mut out = vec![RenderedLine::from_spans(border_line(&widths, '┌', '┬', '┐', border))];
    for (idx, (is_header, cells, h)) in wrapped.into_iter().enumerate() {
        for ln in 0..h {
            let (mut spans, mut links) = (vec![Span::styled("│", border)], vec![None]);
            for col in 0..cols {
                spans.push(Span::styled(" ", border)); links.push(None);
                let (content, clinks) = cells[col].get(ln).map(|r| (r.spans.clone(), r.links.clone())).unwrap_or_default();
                let align = table.alignments.get(col).copied().unwrap_or(Alignment::None);
                let pad = widths[col].saturating_sub(span_width(&content));
                let (lpad, rpad) = match align { Alignment::Right => (pad, 0), Alignment::Center => (pad / 2, pad - pad / 2), _ => (0, pad) };
                if lpad > 0 { spans.push(Span::raw(" ".repeat(lpad))); links.push(None); }
                spans.extend(content); links.extend(clinks);
                if rpad > 0 { spans.push(Span::raw(" ".repeat(rpad))); links.push(None); }
                spans.push(Span::styled(" │", border)); links.push(None);
            }
            out.push(RenderedLine::from_spans_links(spans, links));
        }
        if is_header { out.push(RenderedLine::from_spans(border_line(&widths, '├', '┼', '┤', border))); }
        else if multiline && idx + 1 < total { out.push(RenderedLine::from_spans(border_line(&widths, '├', '┼', '┤', row_sep))); }
        if idx + 1 == total { out.push(RenderedLine::from_spans(border_line(&widths, '└', '┴', '┘', border))); }
    }
    out
}

fn border_line(widths: &[usize], left: char, mid: char, right: char, style: Style) -> Vec<Span<'static>> {
    let mut text = String::from(left);
    for (i, w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) { text.push('─'); }
        text.push(if i + 1 == widths.len() { right } else { mid });
    }
    vec![Span::styled(text, style)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_ui() -> UiState { UiState::new(crate::theme::load(), "tester".to_string(), std::path::PathBuf::from(".")) }

    fn linked_pieces(lines: &[MdLine]) -> Vec<(String, Option<DictLink>)> {
        for line in lines { assert_eq!(line.spans.len(), line.links.len(), "{:?}", line_plain(&line.spans)); }
        lines.iter().flat_map(|l| l.spans.iter().zip(&l.links)).map(|(s, l)| (s.content.to_string(), l.clone())).collect()
    }

    #[test]
    fn table_cell_keeps_markdown_link() {
        let ui = table_ui();
        let pieces = linked_pieces(&paint_markdown(&ui, "| 会话 | 备注 |\n|---|---|\n| [下单](https://tracker.example.test/?a=1&sessionId=SES_000001) | 纯文本 |\n", Style::default(), 120));
        assert_eq!(pieces.iter().find(|(t, _)| t == "下单").unwrap().1, Some(DictLink { kind: LinkKind::Url, target: "https://tracker.example.test/?a=1&sessionId=SES_000001".into() }));
        assert!(pieces.iter().filter(|(t, _)| t.contains("纯文本") || t.contains("会话") || t.contains("备注")).all(|(_, l)| l.is_none()));
    }

    #[test]
    fn table_cell_link_survives_wrapping() {
        let ui = table_ui();
        let lines = paint_markdown(&ui, "| 链接 | 备注 |\n|---|---|\n| [abcdefghijklmnopqrstuvwxyz](https://example.com/x) | ok |\n", Style::default(), 30);
        let text_out: String = linked_pieces(&lines).into_iter().filter(|(_, l)| l.is_some()).map(|(t, _)| t).collect();
        assert_eq!(text_out, "abcdefghijklmnopqrstuvwxyz");
        let urls: Vec<_> = lines.iter().flat_map(|l| l.links.iter().flatten()).map(|l| l.target.clone()).collect();
        assert!(!urls.is_empty() && urls.iter().all(|u| u == "https://example.com/x"));
    }

    #[test]
    fn plain_table_cells_carry_no_links() {
        let ui = table_ui();
        assert!(linked_pieces(&paint_markdown(&ui, "| 名称 | 数量 |\n|---|---|\n| 苹果 | 3 |\n", Style::default(), 60)).iter().all(|(_, l)| l.is_none()));
    }

    #[test]
    fn blocks_are_separated_by_single_blank_line_and_keep_line_breaks() {
        let ui = table_ui();
        let sample = "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n\n- 紧排一\n- 紧排二\n  - 嵌套甲\n  - 嵌套乙\n- 紧排三\n\n分隔段。\n\n- 松散一\n\n- 松散二\n\n> 引用第一行\n> 引用第二行\n\n```rust\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n```\n\n## 标题\n标题后正文。\n\n| 列一 | 列二 |\n| --- | --- |\n| 甲 | 乙 |\n";
        let text = paint_markdown(&ui, sample, Style::default(), 120).iter().map(|l| line_plain(&l.spans)).collect::<Vec<_>>().join("\n");
        assert_eq!(text, "第一段第一行\n第一段第二行\n\n第二段第一行；第二段第二行。\n\n• 紧排一\n• 紧排二\n  - 嵌套甲\n  - 嵌套乙\n• 紧排三\n\n分隔段。\n\n• 松散一\n\n• 松散二\n\n│ 引用第一行\n│ 引用第二行\n\nfn main() {\n    let x = 1;\n\n    println!(\"{x}\");\n}\n\n标题\n标题后正文。\n\n┌──────┬──────┐\n│ 列一 │ 列二 │\n├──────┼──────┤\n│ 甲   │ 乙   │\n└──────┴──────┘");
    }

    #[test]
    fn tight_and_loose_lists_differ_only_by_source_blank_lines() {
        let ui = table_ui();
        let text = paint_markdown(&ui, "- 紧排一\n- 紧排二\n  - 子项甲\n  - 子项乙\n- 紧排三\n\n分隔段。\n\n- 松散一\n\n- 松散二\n", Style::default(), 120).iter().map(|l| line_plain(&l.spans)).collect::<Vec<_>>().join("\n");
        assert_eq!(text, "• 紧排一\n• 紧排二\n  - 子项甲\n  - 子项乙\n• 紧排三\n\n分隔段。\n\n• 松散一\n\n• 松散二");
    }

    #[test]
    fn heading_gets_blank_line_before_and_body_follows_directly() {
        let ui = table_ui();
        let text = paint_markdown(&ui, "引子。\n\n## 标题\n正文第一行\n正文第二行。\n", Style::default(), 120).iter().map(|l| line_plain(&l.spans)).collect::<Vec<_>>().join("\n");
        assert_eq!(text, "引子。\n\n标题\n正文第一行\n正文第二行。");
    }

    #[test]
    fn note_names_are_complete_tokens() {
        for name in ["R-Rumi-任务卡", "P-项目2.md", "A-build-2", "Archive-记录"] {
            let text = format!("笔记（{name}），已完成");
            assert_eq!(note_name_at(&text, "笔记（".len()), Some(("笔记（".len() + name.len(), name)));
        }
        assert_eq!(note_name_at("wordR-任务卡", 4), None);
        assert_eq!(note_name_at("R-任务卡_extra", 0), None);
        assert_eq!(note_name_at("R-.md", 0), None);
    }
}
