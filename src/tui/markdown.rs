//! TUI Markdown 统一渲染器（含 frontmatter、双链、笔记名变暗、表格与阅读视图）。

use std::borrow::Cow;
use std::collections::HashSet;

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd, TextMergeStream};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::paint::{span_width, wrap_spans_hanging};
use super::UiState;

const MIN_READABLE_COL: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TocEntry { pub(super) level: u8, pub(super) title: String, pub(super) line: usize }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Frontmatter { pub(super) date: String, pub(super) summary: String }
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

pub(super) struct RenderedDoc { pub(super) frontmatter: Frontmatter, pub(super) lines: Vec<Line<'static>>, pub(super) toc: Vec<TocEntry> }

struct MdLine { spans: Vec<Span<'static>>, hang: usize, heading_level: Option<u8> }
impl MdLine {
    fn new(hang: usize) -> Self { Self { spans: Vec::new(), hang, heading_level: None } }
    fn dim_missing_notes(&mut self, dim: Color, known: Option<&HashSet<String>>) {
        let Some(known) = known else { return };
        let text = line_plain(&self.spans);
        let mut ranges = text.char_indices().filter_map(|(s, _)| {
            let (e, name) = note_name_at(&text, s)?;
            (!known.contains(&name.strip_suffix(".md").unwrap_or(name).to_lowercase())).then_some((s, e))
        }).peekable();
        if ranges.peek().is_none() { return; }
        let (mut off, spans) = (0, std::mem::take(&mut self.spans));
        for span in spans {
            let (content, end, mut at) = (span.content.as_ref(), off + span.content.len(), off);
            while let Some(&(start, stop)) = ranges.peek().filter(|(s, _)| *s < end) {
                if at < start { self.spans.push(Span::styled(content[at - off..start - off].to_owned(), span.style)); }
                let from = at.max(start);
                at = stop.min(end);
                if from < at { self.spans.push(Span::styled(content[from - off..at - off].to_owned(), span.style.fg(dim))); }
                if stop > end { break; }
                ranges.next();
            }
            if at == off { self.spans.push(span); }
            else if at < end { self.spans.push(Span::styled(content[at - off..].to_owned(), span.style)); }
            off = end;
        }
    }
}

fn line_plain(spans: &[Span<'static>]) -> String { spans.iter().map(|s| s.content.as_ref()).collect() }

struct ListState { ordered: bool, next: u64, item_hang: usize }
struct TableRow { cells: Vec<Vec<Span<'static>>>, is_header: bool }
struct TableBuild {
    alignments: Vec<Alignment>, rows: Vec<TableRow>, in_head: bool,
    current_row: Vec<Vec<Span<'static>>>, current_cell: Vec<Span<'static>>,
}
impl TableBuild {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self { alignments, rows: Vec::new(), in_head: false, current_row: Vec::new(), current_cell: Vec::new() }
    }
    fn push_row(&mut self) {
        if !self.current_cell.is_empty() { self.current_row.push(std::mem::take(&mut self.current_cell)); }
        if !self.current_row.is_empty() {
            self.rows.push(TableRow { cells: std::mem::take(&mut self.current_row), is_header: self.in_head });
        }
    }
}

pub(super) fn wrap_lines(spans: Vec<Span<'static>>, width: usize, hang: usize) -> Vec<Line<'static>> {
    wrap_spans_hanging(spans, width, hang).into_iter().map(Line::from).collect()
}

pub(super) fn render(ui: &UiState, text: &str, width: usize) -> Vec<Line<'static>> {
    let w = width.max(12);
    let mut b = MdBuilder::new(ui, false, None, false, w, None);
    b.run(text);
    while b.lines.last().is_some_and(|l| l.spans.is_empty()) && b.lines.len() > 1 { b.lines.pop(); }
    b.lines.into_iter().flat_map(|l| if l.spans.is_empty() { vec![Line::default()] } else { wrap_lines(l.spans, w, l.hang) }).collect()
}

pub(super) fn render_note_doc(ui: &UiState, note_name: &str, text: &str, width: usize, known: &HashSet<String>) -> RenderedDoc {
    let (frontmatter, body) = strip_frontmatter(text);
    let (lines, toc) = render_reader(ui, body, width, Some(note_name), false, known);
    RenderedDoc { frontmatter, lines, toc }
}

pub(super) fn render_markdown_lines(ui: &UiState, text: &str, width: usize, known: &HashSet<String>) -> Vec<Line<'static>> {
    render_reader(ui, text, width, None, true, known).0
}

fn render_reader(ui: &UiState, text: &str, width: usize, skip_h1: Option<&str>, nested: bool, known: &HashSet<String>) -> (Vec<Line<'static>>, Vec<TocEntry>) {
    let mut b = MdBuilder::new(ui, true, skip_h1, nested, width.max(1), Some(known));
    b.out = Some(Vec::new());
    b.run(text);
    b.flush_reader();
    let mut out = b.out.unwrap_or_default();
    while out.last().is_some_and(|l| l.spans.is_empty()) { out.pop(); }
    (out, b.toc)
}

/// 轻量预扫正文标题数，让详情面板在一次渲染前决定是否开启 TOC 侧边栏。
pub(super) fn count_toc_headings(body: &str, skip_matching_h1: Option<&str>) -> usize {
    let (mut in_fence, mut seen_body, mut count) = (false, false, 0usize);
    for line in body.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") { in_fence = !in_fence; continue; }
        if in_fence || t.is_empty() { continue; }
        if let Some(rest) = t.strip_prefix('#') {
            let h = 1 + rest.bytes().take_while(|&b| b == b'#').count();
            let after = &rest[h - 1..];
            if h <= 3 && after.starts_with(' ') {
                if h == 1 && !seen_body && skip_matching_h1.is_some_and(|n| heading_matches_note_name(after.trim(), n)) { continue; }
                count += 1;
            }
        }
        seen_body = true;
    }
    count
}

pub(super) fn strip_frontmatter(text: &str) -> (Frontmatter, &str) {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(after_open) = trimmed.strip_prefix("---\n").or_else(|| trimmed.strip_prefix("---\r\n")) else {
        return (Frontmatter::default(), text);
    };
    let (mut fm, mut offset) = (Frontmatter::default(), 0usize);
    for raw_line in after_open.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        offset += raw_line.len();
        if matches!(line.trim(), "---" | "...") {
            return (fm, after_open[offset..].trim_start_matches(['\r', '\n']));
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            let v = if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) { &v[1..v.len() - 1] } else { v };
            match k.trim() {
                "date" if fm.date.is_empty() => fm.date = v.to_string(),
                "summary" if fm.summary.is_empty() => fm.summary = v.to_string(),
                _ => {}
            }
        }
    }
    (Frontmatter::default(), text)
}

struct MdBuilder<'a> {
    ui: &'a UiState, reader: bool, skip_h1: Option<&'a str>, nested: bool, width: usize,
    known: Option<&'a HashSet<String>>, lines: Vec<MdLine>, out: Option<Vec<Line<'static>>>,
    toc: Vec<TocEntry>, styles: Vec<Style>, lists: Vec<ListState>,
    quote_depth: usize, item_depth: usize, in_code: bool, in_link: bool, in_url: bool,
    at_start: bool, table: Option<TableBuild>, active_h: Option<u8>, pending_h1: Option<String>,
    seen_body: bool, after_h: bool, item_loose: Vec<bool>, list_loose: Vec<bool>,
    pending_gap: bool, h2_count: usize, item_kw: bool,
}

impl<'a> MdBuilder<'a> {
    fn new(ui: &'a UiState, reader: bool, skip_h1: Option<&'a str>, nested: bool, width: usize, known: Option<&'a HashSet<String>>) -> Self {
        Self {
            ui, reader, skip_h1, nested, width, known, lines: vec![MdLine::new(0)], out: None,
            toc: Vec::new(), styles: vec![Style::default().fg(ui.palette.body)], lists: Vec::new(),
            quote_depth: 0, item_depth: 0, in_code: false, in_link: false, in_url: false,
            at_start: true, table: None, active_h: None, pending_h1: None, seen_body: false,
            after_h: false, item_loose: Vec::new(), list_loose: Vec::new(), pending_gap: false,
            h2_count: 0, item_kw: false,
        }
    }
    fn style(&self) -> Style { *self.styles.last().unwrap_or(&Style::default()) }
    fn hang(&self) -> usize { self.lists.last().map_or(0, |l| l.item_hang) }

    fn start_line(&mut self, hang: usize, force_new: bool) {
        if (force_new && !self.at_start) || self.lines.last().is_none_or(|l| !l.spans.is_empty()) {
            self.lines.push(MdLine::new(hang));
        } else if let Some(l) = self.lines.last_mut() {
            l.hang = hang;
        }
        self.at_start = true;
    }
    fn ensure_nl(&mut self, hang: usize) { self.start_line(hang, false); }
    fn ensure_gap(&mut self) {
        if !self.lines.iter().any(|l| !l.spans.is_empty()) { return; }
        let trailing = self.lines.iter().rev().take_while(|l| l.spans.is_empty()).count();
        if trailing < 2 { self.lines.push(MdLine::new(0)); } else { self.lines.truncate(self.lines.len() - (trailing - 2)); }
    }
    fn flush_reader(&mut self) {
        let Some(out) = self.out.as_mut() else { return };
        let mut trimmed = std::mem::take(&mut self.lines);
        self.lines.push(MdLine::new(0));
        while trimmed.last().is_some_and(|l| l.spans.is_empty()) { trimmed.pop(); }
        let dim = self.ui.palette.dim;
        for mut line in trimmed {
            if line.spans.is_empty() {
                if !out.last().is_some_and(|l| l.spans.is_empty()) { out.push(Line::default()); }
                continue;
            }
            line.dim_missing_notes(dim, self.known);
            if let Some(level) = line.heading_level.filter(|&l| l <= 3) {
                let title = line_plain(&line.spans).trim().trim_start_matches(['▍', '▸']).trim().to_string();
                if !title.is_empty() { self.toc.push(TocEntry { level, title, line: out.len() }); }
            }
            out.extend(wrap_lines(line.spans, self.width.max(1), line.hang));
        }
        self.at_start = true;
    }

    fn write_prefix(&mut self, emit_marker: bool) {
        let Some(line) = self.lines.last_mut().filter(|l| l.spans.is_empty()) else { return };
        let mut hang = 0usize;
        if self.quote_depth > 0 {
            let text = "│ ".repeat(self.quote_depth);
            hang += UnicodeWidthStr::width(text.as_str());
            line.spans.push(Span::styled(text, Style::default().fg(self.ui.palette.dim)));
        }
        if emit_marker {
            let depth = self.lists.len().saturating_sub(1);
            if let Some(list) = self.lists.last_mut() {
                if depth > 0 { let ind = "  ".repeat(depth); hang += ind.len(); line.spans.push(Span::raw(ind)); }
                let m = if list.ordered { let n = list.next; list.next += 1; format!("{n}. ") }
                    else if depth % 2 == 1 { "- ".into() } else { "• ".into() };
                hang += UnicodeWidthStr::width(m.as_str());
                line.spans.push(Span::styled(m, Style::default().fg(self.ui.palette.summary)));
                list.item_hang = hang;
            }
        } else if self.item_depth > 0 {
            let target = self.lists.last().map_or(hang, |l| l.item_hang);
            if target > hang { line.spans.push(Span::raw(" ".repeat(target - hang))); hang = target; }
        }
        line.hang = hang;
    }

    fn push_spans(&mut self, spans: Vec<Span<'static>>) {
        if let Some(t) = self.table.as_mut() { t.current_cell.extend(spans); return; }
        if self.at_start { self.write_prefix(false); self.at_start = false; }
        if let Some(l) = self.lines.last_mut() { l.spans.extend(spans); }
    }

    fn append_text(&mut self, text: &str, style: Style) {
        if self.table.is_some() {
            self.push_spans(paint_inline(self.ui, text, style, false));
            return;
        }
        let (ends_nl, hang) = (text.ends_with('\n'), self.hang());
        if !text.contains('\n') {
            self.push_spans(paint_inline(self.ui, text, style, self.reader));
            return;
        }
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            if !part.is_empty() { self.push_spans(paint_inline(self.ui, part, style, self.reader)); }
            if parts.peek().is_some() { self.lines.push(MdLine::new(hang)); self.at_start = true; }
        }
        if ends_nl { self.ensure_nl(hang); }
    }

    fn append_code(&mut self, raw: &str) {
        let p = self.ui.palette;
        let trimmed = raw.trim();
        let linked = self.reader && (
            self.known.is_some_and(|k| k.contains(&trimmed.strip_suffix(".md").unwrap_or(trimmed).to_lowercase()))
            || task_id_at(trimmed, 0).is_some_and(|(e, _)| e == trimmed.len())
        );
        let spans = if self.reader {
            let st = if linked { Style::default().fg(p.mention).add_modifier(Modifier::UNDERLINED) } else { Style::default().fg(p.mist) };
            vec![Span::styled(raw.to_string(), st)]
        } else if matches!(p.code_bg, Color::Reset) {
            vec![Span::styled(raw.to_string(), self.style().fg(p.summary))]
        } else {
            let st = self.style().fg(p.summary).bg(p.code_bg);
            vec![Span::styled(" ", st), Span::styled(raw.to_string(), st), Span::styled(" ", st)]
        };
        self.push_spans(spans);
    }

    fn run(&mut self, text: &str) {
        let normalized = normalize_note_links(text);
    let events = TextMergeStream::new(Parser::new_ext(&normalized, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS));
        for event in events {
            if let Some(buf) = self.pending_h1.as_mut() {
                match event {
                    Event::Text(t) | Event::Code(t) => buf.push_str(t.as_ref()),
                    Event::SoftBreak | Event::HardBreak => buf.push(' '),
                    Event::End(TagEnd::Heading(_)) => {
                        let title = self.pending_h1.take().unwrap_or_default();
                        self.after_h = false;
                        if !title.trim().is_empty() && !self.skip_h1.is_some_and(|n| heading_matches_note_name(&title, n)) {
                            self.seen_body = true;
                            if let Some(out) = self.out.as_mut() {
                                let t = title.trim().to_string();
                                self.toc.push(TocEntry { level: 1, title: t.clone(), line: out.len() });
                                out.extend(wrap_lines(vec![Span::styled(t, Style::default().fg(self.ui.palette.accent).add_modifier(Modifier::BOLD))], self.width, 0));
                            }
                            self.after_h = true;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            match event {
                Event::Start(tag) => self.on_start(tag),
                Event::End(tag) => self.on_end(tag),
                Event::Text(t) => {
                    if !t.trim().is_empty() { self.seen_body = true; }
                    let style = self.style();
                    let display = if self.reader && self.active_h.is_none() && self.in_url
                        && (t.starts_with("http://") || t.starts_with("https://"))
                    { short_url_label(t.as_ref()) } else { Cow::Borrowed(t.as_ref()) };
                    if self.item_kw {
                        self.item_kw = false;
                        if self.active_h.is_none() && !self.in_code && !self.in_link {
                            if let Some((kw, rest)) = split_item_keyword(&display) {
                                self.append_text(kw, style.fg(self.ui.palette.self_corner).add_modifier(Modifier::BOLD));
                                if !rest.is_empty() { self.append_text(rest, style); }
                                continue;
                            }
                        }
                    }
                    self.append_text(&display, style);
                }
                Event::Code(c) => { self.seen_body = true; self.item_kw = false; self.append_code(c.as_ref()); }
                Event::SoftBreak | Event::HardBreak => {
                    if let Some(t) = self.table.as_mut() { t.current_cell.push(Span::raw("\n")); }
                    else { self.ensure_nl(if self.in_code && matches!(event, Event::SoftBreak) { 0 } else { self.hang() }); }
                }
                Event::Rule if self.table.is_none() => {
                    self.seen_body = true;
                    self.start_line(0, true);
                    if let Some(l) = self.lines.last_mut() { l.spans.push(Span::styled("─".repeat(12), Style::default().fg(self.ui.palette.dim))); }
                    self.ensure_nl(0);
                }
                Event::TaskListMarker(checked) => {
                    self.seen_body = true;
                    self.append_text(if checked { "[x] " } else { "[ ] " }, self.style().fg(self.ui.palette.summary));
                }
                Event::Html(raw) | Event::InlineHtml(raw) => { self.seen_body = true; self.append_text(raw.as_ref(), self.style()); }
                Event::InlineMath(m) | Event::DisplayMath(m) => self.append_text(m.as_ref(), self.style().fg(self.ui.palette.summary)),
                _ => {}
            }
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        let p = self.ui.palette;
        match tag {
            Tag::Strong => {
                self.item_kw = false;
                let s = self.style().add_modifier(Modifier::BOLD);
                self.styles.push(if s.fg == Some(p.body) { s.fg(p.self_corner) } else { s });
            }
            Tag::Emphasis => self.styles.push(self.style().add_modifier(Modifier::ITALIC)),
            Tag::Strikethrough => self.styles.push(self.style().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.item_kw = false; self.in_link = true;
                let d = dest_url.trim().trim_matches(|c| c == '<' || c == '>');
                self.in_url = d.starts_with("http://") || d.starts_with("https://");
                self.styles.push(self.style().fg(p.mention).add_modifier(Modifier::UNDERLINED));
            }
            Tag::Heading { level, .. } => {
                if self.reader && !self.seen_body && level == HeadingLevel::H1 && self.skip_h1.is_some() {
                    self.pending_h1 = Some(String::new());
                    return;
                }
                self.seen_body = true; self.after_h = false; self.pending_gap = false; self.item_kw = false;
                if self.out.is_none() {
                    self.start_line(0, true);
                    if self.lines.iter().any(|l| !l.spans.is_empty()) { self.ensure_gap(); }
                    self.styles.push(self.style().fg(p.summary).add_modifier(Modifier::BOLD));
                    return;
                }
                self.flush_reader();
                let lvl = match level { HeadingLevel::H1 => 1, HeadingLevel::H2 => 2, HeadingLevel::H3 => 3, HeadingLevel::H4 => 4, HeadingLevel::H5 => 5, HeadingLevel::H6 => 6 };
                let had = self.out.as_ref().is_some_and(|o| !o.is_empty() && !o.last().is_some_and(|l| l.spans.is_empty()));
                if had { self.out.as_mut().unwrap().push(Line::default()); }
                if lvl == 2 && had && !self.nested { self.out.as_mut().unwrap().push(Line::default()); }
                self.active_h = Some(lvl);
                if let Some(line) = self.lines.last_mut() {
                    line.heading_level = Some(lvl);
                    match lvl {
                        1 | 2 if self.nested => { line.spans.push(Span::styled("▍", Style::default().fg(p.mist).add_modifier(Modifier::BOLD))); self.at_start = false; }
                        2 => {
                            self.h2_count += 1;
                            let st = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
                            line.spans.push(Span::styled("▍", st));
                            line.spans.push(Span::styled(format!("{:02} ", self.h2_count), st));
                            self.at_start = false;
                        }
                        3 => { line.spans.push(Span::styled("▸ ", Style::default().fg(p.dim))); self.at_start = false; }
                        _ => {}
                    }
                }
                let fg = if (self.nested && lvl <= 2) || lvl == 2 { p.self_corner } else if lvl == 1 { p.accent } else { p.summary };
                self.styles.push(Style::default().fg(fg).add_modifier(Modifier::BOLD));
            }
            Tag::Paragraph => {
                self.after_h = false;
                if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
            }
            Tag::BlockQuote(_) => {
                self.seen_body = true; self.after_h = false;
                if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                self.start_line(self.hang(), true);
                self.quote_depth += 1;
            }
            Tag::List(start) => {
                self.seen_body = true;
                if self.lists.is_empty() {
                    self.start_line(0, true);
                    let has_prev = self.lines.iter().any(|l| !l.spans.is_empty()) || self.out.as_ref().is_some_and(|o| !o.is_empty());
                    if !self.after_h && has_prev { self.ensure_gap(); }
                }
                self.after_h = false; self.pending_gap = false;
                self.list_loose.push(false);
                self.lists.push(ListState { ordered: start.is_some(), next: start.unwrap_or(1), item_hang: 0 });
                self.start_line(self.hang(), true);
            }
            Tag::Item => {
                self.seen_body = true; self.after_h = false;
                self.start_line(0, true);
                if self.list_loose.last().copied().unwrap_or(false) { self.ensure_gap(); }
                self.pending_gap = false; self.item_depth += 1; self.item_loose.push(false);
                self.write_prefix(true); self.at_start = false; self.item_kw = self.reader;
            }
            Tag::CodeBlock(_) => {
                self.seen_body = true; self.after_h = false;
                if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                if self.table.is_none() { self.start_line(0, true); }
                self.in_code = true;
                self.styles.push(self.style().fg(p.summary));
            }
            Tag::Table(alignments) => {
                self.seen_body = true; self.after_h = false;
                if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
                if self.out.is_some() { self.flush_reader(); } else { self.start_line(0, true); }
                self.table = Some(TableBuild::new(alignments));
            }
            Tag::TableHead => if let Some(t) = self.table.as_mut() { t.in_head = true; },
            Tag::TableRow => if let Some(t) = self.table.as_mut() { t.current_row.clear(); },
            Tag::TableCell => if let Some(t) = self.table.as_mut() { t.current_cell.clear(); },
            _ => {}
        }
    }

    fn on_end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link | TagEnd::CodeBlock => {
                if self.styles.len() > 1 { self.styles.pop(); }
                if matches!(tag, TagEnd::Link) { self.in_link = false; self.in_url = false; }
                if matches!(tag, TagEnd::CodeBlock) {
                    self.in_code = false;
                    if self.table.is_none() { self.ensure_nl(0); if self.lists.is_empty() { self.ensure_gap(); } }
                }
            }
            TagEnd::Heading(_) => {
                if self.styles.len() > 1 { self.styles.pop(); }
                self.active_h = None;
                if self.out.is_some() { self.flush_reader(); } else { self.ensure_nl(0); }
                self.after_h = true;
            }
            TagEnd::Paragraph if self.table.is_none() => {
                self.ensure_nl(self.hang());
                if self.lists.is_empty() { self.ensure_gap(); }
                else { if let Some(l) = self.item_loose.last_mut() { *l = true; } self.pending_gap = true; }
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.ensure_nl(self.hang());
                if self.lists.is_empty() { self.ensure_gap(); }
            }
            TagEnd::Item => {
                self.item_kw = false; self.item_depth = self.item_depth.saturating_sub(1);
                self.ensure_nl(self.hang());
                let loose = self.item_loose.pop().unwrap_or(false);
                if let Some(f) = self.list_loose.last_mut() { *f |= loose; }
                self.pending_gap = false;
            }
            TagEnd::List(_) => {
                self.lists.pop(); self.list_loose.pop();
                self.ensure_nl(self.hang());
                if self.lists.is_empty() { self.ensure_gap(); }
            }
            TagEnd::TableCell => if let Some(t) = self.table.as_mut() { t.current_row.push(std::mem::take(&mut t.current_cell)); },
            TagEnd::TableRow => if let Some(t) = self.table.as_mut() { t.push_row(); },
            TagEnd::TableHead => if let Some(t) = self.table.as_mut() { if !t.current_row.is_empty() { t.push_row(); } t.in_head = false; },
            TagEnd::Table => if let Some(mut built) = self.table.take() {
                built.push_row();
                if let Some(out) = self.out.as_mut() {
                    if !self.after_h && !out.is_empty() && !out.last().is_some_and(|l| l.spans.is_empty()) { out.push(Line::default()); }
                    out.extend(render_table_adaptive(self.ui, built, self.width, self.known));
                    if !out.last().is_some_and(|l| l.spans.is_empty()) { out.push(Line::default()); }
                    self.after_h = false;
                } else {
                    for line in render_table_boxed(self.ui, built, self.width, false, self.known) {
                        self.start_line(0, true);
                        if let Some(l) = self.lines.last_mut() { l.spans = line.spans; l.hang = 0; }
                        self.at_start = false; self.ensure_nl(0);
                    }
                    self.ensure_gap();
                }
            },
            _ => {}
        }
    }
}

fn split_item_keyword(text: &str) -> Option<(&str, &str)> {
    let mut w = 0usize;
    for (i, ch) in text.char_indices() {
        if ch == '\n' { return None; }
        if matches!(ch, '：' | ':') { return (w >= 2 && w <= 24).then(|| (&text[..i + ch.len_utf8()], &text[i + ch.len_utf8()..])); }
        w += UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if w > 24 { return None; }
    }
    None
}

fn paint_inline(ui: &UiState, text: &str, base: Style, autolink: bool) -> Vec<Span<'static>> {
    let (mut spans, mut i, mut plain) = (Vec::new(), 0, 0);
    let term_st = base.add_modifier(Modifier::UNDERLINED);
    let url_st = base.fg(ui.palette.mention).add_modifier(Modifier::UNDERLINED);
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch == '【' {
            let body = i + '【'.len_utf8();
            if let Some(close) = text[body..].find('】') {
                let name = &text[body..body + close];
                if !name.is_empty() && !name.contains(['【', '】', '\n']) {
                    if plain < i { spans.push(Span::styled(text[plain..i].to_string(), base)); }
                    spans.push(Span::styled(name.to_string(), term_st));
                    i = body + close + '】'.len_utf8(); plain = i; continue;
                }
            }
        }
        if autolink {
            if let Some((end, is_url)) = bare_link_at(text, i) {
                if plain < i { spans.push(Span::styled(text[plain..i].to_string(), base)); }
                let raw = &text[i..end];
                spans.push(if is_url { Span::styled(short_url_label(raw).into_owned(), url_st) } else { Span::styled(raw.to_string(), term_st) });
                i = end; plain = end; continue;
            }
        }
        i += ch.len_utf8();
    }
    if plain < text.len() { spans.push(Span::styled(text[plain..].to_string(), base)); }
    if spans.is_empty() { spans.push(Span::styled(String::new(), base)); }
    spans
}

fn table_widths(table: &TableBuild, width: usize) -> (usize, Vec<usize>, Vec<usize>) {
    let cols = table.alignments.len().max(table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0));
    let mut desired = vec![1usize; cols];
    for row in &table.rows {
        for (i, cell) in row.cells.iter().enumerate() { desired[i] = desired[i].max(span_width(cell).max(1)); }
    }
    let budget = width.max(1).saturating_sub(3 * cols + 1).max(cols);
    let (mut widths, mut sum) = (desired.clone(), desired.iter().sum::<usize>());
    while sum > budget {
        if let Some((i, _)) = widths.iter().enumerate().filter(|(_, w)| **w > 1).max_by_key(|(_, w)| *w) { widths[i] -= 1; sum -= 1; } else { break; }
    }
    (cols, desired, widths)
}

fn render_table_adaptive(ui: &UiState, table: TableBuild, width: usize, known: Option<&HashSet<String>>) -> Vec<Line<'static>> {
    let (cols, desired, widths) = table_widths(&table, width);
    if cols == 0 || table.rows.is_empty() { return Vec::new(); }
    if !(cols >= 2 && (width < cols * 10 || desired.iter().zip(&widths).any(|(&d, &w)| d >= MIN_READABLE_COL && w < MIN_READABLE_COL))) {
        return render_table_boxed(ui, table, width, true, known);
    }
    let p = ui.palette;
    let headers: Vec<String> = table.rows.first().filter(|r| r.is_header)
        .map(|r| (0..cols).map(|c| r.cells.get(c).map(|cell| line_plain(cell).trim().to_string()).unwrap_or_default()).collect())
        .unwrap_or_else(|| vec![String::new(); cols]);
    let data: Vec<&TableRow> = table.rows.iter().filter(|r| !r.is_header).collect();
    let title_st = Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD);
    let mut out = Vec::new();
    for (ri, row) in data.iter().enumerate() {
        let mut head = MdLine::new(2);
        head.spans.push(Span::styled("▪ ", Style::default().fg(p.accent)));
        if let Some(first) = row.cells.first() {
            for s in first {
                let st = if s.style.fg == Some(p.body) || s.style.fg.is_none() { s.style.patch(title_st) } else { s.style.add_modifier(Modifier::BOLD) };
                head.spans.push(Span::styled(s.content.to_string(), st));
            }
        }
        head.dim_missing_notes(p.dim, known);
        out.extend(wrap_lines(head.spans, width.max(1), 2));
        for col in 1..cols {
            let Some(cell) = row.cells.get(col).filter(|c| !line_plain(c).trim().is_empty()) else { continue };
            let mut field = MdLine::new(4);
            let name = headers.get(col).map(String::as_str).unwrap_or("");
            field.spans.push(Span::styled(if name.is_empty() { "  ".into() } else { format!("  {name}：") }, Style::default().fg(p.dim)));
            field.spans.extend(cell.iter().cloned());
            field.dim_missing_notes(p.dim, known);
            out.extend(wrap_lines(field.spans, width.max(1), 4));
        }
        if ri + 1 < data.len() { out.push(Line::default()); }
    }
    out
}

fn render_table_boxed(ui: &UiState, table: TableBuild, width: usize, row_div: bool, known: Option<&HashSet<String>>) -> Vec<Line<'static>> {
    let (cols, _, widths) = table_widths(&table, width);
    if cols == 0 { return Vec::new(); }
    let (border, row_sep) = (Style::default().fg(ui.palette.dim), Style::default().fg(ui.palette.dim).add_modifier(Modifier::DIM));
    let mut wrapped = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let (mut cells, mut h) = (Vec::with_capacity(cols), 1usize);
        for col in 0..cols {
            let mut spans = row.cells.get(col).cloned().unwrap_or_default();
            if row.is_header { for s in &mut spans { s.style = s.style.fg(ui.palette.summary).add_modifier(Modifier::BOLD); } }
            else { let mut dl = MdLine { spans, hang: 0, heading_level: None }; dl.dim_missing_notes(ui.palette.dim, known); spans = dl.spans; }
            let w = wrap_spans_hanging(spans, widths[col].max(1), 0);
            h = h.max(w.len().max(1));
            cells.push(w);
        }
        wrapped.push((row.is_header, cells, h));
    }
    let multiline = row_div && wrapped.iter().any(|(hd, _, h)| !hd && *h > 1);
    let total = wrapped.len();
    let mut out = vec![border_line(&widths, '┌', '┬', '┐', border)];
    for (idx, (is_header, cells, h)) in wrapped.into_iter().enumerate() {
        for ln in 0..h {
            let mut spans = vec![Span::styled("│", border)];
            for col in 0..cols {
                spans.push(Span::styled(" ", border));
                let content = cells[col].get(ln).cloned().unwrap_or_default();
                let pad = widths[col].saturating_sub(span_width(&content));
                let (lp, rp) = match table.alignments.get(col).copied().unwrap_or(Alignment::None) {
                    Alignment::Right => (pad, 0), Alignment::Center => (pad / 2, pad - pad / 2), _ => (0, pad),
                };
                if lp > 0 { spans.push(Span::raw(" ".repeat(lp))); }
                spans.extend(content);
                if rp > 0 { spans.push(Span::raw(" ".repeat(rp))); }
                spans.push(Span::styled(" │", border));
            }
            out.push(Line::from(spans));
        }
        if is_header { out.push(border_line(&widths, '├', '┼', '┤', border)); }
        else if multiline && idx + 1 < total { out.push(border_line(&widths, '├', '┼', '┤', row_sep)); }
        if idx + 1 == total { out.push(border_line(&widths, '└', '┴', '┘', border)); }
    }
    out
}

fn border_line(widths: &[usize], left: char, mid: char, right: char, style: Style) -> Line<'static> {
    let mut text = String::from(left);
    for (i, w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) { text.push('─'); }
        text.push(if i + 1 == widths.len() { right } else { mid });
    }
    Line::from(Span::styled(text, style))
}

fn is_ref_word(ch: char) -> bool { ch.is_alphanumeric() || matches!(ch, '_' | '-') }

fn task_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) || text[..at].chars().next_back().is_some_and(is_ref_word) { return None; }
    let (bytes, is_hex, mut i) = (text.as_bytes(), |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b), at);
    while i < bytes.len() && is_hex(bytes[i]) { i += 1; }
    let head = &text[at..i];
    if head.len() < 6 || !head.bytes().any(|b| b.is_ascii_alphabetic()) || bytes.get(i) != Some(&b'-') { return None; }
    i += 1;
    let tail = i;
    while i < bytes.len() && is_hex(bytes[i]) { i += 1; }
    (i > tail && i - tail <= 6 && !bytes.get(i).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')).then_some((i, &text[at..i]))
}

fn note_name_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    let prefix = ["R-", "P-", "A-", "Archive-"].into_iter().find(|p| rest.starts_with(p))?;
    if text[..at].ends_with(is_ref_word) { return None; }
    let name = &rest[prefix.len()..];
    let len = name.find(|c: char| !c.is_alphanumeric() && c != '-').unwrap_or(name.len());
    if len == 0 || name[len..].starts_with(is_ref_word) { return None; }
    let end = at + prefix.len() + len;
    let end = if text[end..].starts_with(".md") && !text[end + 3..].starts_with(is_ref_word) { end + 3 } else { end };
    Some((end, &text[at..end]))
}

fn bare_link_at(text: &str, at: usize) -> Option<(usize, bool)> {
    if let Some((end, _)) = task_id_at(text, at) { return Some((end, false)); }
    let rest = text.get(at..)?;
    if !(rest.starts_with("http://") || rest.starts_with("https://")) || text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()) { return None; }
    let mut end = rest.find(|c: char| c.is_whitespace() || !c.is_ascii()).unwrap_or(rest.len());
    while let Some(ch) = rest[..end].chars().next_back().filter(|&c| ".,;:!?)]}".contains(c)) { end -= ch.len_utf8(); }
    (end > "https://".len()).then_some((at + end, true))
}

fn normalize_note_links(text: &str) -> Cow<'_, str> {
    if !text.contains("[[") { return Cow::Borrowed(text); }
    let (mut out, mut in_fence) = (String::with_capacity(text.len() + 16), false);
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") { in_fence = !in_fence; out.push_str(line); continue; }
        if in_fence { out.push_str(line); continue; }
        let mut rest = line;
        while let Some(open) = rest.find("[[") {
            let Some(close) = rest[open + 2..].find("]]") else { break };
            let name = rest[open + 2..open + 2 + close].trim();
            if name.is_empty() || name.contains(['[', ']', '\n', '\r']) { out.push_str(&rest[..open + 2]); rest = &rest[open + 2..]; continue; }
            out.push_str(&rest[..open]);
            out.push_str(&format!("[{name}](<rumi-note:{name}>)"));
            rest = &rest[open + 2 + close + 2..];
        }
        out.push_str(rest);
    }
    Cow::Owned(out)
}

fn short_url_label(url: &str) -> Cow<'_, str> {
    if UnicodeWidthStr::width(url) <= 42 { return Cow::Borrowed(url); }
    if let Some(after) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let host = after[..end].strip_prefix("www.").unwrap_or(&after[..end]);
        if !host.is_empty() { return Cow::Owned(format!("{host} ↗")); }
    }
    Cow::Owned(format!("{}… ↗", url.chars().take(32).collect::<String>()))
}

fn heading_matches_note_name(heading: &str, note_name: &str) -> bool {
    let (h, n) = (heading.trim(), note_name.trim().strip_suffix(".md").unwrap_or(note_name.trim()));
    if h.is_empty() || n.is_empty() { return false; }
    if h == n { return true; }
    fn strip(s: &str) -> &str { s.strip_prefix("P-").or_else(|| s.strip_prefix("R-")).or_else(|| s.strip_prefix("A-")).unwrap_or(s) }
    let (hs, ns) = (strip(h), strip(n));
    hs == ns || n.ends_with(&format!("-{hs}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui() -> UiState { UiState::new(crate::theme::load(), "tester".into(), ".".into()) }
    fn join(lines: &[Line<'_>]) -> String {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn frontmatter_h1_dedup_toc_and_note_links() {
        let (fm, body) = strip_frontmatter("---\ndate: 2026-12-18\nsummary: \"五件事总览\"\n---\n\n# 口味\n\n## 职责\n见 [[规则 A]]");
        assert_eq!(fm.summary_text().as_deref(), Some("2026-12-18 · 五件事总览"));
        assert!(body.starts_with("# 口味"));
        let known = HashSet::from(["规则 a".to_string()]);
        let doc = render_note_doc(&ui(), "R-Rumi-口味", "---\ndate: 2026-12-18\n---\n# 口味\n\n## 职责\n内容一\n\n### 细节\n内容二\n\n## 回话\n内容三", 80, &known);
        assert!(!join(&doc.lines).lines().any(|l| l.trim() == "口味"));
        assert_eq!(doc.toc.iter().map(|t| (t.level, t.title.as_str())).collect::<Vec<_>>(), vec![(2, "01 职责"), (3, "细节"), (2, "02 回话")]);
        assert_eq!(count_toc_headings(body, Some("R-Rumi-口味")), 1);
        assert!(normalize_note_links("~~~md\n[[示例]]\n~~~").contains("[[示例]]"));
        assert!(normalize_note_links("见 [[规则 A]]").contains("rumi-note:规则 A"));
    }

    #[test]
    fn tables_cards_urls_and_boundaries() {
        let (ui, known) = (ui(), HashSet::new());
        let md = "| 会话 | 状态 | 最后修改 | 累计场景 | 下一步 | 卡片 |\n|---|---|---|---|---|---|\n| 下单 | 进行中 | 未知 | 311 | 等待修复提交后重编验证并推进后续收口 | 2 |";
        let narrow = join(&render_note_doc(&ui, "P-表", md, 55, &known).lines);
        assert!(narrow.contains("▪ 下单") && narrow.contains("状态：进行中") && !narrow.contains('┌'));
        assert!(join(&render_note_doc(&ui, "P-表", md, 112, &known).lines).contains('┌'));

        let url = "https://tracker.example.test/?tenantCode=TNT221031&portfolioCode=POC250807";
        assert!(join(&render_note_doc(&ui, "P-链", &format!("会话：{url}"), 80, &known).lines).contains("tracker.example.test ↗"));

        let s = "笔记（R-Rumi-任务卡），已完成";
        assert_eq!(note_name_at(s, "笔记（".len()), Some(("笔记（".len() + "R-Rumi-任务卡".len(), "R-Rumi-任务卡")));
        assert_eq!(note_name_at("wordR-任务卡", 4), None);
        let t = "（c-1a2afa0cb9f-1e11）与 1a2b294b51f-d0d";
        assert_eq!(task_id_at(t, t.find("1a2b").unwrap()).unwrap().1, "1a2b294b51f-d0d");
    }
}
