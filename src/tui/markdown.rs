//! TUI Markdown 统一渲染器（含 frontmatter、表格与阅读视图）。

use std::borrow::Cow;
use std::sync::Arc;
use std::path::{Component, Path, PathBuf};

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd, TextMergeStream};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::dicts;
use super::links::{LinkSpan, RenderLine, choice_url, is_choice_dest, web_url};
use super::paint::{span_width, wrap_link_spans, wrap_spans_hanging};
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

pub(super) struct RenderedDoc { pub(super) frontmatter: Frontmatter, pub(super) lines: Vec<RenderLine>, pub(super) toc: Vec<TocEntry> }

struct MdLine { spans: Vec<LinkSpan>, hang: usize, heading_level: Option<u8> }
impl MdLine {
    fn new(hang: usize) -> Self { Self { spans: Vec::new(), hang, heading_level: None } }
}

/// `rumi-choice` 链接里的一段文字：整句是点下去发回的完整回答，`key` 的词才是可点的关键词。
struct ChoicePart { text: String, key: bool }

fn line_plain(spans: &[LinkSpan]) -> String { spans.iter().map(|s| s.content.as_ref()).collect() }

struct ListState { ordered: bool, next: u64, item_hang: usize }
struct TableRow { cells: Vec<Vec<LinkSpan>>, is_header: bool }
struct TableBuild {
    alignments: Vec<Alignment>, rows: Vec<TableRow>, in_head: bool,
    current_row: Vec<Vec<LinkSpan>>, current_cell: Vec<LinkSpan>,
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

pub(super) fn wrap_link_lines(spans: Vec<LinkSpan>, width: usize, hang: usize) -> Vec<RenderLine> {
    wrap_link_spans(spans, width, hang).into_iter().enumerate().map(|(i, row)| {
        let mut line = RenderLine::linked(row);
        line.wrapped = i > 0;
        line
    }).collect()
}

/// 对话流或文档面板：只有最新回复且不在生成中时，`rumi-choice` 选项才是可点链接；
/// `chosen` 是紧随该条回复之后的用户原话；`selected` 是当前键盘高亮的选项下标（默认 0）。
#[derive(Clone, Copy)]
enum RenderMode<'a> { Chat { choices_live: bool, chosen: Option<&'a str>, selected: Option<usize> }, Doc }

pub(super) fn render(ui: &UiState, text: &str, width: usize, choices_live: bool, chosen: Option<&str>, selected: Option<usize>) -> Vec<RenderLine> {
    render_with(ui, text, width.max(12), RenderMode::Chat { choices_live, chosen, selected }, None, None, dicts::table()).0
}

/// 抽取一条回复里所有 `rumi-choice` 的完整选项句（供键盘 ↑/↓ 切换与 Enter 发出）。
pub(super) fn extract_choices(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur: Option<String> = None;
    for event in Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS) {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                let d = dest_url.trim().trim_matches(|c| c == '<' || c == '>');
                if is_choice_dest(d) { cur = Some(String::new()); }
            }
            Event::End(TagEnd::Link) => {
                if let Some(s) = cur.take() {
                    let t = s.trim().to_string();
                    if !t.is_empty() { out.push(t); }
                }
            }
            Event::Text(t) | Event::Code(t) => if let Some(s) = cur.as_mut() { s.push_str(t.as_ref()); },
            Event::SoftBreak | Event::HardBreak => if let Some(s) = cur.as_mut() { s.push(' '); },
            _ => {}
        }
    }
    out
}

/// `doc_dir`：正在读的那篇笔记所在目录——笔记里的相对 `.md` 链接按它解析（不给就按 cwd）。
pub(super) fn render_doc(ui: &UiState, doc_name: &str, text: &str, width: usize, doc_dir: Option<&Path>) -> RenderedDoc {
    let (frontmatter, body) = strip_frontmatter(text);
    let (lines, toc) = render_with(ui, body, width.max(1), RenderMode::Doc, Some(doc_name), doc_dir, dicts::table());
    RenderedDoc { frontmatter, lines, toc }
}

fn render_with(ui: &UiState, text: &str, width: usize, mode: RenderMode<'_>, skip_h1: Option<&str>, md_base: Option<&Path>, dicts: Arc<dicts::Table>) -> (Vec<RenderLine>, Vec<TocEntry>) {
    let mut b = MdBuilder::new(ui, mode, skip_h1, width, md_base, dicts);
    b.run(text);
    b.flush();
    while b.out.last().is_some_and(|l| l.line.spans.is_empty()) { b.out.pop(); }
    (b.out, b.toc)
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
                if h == 1 && !seen_body && skip_matching_h1.is_some_and(|n| heading_matches_name(after.trim(), n)) { continue; }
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
    ui: &'a UiState, reader: bool, skip_h1: Option<&'a str>, width: usize,
    lines: Vec<MdLine>, out: Vec<RenderLine>,
    toc: Vec<TocEntry>, styles: Vec<Style>, lists: Vec<ListState>,
    quote_depth: usize, item_depth: usize, in_code: bool, in_link: bool, url: Option<Arc<str>>, md_dest: Option<String>,
    at_start: bool, table: Option<TableBuild>, active_h: Option<u8>, pending_h1: Option<Vec<LinkSpan>>,
    seen_body: bool, after_h: bool, item_loose: Vec<bool>, list_loose: Vec<bool>,
    pending_gap: bool, h2_count: usize, item_kw: bool, md_base: Option<PathBuf>,
    /// 术语词表：对话流与 md 详情面板都套（`None` 就不做词条链接）。
    dicts: Option<Arc<dicts::Table>>,
    /// 最新一段回复且不在生成中：`rumi-choice` 选项是可点的下划线链接；否则（旧回复／生成中／文档面板）失活。
    choices_live: bool,
    /// 紧随该条回复之后的用户原话（trim 后）：与某个 `rumi-choice` 的完整选项句相等时，给该项加划线标记。
    chosen: Option<&'a str>,
    /// 正在收集一个 `rumi-choice` 链接的分段文字：整段是发回的完整选项句，被加粗/强调的段是可点关键词。
    choice_parts: Option<Vec<ChoicePart>>,
    /// 选项链接里正在强调中的嵌套深度（>0 表示当前文字是关键词）。
    choice_strong: u32,
    /// 当前消息里已渲染的 `rumi-choice` 条数（用于统一加上 A. / B. / C. 前缀，与权限弹窗一致）。
    choice_index: usize,
    /// 可点态下当前键盘高亮的选项下标（默认 0）。
    choice_selected: Option<usize>,
}

impl<'a> MdBuilder<'a> {
    fn new(ui: &'a UiState, mode: RenderMode<'a>, skip_h1: Option<&'a str>, width: usize, md_base: Option<&Path>, dict: Arc<dicts::Table>) -> Self {
        let reader = matches!(mode, RenderMode::Doc);
        let (choices_live, chosen, choice_selected) = match mode {
            RenderMode::Chat { choices_live, chosen, selected } => (choices_live, chosen, selected),
            RenderMode::Doc => (false, None, None),
        };
        Self {
            ui, reader, skip_h1, width, md_base: md_base.map(Path::to_path_buf), lines: vec![MdLine::new(0)], out: Vec::new(),
            toc: Vec::new(), styles: vec![Style::default().fg(ui.palette.body)], lists: Vec::new(),
            quote_depth: 0, item_depth: 0, in_code: false, in_link: false, url: None, md_dest: None,
            at_start: true, table: None, active_h: None, pending_h1: None, seen_body: false,
            after_h: false, item_loose: Vec::new(), list_loose: Vec::new(), pending_gap: false,
            h2_count: 0, item_kw: false, dicts: Some(dict), choices_live, chosen, choice_parts: None, choice_strong: 0, choice_index: 0, choice_selected,
        }
    }
    fn style(&self) -> Style { *self.styles.last().unwrap_or(&Style::default()) }
    fn hang(&self) -> usize { self.lists.last().map_or(0, |l| l.item_hang) }

    fn push_choice_text(&mut self, text: &str) {
        let Some(parts) = self.choice_parts.as_mut() else { return };
        let key = self.choice_strong > 0;
        if let Some(last) = parts.last_mut().filter(|part| part.key == key) { last.text.push_str(text); }
        else { parts.push(ChoicePart { text: text.to_string(), key }); }
    }

    /// 一个 `rumi-choice` 链接收尾：整句是点击后发回的回答；描述统一用 `dim` 暗色；
    /// 统一在行首加上 `A. `、`B. `、`C. ` 前缀，首条选项上方保证 `CHOICE_TOP_GAP`（2）行留白，与权限弹窗一致；
    /// 结论词（强调段）在可点态与已选中态用纯白高亮加粗 + 下划线（只有可点态挂命中目标）；
    /// 未选中态整项灰色无下划线（结论词保留加粗区分层次）。
    fn finish_choice(&mut self) {
        let Some(parts) = self.choice_parts.take() else { return };
        self.choice_strong = 0;
        let payload: String = parts.iter().map(|part| part.text.as_str()).collect::<String>().trim().to_string();
        if payload.is_empty() { return; }
        let p = self.ui.palette;
        let has_key = parts.iter().any(|part| part.key && !part.text.trim().is_empty());
        let plain_style = Style::default().fg(p.dim);
        let idx = self.choice_index;
        self.choice_index += 1;
        // 第一条选项上方统一留够 CHOICE_TOP_GAP（2）行空白（直接写进 self.out，避免被 flush 折成 1 行）。
        // 可点态（尚未回复）时，把选项前紧挨着的那句话（最后一段非空行）染成主题色，回复后自动恢复。
        if !self.reader && idx == 0 {
            let cur_line = self.lines.pop();
            let has_prev = self.lines.iter().any(|l| !l.spans.is_empty()) || self.out.iter().any(|l| !l.line.spans.is_empty());
            if has_prev {
                self.flush();
                if self.choices_live {
                    let mut lead_start: Option<usize> = None;
                    for i in (0..self.out.len()).rev() {
                        let empty = self.out[i].line.spans.is_empty() || self.out[i].line.spans.iter().all(|s| s.content.trim().is_empty());
                        if empty {
                            if lead_start.is_some() { break; }
                            continue;
                        }
                        lead_start = Some(i);
                        for span in &mut self.out[i].line.spans {
                            span.style.fg = Some(p.accent);
                        }
                    }
                    // 引导句上方空 1 行（前面还有非空内容且紧挨着没空行时补一行）。
                    if let Some(ls) = lead_start && ls > 0 {
                        let prev_empty = self.out[ls - 1].line.spans.is_empty() || self.out[ls - 1].line.spans.iter().all(|s| s.content.trim().is_empty());
                        if !prev_empty {
                            self.out.insert(ls, RenderLine::default());
                        }
                    }
                }
                let trailing = self.out.iter().rev().take_while(|l| l.line.spans.is_empty()).count();
                for _ in trailing..super::candidates::CHOICE_TOP_GAP {
                    self.out.push(RenderLine::default());
                }
            }
            self.lines.clear();
            if let Some(cur) = cur_line { self.lines.push(cur); }
        }
        // 选项之间一律紧排：md 把「正文要点列表＋空行＋选项列表」当成一个松列表，
        // 会在每一项之间插空行；选项是交互控件，不跟着松（上方第一个选项的 CHOICE_TOP_GAP 不变）。
        if idx > 0 && self.lines.len() >= 2 {
            let end = self.lines.len() - 1;
            let mut start = end;
            while start > 0 && self.lines[start - 1].spans.is_empty() { start -= 1; }
            if start < end { self.lines.drain(start..end); }
        }
        let prefix = super::candidates::choice_prefix(idx);
        let prefix_w = UnicodeWidthStr::width(prefix.as_str());
        let is_selected = self.choices_live && self.choice_selected == Some(idx);
        let (key_style, web_opt, desc_style) = if is_selected {
            (
                Style::default().fg(p.ink).bg(p.accent).add_modifier(Modifier::BOLD),
                Some(choice_url(&payload)),
                Style::default().fg(p.ink).bg(p.accent),
            )
        } else if self.choices_live {
            (Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD | Modifier::UNDERLINED), Some(choice_url(&payload)), plain_style)
        } else if self.chosen.is_some_and(|c| c == payload) {
            (Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD | Modifier::UNDERLINED), None, plain_style)
        } else {
            (Style::default().fg(p.dim).add_modifier(Modifier::BOLD), None, plain_style)
        };
        let prefix_style = if is_selected {
            Style::default().fg(p.ink).bg(p.accent).add_modifier(Modifier::BOLD)
        } else if self.choices_live || self.chosen.is_some_and(|c| c == payload) {
            Style::default().fg(p.self_corner).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.dim).add_modifier(Modifier::BOLD)
        };
        // 若当前在无序列表项开头，把 `• ` 替换为 `A. `、`B. `、`C. ` 并让续行与文字对齐。
        if let Some(line) = self.lines.last_mut()
            && line.spans.len() == 1
            && line.spans[0].content.trim() == "•"
        {
            line.spans.clear();
            line.hang = prefix_w;
        }
        if let Some(line) = self.lines.last_mut() {
            line.spans.push(LinkSpan::styled(prefix, prefix_style));
        }
        let spans = parts.into_iter().filter(|part| !part.text.is_empty()).map(|part| {
            if part.key || !has_key {
                LinkSpan::styled(part.text, key_style).web(web_opt.clone())
            } else {
                LinkSpan::styled(part.text, desc_style)
            }
        }).collect::<Vec<_>>();
        self.push_spans(spans);
        self.seen_body = true;
    }

    fn start_line(&mut self, hang: usize, force_new: bool) {
        if (force_new && !self.at_start) || self.lines.last().is_none_or(|l| !l.spans.is_empty()) { self.lines.push(MdLine::new(hang)); }
        else if let Some(l) = self.lines.last_mut() { l.hang = hang; }
        self.at_start = true;
    }
    fn flush_gap(&mut self) {
        self.seen_body = true; self.after_h = false;
        if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
        self.pending_gap = false;
    }
    fn ensure_gap(&mut self) {
        if !self.lines.iter().any(|l| !l.spans.is_empty()) { return; }
        let trailing = self.lines.iter().rev().take_while(|l| l.spans.is_empty()).count();
        if trailing < 2 { self.lines.push(MdLine::new(0)); } else { self.lines.truncate(self.lines.len() - (trailing - 2)); }
    }
    fn flush(&mut self) {
        let mut trimmed = std::mem::take(&mut self.lines);
        self.lines.push(MdLine::new(0));
        while trimmed.last().is_some_and(|l| l.spans.is_empty()) { trimmed.pop(); }
        for line in trimmed {
            if line.spans.is_empty() {
                if !self.out.last().is_some_and(|l| l.line.spans.is_empty()) { self.out.push(RenderLine::default()); }
                continue;
            }
            if self.reader {
                if let Some(level) = line.heading_level.filter(|&l| l <= 3) {
                    let title = line_plain(&line.spans).trim().trim_start_matches(['▍', '▸']).trim().to_string();
                    if !title.is_empty() { self.toc.push(TocEntry { level, title, line: self.out.len() }); }
                }
            }
            self.out.extend(wrap_link_lines(line.spans, self.width.max(1), line.hang));
        }
        self.at_start = true;
    }

    fn write_prefix(&mut self, emit_marker: bool) {
        let Some(line) = self.lines.last_mut().filter(|l| l.spans.is_empty()) else { return };
        let mut hang = 0usize;
        if self.quote_depth > 0 {
            let text = "│ ".repeat(self.quote_depth);
            hang += UnicodeWidthStr::width(text.as_str());
            line.spans.push(LinkSpan::styled(text, Style::default().fg(self.ui.palette.dim)));
        }
        if emit_marker {
            let depth = self.lists.len().saturating_sub(1);
            if let Some(list) = self.lists.last_mut() {
                if depth > 0 { let ind = "  ".repeat(depth); hang += ind.len(); line.spans.push(LinkSpan::raw(ind)); }
                let m = if list.ordered { let n = list.next; list.next += 1; format!("{n}. ") }
                    else if depth % 2 == 1 { "- ".into() } else { "• ".into() };
                hang += UnicodeWidthStr::width(m.as_str());
                line.spans.push(LinkSpan::styled(m, Style::default().fg(self.ui.palette.dim)));
                list.item_hang = hang;
            }
        } else if self.item_depth > 0 {
            let target = self.lists.last().map_or(hang, |l| l.item_hang);
            if target > hang { line.spans.push(LinkSpan::raw(" ".repeat(target - hang))); hang = target; }
        }
        line.hang = hang;
    }

    fn push_spans(&mut self, spans: Vec<LinkSpan>) {
        if let Some(t) = self.table.as_mut() { t.current_cell.extend(spans); return; }
        if self.at_start { self.write_prefix(false); self.at_start = false; }
        if let Some(l) = self.lines.last_mut() { l.spans.extend(spans); }
    }

    /// 笔记内相对 `.md` 的解析基准：读者面板按文档所在目录，对话流按 cwd。
    fn md_base(&self) -> &Path { self.md_base.as_deref().unwrap_or(&self.ui.cwd) }

    fn append_text(&mut self, text: &str, style: Style) {
        if let Some(url) = self.url.clone() {
            self.push_spans(vec![LinkSpan::styled(text.to_string(), style).web(Some(url))]);
            return;
        }
        if self.table.is_some() {
            self.push_spans(paint_inline(self.ui, text, self.md_base(), style, !self.in_link && !self.in_code, self.dicts.as_deref()));
            return;
        }
        let (ends_nl, hang) = (text.ends_with('\n'), self.hang());
        if !text.contains('\n') {
            self.push_spans(paint_inline(self.ui, text, self.md_base(), style, !self.in_link && !self.in_code, self.dicts.as_deref()));
            return;
        }
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            if !part.is_empty() { self.push_spans(paint_inline(self.ui, part, self.md_base(), style, !self.in_link && !self.in_code, self.dicts.as_deref())); }
            if parts.peek().is_some() { self.lines.push(MdLine::new(hang)); self.at_start = true; }
        }
        if ends_nl { self.start_line(hang, false); }
    }

    fn append_code(&mut self, raw: &str) {
        if let Some(url) = self.url.clone() {
            self.push_spans(vec![LinkSpan::styled(raw.to_string(), self.style()).web(Some(url))]);
            return;
        }
        let p = self.ui.palette;
        // 只有三档：一档 `self_corner` 加粗（结论/标题/加粗）> 二档 `body`（论点/列表描述/行内代码）> 三档 `dim`（引用/补充说明/标记与边框）。
        let fg = p.dim;   // 行内代码文字用 `dim` 淡色（不抢正文白；底色 code_bg 已压得很暗）
        let plain = matches!(p.code_bg, Color::Reset);
        let style = if plain { self.style().fg(fg) } else { self.style().fg(fg).bg(p.code_bg) };
        // 有色底时左右各留一格同样底色的空（背景不贴着字）；无色（Reset）时不加。整块不拆：折行时放得下就整块移行。
        let content = if plain { raw.to_string() } else { format!(" {raw} ") };
        self.push_spans(vec![LinkSpan::styled(content, style).keep()]);
    }

    fn run(&mut self, text: &str) {
        let events = TextMergeStream::new(Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS));
        for event in events {
            if let Some(buf) = self.pending_h1.as_mut() {
                let style = Style::default().fg(self.ui.palette.accent).add_modifier(Modifier::BOLD);
                match event {
                    Event::Start(Tag::Link { dest_url, .. }) => self.url = web_url(dest_url.as_ref()).map(Arc::from),
                    Event::End(TagEnd::Link) => self.url = None,
                    Event::Text(t) | Event::Code(t) => {
                        if let Some(url) = self.url.clone() {
                            let st = style.fg(self.ui.palette.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                            buf.push(LinkSpan::styled(t.into_string(), st).web(Some(url)));
                        } else {
                            buf.push(LinkSpan::styled(t.into_string(), style));
                        }
                    }
                    Event::SoftBreak | Event::HardBreak => buf.push(LinkSpan::raw(" ")),
                    Event::End(TagEnd::Heading(_)) => {
                        let spans = self.pending_h1.take().unwrap_or_default();
                        let text = line_plain(&spans);
                        let title = text.trim();
                        self.after_h = false;
                        if !title.is_empty() && !self.skip_h1.is_some_and(|n| heading_matches_name(title, n)) {
                            self.seen_body = true;
                            self.toc.push(TocEntry { level: 1, title: title.to_owned(), line: self.out.len() });
                            self.out.extend(wrap_link_lines(spans, self.width, 0));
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
                    if self.choice_parts.is_some() { self.push_choice_text(t.as_ref()); continue; }
                    if self.md_dest.is_some() { continue; }
                    if !t.trim().is_empty() { self.seen_body = true; }
                    let style = self.style();
                    let display = if self.reader && self.active_h.is_none() && self.url.is_some()
                        && (t.starts_with("http://") || t.starts_with("https://"))
                    { short_url_label(t.as_ref()) } else { Cow::Borrowed(t.as_ref()) };
                    if self.item_kw {
                        self.item_kw = false;
                        if self.active_h.is_none() && !self.in_code && !self.in_link {
                            if let Some((kw, rest)) = split_item_keyword(&display) {
                                self.append_text(kw, style.add_modifier(Modifier::BOLD));
                                if !rest.is_empty() { self.append_text(rest, style); }
                                continue;
                            }
                        }
                    }
                    self.append_text(&display, style);
                }
                Event::Code(c) => {
                    if self.choice_parts.is_some() { self.push_choice_text(c.as_ref()); continue; }
                    self.seen_body = true; self.item_kw = false; self.append_code(c.as_ref());
                }
                Event::SoftBreak | Event::HardBreak => {
                    if self.choice_parts.is_some() { self.push_choice_text(" "); continue; }
                    if let Some(t) = self.table.as_mut() { t.current_cell.push(LinkSpan::raw("\n")); }
                    else { self.start_line(if self.in_code && matches!(event, Event::SoftBreak) { 0 } else { self.hang() }, false); }
                }
                Event::Rule if self.table.is_none() => {
                    self.seen_body = true;
                    self.start_line(0, true);
                    if let Some(l) = self.lines.last_mut() { l.spans.push(LinkSpan::styled("─".repeat(12), Style::default().fg(self.ui.palette.dim))); }
                    self.start_line(0, false);
                }
                Event::TaskListMarker(checked) => {
                    self.seen_body = true;
                    self.append_text(if checked { "[x] " } else { "[ ] " }, self.style().fg(self.ui.palette.dim));
                }
                Event::Html(raw) | Event::InlineHtml(raw) => { self.seen_body = true; self.append_text(raw.as_ref(), self.style()); }
                Event::InlineMath(m) | Event::DisplayMath(m) => self.append_text(m.as_ref(), self.style().fg(self.ui.palette.body)),
                _ => {}
            }
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        let p = self.ui.palette;
        match tag {
            Tag::Strong => {
                if self.choice_parts.is_some() { self.choice_strong += 1; }
                self.item_kw = false;
                let s = self.style().add_modifier(Modifier::BOLD);
                // 列表项里的加粗是标签，用正文色加粗；段落里的加粗才升为第一档纯白。
                self.styles.push(if s.fg == Some(p.body) && self.item_depth == 0 { s.fg(p.self_corner) } else { s });
            }
            Tag::Emphasis => {
                if self.choice_parts.is_some() { self.choice_strong += 1; }
                self.styles.push(self.style().add_modifier(Modifier::ITALIC));
            }
            Tag::Strikethrough => self.styles.push(self.style().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.item_kw = false; self.in_link = true;
                let d = dest_url.trim().trim_matches(|c| c == '<' || c == '>');
                // `[整句](rumi-choice)`：整句收集成点击后发回的回答，其中 `**关键词**` 才是可点的下划线段。
                if is_choice_dest(d) {
                    self.choice_parts = Some(Vec::new());
                    self.choice_strong = 0;
                    let st = if self.choices_live { self.style() } else { self.style().fg(p.dim) };
                    self.styles.push(st);
                    return;
                }
                self.url = web_url(d).map(Arc::from);
                if self.url.is_none() {
                    if let Some(display) = md_display(d, self.md_base()) {
                        self.md_dest = Some(display); self.seen_body = true;
                    }
                }
                // 只有真能跳的链接（网页 url 或本地 .md）才染链接色；其余本地路径按正文排，不冒充可点。
                let st = if self.url.is_some() || self.md_dest.is_some() { self.style().fg(p.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED) } else { self.style() };
                self.styles.push(st);
            }
            Tag::Heading { level, .. } => {
                if self.reader && !self.seen_body && level == HeadingLevel::H1 && self.skip_h1.is_some() {
                    self.pending_h1 = Some(Vec::new());
                    return;
                }
                self.seen_body = true; self.after_h = false; self.pending_gap = false; self.item_kw = false;
                if !self.reader {
                    self.start_line(0, true);
                    if self.lines.iter().any(|l| !l.spans.is_empty()) || !self.out.is_empty() { self.ensure_gap(); }
                    self.styles.push(self.style().fg(p.self_corner).add_modifier(Modifier::BOLD));
                    return;
                }
                self.flush();
                let lvl = match level { HeadingLevel::H1 => 1, HeadingLevel::H2 => 2, HeadingLevel::H3 => 3, HeadingLevel::H4 => 4, HeadingLevel::H5 => 5, HeadingLevel::H6 => 6 };
                let had = !self.out.is_empty() && !self.out.last().is_some_and(|l| l.line.spans.is_empty());
                if had { self.out.push(RenderLine::default()); }
                if lvl == 2 && had { self.out.push(RenderLine::default()); }
                self.active_h = Some(lvl);
                if let Some(line) = self.lines.last_mut() {
                    line.heading_level = Some(lvl);
                    match lvl {
                        2 => {
                            self.h2_count += 1;
                            let st = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
                            line.spans.push(LinkSpan::styled("▍", st));
                            line.spans.push(LinkSpan::styled(format!("{:02} ", self.h2_count), st));
                            self.at_start = false;
                        }
                        3 => { line.spans.push(LinkSpan::styled("▸ ", Style::default().fg(p.dim))); self.at_start = false; }
                        _ => {}
                    }
                }
                let fg = p.self_corner;
                self.styles.push(Style::default().fg(fg).add_modifier(Modifier::BOLD));
            }
            Tag::Paragraph => {
                self.after_h = false;
                if self.pending_gap && !self.lists.is_empty() { self.ensure_gap(); }
                self.pending_gap = false;
            }
            Tag::BlockQuote(_) => { self.flush_gap(); self.start_line(self.hang(), true); self.quote_depth += 1; self.styles.push(self.style().fg(p.dim)); }
            Tag::List(start) => {
                self.seen_body = true;
                if self.lists.is_empty() {
                    self.start_line(0, true);
                    if !self.after_h && (self.lines.iter().any(|l| !l.spans.is_empty()) || !self.out.is_empty()) { self.ensure_gap(); }
                }
                self.after_h = false; self.pending_gap = false; self.list_loose.push(false);
                self.lists.push(ListState { ordered: start.is_some(), next: start.unwrap_or(1), item_hang: 0 });
                self.start_line(self.hang(), true);
            }
            Tag::Item => {
                self.seen_body = true; self.after_h = false; self.start_line(0, true);
                if self.list_loose.last().copied().unwrap_or(false) { self.ensure_gap(); }
                self.pending_gap = false; self.item_depth += 1; self.item_loose.push(false);
                self.write_prefix(true); self.at_start = false; self.item_kw = true;
            }
            Tag::CodeBlock(_) => {
                self.flush_gap();
                if self.table.is_none() { self.start_line(0, true); }
                self.in_code = true; self.styles.push(self.style().fg(p.body));
            }
            Tag::Table(alignments) => { self.flush_gap(); self.flush(); self.table = Some(TableBuild::new(alignments)); }
            Tag::TableHead => if let Some(t) = self.table.as_mut() { t.in_head = true; },
            Tag::TableRow => if let Some(t) = self.table.as_mut() { t.current_row.clear(); },
            Tag::TableCell => if let Some(t) = self.table.as_mut() { t.current_cell.clear(); },
            _ => {}
        }
    }

    fn on_end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link | TagEnd::CodeBlock => {
                if matches!(tag, TagEnd::Strong | TagEnd::Emphasis) && self.choice_parts.is_some() {
                    self.choice_strong = self.choice_strong.saturating_sub(1);
                }
                if matches!(tag, TagEnd::Link) {
                    self.finish_choice();
                    if let Some(dest) = self.md_dest.take() {
                        let st = Style::default().fg(self.ui.palette.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
                        // 目标跟文本一起走（同网页链接）：折行后每段都能点回完整路径。
                        let url: Arc<str> = Arc::from(dest.as_str());
                        self.push_spans(vec![LinkSpan::styled(dest, st).web(Some(url))]);
                    }
                    self.in_link = false; self.url = None;
                }
                if self.styles.len() > 1 { self.styles.pop(); }
                if matches!(tag, TagEnd::CodeBlock) {
                    self.in_code = false;
                    if self.table.is_none() { self.start_line(0, false); if self.lists.is_empty() { self.ensure_gap(); } }
                }
            }
            TagEnd::Heading(_) => {
                if self.styles.len() > 1 { self.styles.pop(); }
                self.active_h = None;
                self.flush();
                self.after_h = true;
            }
            TagEnd::Paragraph if self.table.is_none() => {
                self.start_line(self.hang(), false);
                if self.lists.is_empty() { self.ensure_gap(); }
                else { if let Some(l) = self.item_loose.last_mut() { *l = true; } self.pending_gap = true; }
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                if self.styles.len() > 1 { self.styles.pop(); }
                self.start_line(self.hang(), false);
                if self.lists.is_empty() { self.ensure_gap(); }
            }
            TagEnd::Item => {
                self.item_kw = false; self.item_depth = self.item_depth.saturating_sub(1);
                self.start_line(self.hang(), false);
                let loose = self.item_loose.pop().unwrap_or(false);
                if let Some(f) = self.list_loose.last_mut() { *f |= loose; }
                self.pending_gap = false;
            }
            TagEnd::List(_) => {
                self.lists.pop(); self.list_loose.pop();
                self.start_line(self.hang(), false);
                if self.lists.is_empty() { self.ensure_gap(); }
            }
            TagEnd::TableCell => if let Some(t) = self.table.as_mut() { t.current_row.push(std::mem::take(&mut t.current_cell)); },
            TagEnd::TableRow => if let Some(t) = self.table.as_mut() { t.push_row(); },
            TagEnd::TableHead => if let Some(t) = self.table.as_mut() { if !t.current_row.is_empty() { t.push_row(); } t.in_head = false; },
            TagEnd::Table => if let Some(mut built) = self.table.take() {
                built.push_row();
                if !self.after_h && !self.out.is_empty() && !self.out.last().is_some_and(|l| l.line.spans.is_empty()) { self.out.push(RenderLine::default()); }
                self.out.extend(if self.reader { render_table_adaptive(self.ui, built, self.width) } else { render_table_boxed(self.ui, built, self.width, false) });
                if !self.out.last().is_some_and(|l| l.line.spans.is_empty()) { self.out.push(RenderLine::default()); }
                self.after_h = false;
            },
            _ => {}
        }
    }
}

fn split_item_keyword(text: &str) -> Option<(&str, &str)> {
    let mut w = 0usize;
    for (i, ch) in text.char_indices() {
        if ch == '\n' { return None; }
        if matches!(ch, '：' | ':') {
            let rest = &text[i + ch.len_utf8()..];
            return (w >= 2 && w <= 24 && !rest.starts_with("//")).then(|| (&text[..i + ch.len_utf8()], rest));
        }
        w += UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if w > 24 { return None; }
    }
    None
}

/// 正文里的颜色字面量：`#RGB`／`#RRGGBB`（大小写皆可）与 `rgb(...)`／`rgba(...)`。
/// 只在词边界上认（前一字符不是字母数字或 `#`／`&`，后一字符不是字母数字或 `#`），
/// 免得把 `C#123456`、`#7EC4E8F` 当成颜色。`at` 必须落在字符边界上。
fn color_lit_at(text: &str, at: usize) -> Option<(usize, (u8, u8, u8))> {
    let start = text[at..].chars().next()?;
    if start != '#' && !text[at..].starts_with("rgb") && !text[at..].starts_with("RGB") { return None; }
    if text[..at].chars().next_back().is_some_and(|p| p.is_alphanumeric() || matches!(p, '#' | '&' | '_')) { return None; }
    if start == '#' {
        let hex = &text[at + 1..];
        let n = hex.bytes().take_while(|b| (*b as char).is_ascii_hexdigit()).count();
        if n != 3 && n != 6 { return None; }
        if matches!(text[at + 1 + n..].chars().next(), Some(c) if c.is_alphanumeric() || c == '#' || c == '_') { return None; }
        let byte = |i: usize, w: usize| u8::from_str_radix(&hex[i..i + w], 16).unwrap_or(0);
        let c = if n == 3 {
            (byte(0, 1) * 17, byte(1, 1) * 17, byte(2, 1) * 17)
        } else {
            (byte(0, 2), byte(2, 2), byte(4, 2))
        };
        return Some((at + 1 + n, c));
    }
    let tail = &text[at..];
    let open = if tail.len() >= 5 && tail[..5].eq_ignore_ascii_case("rgba(") { 5 }
        else if tail.len() >= 4 && tail[..4].eq_ignore_ascii_case("rgb(") { 4 }
        else { return None };
    let close = tail.find(')')?;
    if close < open || close > 40 { return None; }          // 括得忒远（≥ 40 字节）就不当颜色
    let inner = &tail[open..close];
    if inner.contains('\n') { return None; }
    let mut it = inner.split(',');
    let mut vals = [0u8; 3];
    for v in vals.iter_mut() { *v = it.next()?.trim().parse::<u8>().ok()?; }
    if it.next().is_some_and(|a| a.trim().parse::<f32>().is_err()) { return None; }   // alpha 只认不校验
    if it.next().is_some() { return None; }
    Some((at + close + 1, (vals[0], vals[1], vals[2])))
}

/// 模板记号 `{{词}}` 的状态徽章定宽（列）：三个汉字正好 8 列，两字词两边各补空格。
const BADGE_WIDTH: usize = 8;

/// 一段行内 md 渲成 spans（给通知／面板用）：`**粗**`（白粗）、`{{词}}`（状态徽章）、`%%文字%%`（压灰）、
/// `` `code` ``、链接等都可用；模板里怎么排、什么顺序，由写文本的一方定。
pub(super) fn inline(ui: &UiState, text: &str, base: Style) -> Vec<LinkSpan> {
    paint_inline(ui, text, &ui.cwd, base, true, None)
}

/// 状态徽章：`{{已卡住}}` → 固定 8 列的色块（底＝同色系明度 20% 的暗底，字＝同色系原色，加粗）；
/// 认不出的词不当徽章（调用方按普通文字排）。
fn badge(word: &str, ui: &UiState, base: Style) -> Option<LinkSpan> {
    let tone = ui.palette.status_tone(word)?;
    let gap = BADGE_WIDTH.saturating_sub(word.width());
    let txt = format!("{}{}{}", " ".repeat(gap / 2), word, " ".repeat(gap - gap / 2));
    let st = base.fg(ui.palette.literal(tone)).bg(ui.palette.literal(crate::theme::shade20(tone)))
        .add_modifier(Modifier::BOLD);
    Some(LinkSpan::styled(txt, st))
}

fn paint_inline(ui: &UiState, text: &str, md_base: &Path, base: Style, autolink: bool, dict: Option<&dicts::Table>) -> Vec<LinkSpan> {
    let dict = dict.filter(|t| !t.is_empty());
    let may_md = autolink && (text.contains(".md") || text.contains(".MD"));
    let may_col = text.contains('#') || text.contains("rgb(") || text.contains("rgba(")
        || text.contains("RGB(") || text.contains("RGBA(");
    let may_tpl = text.contains("{{") || text.contains("%%") || text.contains("**");
    if dict.is_none() && !text.contains('【') && !may_md && !may_col && !may_tpl
        && (!autolink || (!text.contains('-') && !text.contains("://"))) {
        return vec![LinkSpan::styled(text.to_string(), base)];
    }
    let (mut spans, mut i, mut plain) = (Vec::new(), 0, 0);
    let term_st = base.add_modifier(Modifier::UNDERLINED);
    let url_st = base.fg(ui.palette.mention).add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch == '{' && text[i..].starts_with("{{") && let Some(rel) = text[i + 2..].find("}}") {
            let word = &text[i + 2..i + 2 + rel];
            if !word.is_empty() && !word.contains(['{', '}', '\n']) && let Some(sp) = badge(word, ui, base) {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                spans.push(sp);
                i += 2 + rel + 2; plain = i; continue;
            }
        }
        if ch == '%' && text[i..].starts_with("%%") && let Some(rel) = text[i + 2..].find("%%") {
            let body = &text[i + 2..i + 2 + rel];
            if !body.is_empty() && !body.contains('\n') {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                spans.push(LinkSpan::styled(body.to_string(), base.fg(ui.palette.dim)));
                i += 2 + rel + 2; plain = i; continue;
            }
        }
        if ch == '*' && text[i..].starts_with("**") && let Some(rel) = text[i + 2..].find("**") {
            let body = &text[i + 2..i + 2 + rel];
            if !body.is_empty() && !body.contains('\n') {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                let st = base.add_modifier(Modifier::BOLD);
                let st = if st.fg == Some(ui.palette.body) { st.fg(ui.palette.self_corner) } else { st };
                spans.push(LinkSpan::styled(body.to_string(), st));
                i += 2 + rel + 2; plain = i; continue;
            }
        }
        if (ch == '#' || ch == 'r' || ch == 'R') && let Some((end, c)) = color_lit_at(text, i) {
            if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
            let lit = ui.palette.literal(c);
            if matches!(lit, Color::Reset) {          // 无色模式：不换，保住原文
                spans.push(LinkSpan::styled(text[i..end].to_string(), base));
            } else {
                // 色块（前景＝那个颜色）＋ dim 原文尾巴：既不丢值也看得见颜色
                spans.push(LinkSpan::styled("██".to_string(), base.fg(lit)));
                spans.push(LinkSpan::styled(format!(" {}", &text[i..end]), base.fg(ui.palette.dim)));
            }
            i = end; plain = end; continue;
        }
        if ch == '【' {
            let body = i + '【'.len_utf8();
            if let Some(close) = text[body..].find('】') {
                let name = &text[body..body + close];
                if !name.is_empty() && !name.contains(['【', '】', '\n']) {
                    if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                    let mut sp = LinkSpan::styled(name.to_string(), term_st);
                    if let Some(path) = dict.and_then(|d| d.lookup(name)) { sp = sp.web(Some(path)); }
                    spans.push(sp);
                    i = body + close + '】'.len_utf8(); plain = i; continue;
                }
            }
        }
        if autolink {
            if let Some(end) = bare_link_at(text, i) {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                let raw = &text[i..end];
                spans.push(LinkSpan::styled(short_url_label(raw).into_owned(), url_st).web(Some(Arc::from(raw))));
                i = end; plain = end; continue;
            }
            // 裸写的 .md 路径也带上目标：折行后每段照样能点回完整路径；
            // 但文件不存在（死路径）就不算链接——不记目标，点击无反应。
            if let Some(end) = bare_md_at(text, i) {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                let raw = &text[i..end];
                let target = resolve_md_target(raw, md_base).map(|_| Arc::from(raw));
                spans.push(LinkSpan::styled(raw.to_string(), base).web(target));
                i = end; plain = end; continue;
            }
            // 术语词条：只加下划线不改前景色（仍是正文色），目标是词条文件、点开走右侧面板。
            if let Some((end, path)) = dict.and_then(|d| d.match_at(text, i)) {
                if plain < i { spans.push(LinkSpan::styled(text[plain..i].to_string(), base)); }
                spans.push(LinkSpan::styled(text[i..end].to_string(), base.add_modifier(Modifier::UNDERLINED)).web(Some(path)));
                i = end; plain = i; continue;
            }
        }
        i += ch.len_utf8();
    }
    if plain < text.len() { spans.push(LinkSpan::styled(text[plain..].to_string(), base)); }
    if spans.is_empty() { spans.push(LinkSpan::styled(String::new(), base)); }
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

fn render_table_adaptive(ui: &UiState, table: TableBuild, width: usize) -> Vec<RenderLine> {
    let (cols, desired, widths) = table_widths(&table, width);
    if cols == 0 || table.rows.is_empty() { return Vec::new(); }
    if !(cols >= 2 && (width < cols * 10 || desired.iter().zip(&widths).any(|(&d, &w)| d >= MIN_READABLE_COL && w < MIN_READABLE_COL))) {
        return render_table_boxed(ui, table, width, true);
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
        head.spans.push(LinkSpan::styled("▪ ", Style::default().fg(p.accent)));
        if let Some(first) = row.cells.first() {
            for s in first {
                let st = if s.style.fg == Some(p.body) || s.style.fg.is_none() { s.style.patch(title_st) } else { s.style.add_modifier(Modifier::BOLD) };
                head.spans.push(LinkSpan::styled(s.content.to_string(), st).web(s.url.clone()));
            }
        }
        out.extend(wrap_link_lines(head.spans, width.max(1), 2));
        for col in 1..cols {
            let Some(cell) = row.cells.get(col).filter(|c| !line_plain(c).trim().is_empty()) else { continue };
            let mut field = MdLine::new(4);
            let name = headers.get(col).map(String::as_str).unwrap_or("");
            let label_st = Style::default().fg(p.body).add_modifier(Modifier::BOLD);
            field.spans.push(LinkSpan::styled(if name.is_empty() { "  ".into() } else { format!("  {name}：") }, label_st));
            field.spans.extend(cell.iter().cloned());
            out.extend(wrap_link_lines(field.spans, width.max(1), 4));
        }
        if ri + 1 < data.len() { out.push(RenderLine::default()); }
    }
    out
}

fn render_table_boxed(ui: &UiState, table: TableBuild, width: usize, row_div: bool) -> Vec<RenderLine> {
    let (cols, _, widths) = table_widths(&table, width);
    if cols == 0 { return Vec::new(); }
    let (border, row_sep) = (Style::default().fg(ui.palette.dim), Style::default().fg(ui.palette.dim).add_modifier(Modifier::DIM));
    let mut wrapped = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let (mut cells, mut h) = (Vec::with_capacity(cols), 1usize);
        for col in 0..cols {
            let mut spans = row.cells.get(col).cloned().unwrap_or_default();
            if row.is_header { for s in &mut spans { s.style = s.style.fg(ui.palette.body).add_modifier(Modifier::BOLD); } }
            let w = wrap_link_spans(spans, widths[col].max(1), 0);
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
            let mut spans = vec![LinkSpan::styled("│", border)];
            for col in 0..cols {
                spans.push(LinkSpan::styled(" ", border));
                let content = cells[col].get(ln).cloned().unwrap_or_default();
                let pad = widths[col].saturating_sub(span_width(&content));
                let (lp, rp) = match table.alignments.get(col).copied().unwrap_or(Alignment::None) {
                    Alignment::Right => (pad, 0), Alignment::Center => (pad / 2, pad - pad / 2), _ => (0, pad),
                };
                if lp > 0 { spans.push(LinkSpan::raw(" ".repeat(lp))); }
                spans.extend(content);
                if rp > 0 { spans.push(LinkSpan::raw(" ".repeat(rp))); }
                spans.push(LinkSpan::styled(" │", border));
            }
            out.push(RenderLine::linked(spans));
        }
        if is_header { out.push(border_line(&widths, '├', '┼', '┤', border)); }
        else if multiline && idx + 1 < total { out.push(border_line(&widths, '├', '┼', '┤', row_sep)); }
        if idx + 1 == total { out.push(border_line(&widths, '└', '┴', '┘', border)); }
    }
    out
}

fn border_line(widths: &[usize], left: char, mid: char, right: char, style: Style) -> RenderLine {
    let mut text = String::from(left);
    for (i, w) in widths.iter().enumerate() {
        for _ in 0..(w + 2) { text.push('─'); }
        text.push(if i + 1 == widths.len() { right } else { mid });
    }
    Line::styled(text, style).into()
}

/// 裸路径 token 的分隔符；`view.rs` 的命中扫描用同一套，别各写一份。
pub(super) const MD_TOKEN_SEP: &str = " \t()[]{}<>`\"'、，。；：！？,;:（）「」『』《》【】|";

/// 文本里的一句话里能不能当可点文档：只认本地 `.md`（`len>3`、无 `//`）。
pub(super) fn md_target(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
    let base = base_path(s);
    (base.len() > 3 && !base.contains("//") && base.to_ascii_lowercase().ends_with(".md")).then(|| base.to_string())
}

/// 裸写的 `.md` 路径 token（起点必须在分隔符后）：返回结束字节。
fn bare_md_at(text: &str, at: usize) -> Option<usize> {
    if at > 0 && !text[..at].chars().next_back().is_some_and(|c| c.is_whitespace() || MD_TOKEN_SEP.contains(c)) { return None; }
    let mut end = at;
    for ch in text[at..].chars() {
        if ch.is_whitespace() || MD_TOKEN_SEP.contains(ch) { break; }
        end += ch.len_utf8();
    }
    if end <= at { return None; }
    let tok = &text[at..end];
    ((tok.ends_with(".md") || tok.ends_with(".MD")) && md_target(tok).is_some()).then_some(end)
}

fn bare_link_at(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    if !(rest.starts_with("http://") || rest.starts_with("https://")) || text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()) { return None; }
    let mut end = rest.find(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '`' | '，' | '。' | '、' | '）')).unwrap_or(rest.len());
    while let Some(ch) = rest[..end].chars().next_back().filter(|&c| ".,;:!?)]}".contains(c)) { end -= ch.len_utf8(); }
    web_url(&rest[..end]).map(|_| at + end)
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

fn heading_matches_name(heading: &str, name: &str) -> bool {
    let (h, n) = (heading.trim(), name.trim().strip_suffix(".md").unwrap_or(name.trim()));
    !h.is_empty() && !n.is_empty() && (h == n || n.ends_with(&format!("-{h}")))
}

/// 去掉 `#锚点`、`:行号` 与引号/尾部标点，返回路径本体。
pub(super) fn base_path(raw: &str) -> &str {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'' || c == '`');
    let s = s.split(['#', '?']).next().unwrap_or(s);
    s.trim_end_matches(|c: char| c.is_ascii_digit()).trim_end_matches(':').trim_end_matches('.').trim()
}

fn home_dir() -> Option<PathBuf> { std::env::var_os("HOME").map(PathBuf::from) }

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 把 `~/…`、绝对路径或相对 `base_dir` 的本地文档路径解成真实文件（`.md` 笔记／`.txt` 快照，如 dws 通知详情）。
pub(super) fn resolve_doc_target(text: &str, base_dir: &Path) -> Option<PathBuf> {
    let base = base_path(text);
    let lower = base.to_ascii_lowercase();
    if base.is_empty() || base.contains("//") || !(lower.ends_with(".md") || lower.ends_with(".txt")) { return None; }
    let path = if let Some(rest) = base.strip_prefix("~/") {
        lexical_clean(&home_dir()?.join(rest))
    } else if Path::new(base).is_absolute() {
        lexical_clean(Path::new(base))
    } else {
        lexical_clean(&base_dir.join(base))
    };
    path.is_file().then_some(path)
}

/// 把 `~/…`、绝对路径或相对 `base_dir` 的标准 `.md` 路径解成真实文件（对话里的 md 链接仍只认 .md）。
pub(super) fn resolve_md_target(text: &str, base_dir: &Path) -> Option<PathBuf> {
    if !base_path(text).to_ascii_lowercase().ends_with(".md") { return None; }
    resolve_doc_target(text, base_dir)
}

/// 渲染时把本地 `.md` 链接写成标准路径：仓库内相对 cwd、家目录用 `~/`、其余绝对路径。
/// 解析不到真实文件（死路径）返回 None——不染链接色，也不可点。
fn md_display(dest: &str, cwd: &Path) -> Option<String> {
    let base = base_path(dest);
    if base.len() <= 3 || base.contains("//") || !base.to_ascii_lowercase().ends_with(".md") { return None; }
    let abs = resolve_md_target(base, cwd)?;
    if let Ok(rel) = abs.strip_prefix(cwd) { return Some(rel.display().to_string()); }
    let home_hit = home_dir().and_then(|h| abs.strip_prefix(&h).ok().map(|rel| format!("~/{}", rel.display())));
    Some(home_hit.unwrap_or_else(|| abs.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ui() -> UiState { UiState::new(crate::theme::load(), "tester".into(), ".".into()) }
    fn truecolor_ui() -> UiState { UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::TrueColor), "tester".into(), ".".into()) }

    #[test]
    fn choice_options_stay_tight_even_inside_a_loose_list() {
        // md 把「正文要点列表＋空行＋选项列表」当成一个松列表，会在每项之间插空行；
        // 选项是交互控件，不跟着松（正文那些 `•` 仍按 md 松排，不改 md 语义）。
        let ui = truecolor_ui();
        let md = "先看：\n\n- 甲\n- 乙\n\n- [就是甲](rumi-choice)\n- [就是乙](rumi-choice)\n- [就是丙](rumi-choice)\n";
        let lines: Vec<String> = render(&ui, md, 88, true, None, Some(0))
            .iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        let a = lines.iter().position(|l| l.starts_with("A. ")).unwrap_or_else(|| panic!("没有 A. 选项：{lines:?}"));
        assert!(lines[a + 1].starts_with("B. "), "选项之间不该有空白行：{lines:?}");
        assert!(lines[a + 2].starts_with("C. "), "选项之间不该有空白行：{lines:?}");
        assert!(lines[a - 1].is_empty() && lines[a - 2].is_empty(), "第一个选项上方仍留 CHOICE_TOP_GAP 两行：{lines:?}");
    }
    fn join(lines: &[RenderLine]) -> String {
        lines.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn resolves_relative_paths_and_note_names() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rumi-md-{n}"));
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "x").unwrap();
        assert_eq!(resolve_md_target("docs/a.md", &root), Some(root.join("docs/a.md")));
        assert_eq!(resolve_md_target("./docs/a.md#sec", &root), Some(root.join("docs/a.md")));
        assert_eq!(md_display("docs/a.md", &root).as_deref(), Some("docs/a.md"));
        assert_eq!(md_display("no-such.md", &root), None, "死路径不当链接");
        assert_eq!(md_display("https://x/y.md", &root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn doc_targets_accept_md_and_txt_for_notice_details() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rumi-doc-{n}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("latest.txt"), "# 收信摘要").unwrap();
        std::fs::write(root.join("a.md"), "x").unwrap();
        assert_eq!(resolve_doc_target("latest.txt", &root), Some(root.join("latest.txt")), "dws 通知详情是 .txt 快照");
        assert_eq!(resolve_doc_target("./a.md#sec", &root), Some(root.join("a.md")));
        assert_eq!(resolve_md_target("latest.txt", &root), None, "对话里的 md 链接仍只认 .md");
        assert_eq!(resolve_doc_target("nope.txt", &root), None, "死路径不开");
        assert_eq!(resolve_doc_target("a.log", &root), None, "其他后缀不开");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn doc_relative_md_links_use_the_doc_dir_and_dead_ones_stay_plain() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rumi-md-doc-{n}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("sibling.md"), "x").unwrap();
        let ui = truecolor_ui();
        let doc = render_doc(&ui, "doc", "[兄弟](sibling.md) [死链](ghost.md)", 80, Some(&root));
        let flat: Vec<_> = doc.lines.iter().flat_map(|l| &l.line.spans).cloned().collect();
        let sib = flat.iter().find(|s| s.content.contains("sibling.md")).unwrap();
        assert!(sib.style.add_modifier.contains(Modifier::UNDERLINED), "文档目录下存在的兄弟笔记按链接渲染");
        let dead = flat.iter().find(|s| s.content.contains("死链")).unwrap();
        assert_eq!(dead.style.fg, Some(ui.palette.body), "死链按正文排，不染链接色");
        assert!(!dead.style.add_modifier.contains(Modifier::UNDERLINED));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn frontmatter_h1_dedup_and_toc() {
        let (fm, body) = strip_frontmatter("---\ndate: 2026-12-18\nsummary: \"五件事总览\"\n---\n\n# 口味\n\n## 职责\n见 [规则](docs/rule.md)");
        assert_eq!(fm.summary_text().as_deref(), Some("2026-12-18 · 五件事总览"));
        assert!(body.starts_with("# 口味"));
        let doc = render_doc(&ui(), "guide-口味", "---\ndate: 2026-12-18\n---\n# 口味\n\n## 职责\n内容一\n\n### 细节\n内容二\n\n## 回话\n内容三", 80, None);
        assert!(!join(&doc.lines).lines().any(|l| l.trim() == "口味"));
        assert_eq!(doc.toc.iter().map(|t| (t.level, t.title.as_str())).collect::<Vec<_>>(), vec![(2, "01 职责"), (3, "细节"), (2, "02 回话")]);
        assert_eq!(count_toc_headings(body, Some("guide-口味")), 1);
    }

    #[test]
    fn full_web_targets_survive_short_labels_and_table_cells() {
        let ui = ui();
        let a = "https://aide.example.test/?tenantCode=abc&sessionId=SES_42#detail";
        let b = "https://aide.example.test/?tenantCode=abc&sessionId=SES_99";
        let text = format!("[相同]({a}) [相同]({b}) {a}\n\n| 项目 | 链接 |\n|---|---|\n| A | [`打开会话`]({b}) |");
        let lines = render(&ui, &text, 70, true, None, None);
        let urls: Vec<_> = lines.iter().flat_map(|line| line.web.iter().map(|(_, _, url)| url.as_ref())).collect();
        assert_eq!(&urls[..3], &[a, b, a]);
        assert!(urls[3..].contains(&b));
        assert!(!join(&lines).contains("sessionId="));
        let doc = render_doc(&ui, "笔记", &text, 20, None);
        assert!(doc.lines.iter().any(|line| line.web.iter().any(|(_, _, url)| url.as_ref() == b)));
        assert_eq!(render(&ui, &format!("- {a}"), 60, true, None, None).iter().flat_map(|l| &l.web).next().unwrap().2.as_ref(), a);
        assert!(render(&ui, "[禁止](file:///tmp/other) [禁止](javascript:alert%281%29)", 60, true, None, None).iter().all(|l| l.web.is_empty()));
    }

    #[test]
    fn inline_code_stays_whole_and_pads_its_background() {
        let ui = truecolor_ui();
        let md = "前缀文字前缀文字前缀文字前缀文字 `#[tokio::test]` 后缀说明";
        let lines = render(&ui, md, 40, true, None, None);
        let rows: Vec<String> = lines.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert!(rows.iter().any(|r| r.contains("#[tokio::test]")), "代码块被拦腰断了：{rows:?}");
        let code = lines.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("#[tokio::test]")).unwrap();
        assert_eq!(code.content, " #[tokio::test] ", "有色底时左右各留一格空白，背景不贴字");
        assert_eq!(code.style.bg, Some(ui.palette.code_bg), "留白也带代码底色");
    }

    #[test]
    fn list_item_labels_auto_bold_in_chat() {
        let ui = truecolor_ui();
        let p = ui.palette;
        let lines = render(&ui, "- 角色：负责调度\n- 说明文字没有标签\n\n段落里的 角色：不该自动加粗", 60, true, None, None);
        let spans: Vec<_> = lines.iter().flat_map(|l| &l.line.spans).collect();
        let kw = spans.iter().find(|s| s.content == "角色：").unwrap();
        assert_eq!(kw.style.fg, Some(p.body), "对话里列表项标签也是正文色");
        assert!(kw.style.add_modifier.contains(Modifier::BOLD), "且要加粗");
        assert!(!spans.iter().find(|s| s.content.contains("负责调度")).unwrap().style.add_modifier.contains(Modifier::BOLD));
        assert!(!spans.iter().find(|s| s.content.contains("段落里的")).unwrap().style.add_modifier.contains(Modifier::BOLD), "段落里的不自动加粗");
    }

    #[test]
    fn only_resolvable_links_take_the_link_color() {
        let ui = truecolor_ui();
        let p = ui.palette;
        let lines = render(&ui, "[view.rs:95](/tmp/x.rs#L95) [文档](docs/ARCHITECTURE.md) [网页](https://a.test)", 80, true, None, None);
        let span = |needle: &str| lines.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains(needle)).unwrap_or_else(|| panic!("缺 {needle}"));
        let dead = span("view.rs:95");
        assert_eq!(dead.style.fg, Some(p.body), "本地 .rs 路径点不开，不该染链接蓝");
        assert!(!dead.style.add_modifier.contains(Modifier::UNDERLINED), "也不该带下划线");
        assert!(span("docs/ARCHITECTURE.md").style.add_modifier.contains(Modifier::UNDERLINED), "存在的本地 .md 仍可点");
        assert_eq!(span("网页").style.fg, Some(p.mention), "网页链接保持蓝");
    }

    #[test]
    fn luminance_tiers_rank_bold_white_over_body_over_aside() {
        let ui = truecolor_ui();
        let p = ui.palette;
        let lines = render(&ui, "> 引用说明\n\n- 列表项 **重点** 正文 `markdown.rs`\n\n见 [路径](docs/ARCHITECTURE.md)", 80, true, None, None);
        let span = |needle: &str| lines.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains(needle)).unwrap_or_else(|| panic!("缺 {needle}"));
        assert_eq!(span("引用说明").style.fg, Some(p.dim), "引用块正文落最暗一档");
        assert_eq!(span("• ").style.fg, Some(p.dim), "列表标记落最暗一档");
        assert_eq!(span("重点").style.fg, Some(p.body), "列表项里的加粗是标签，用正文色");
        assert!(span("重点").style.add_modifier.contains(Modifier::BOLD), "但仍要加粗");
        assert_eq!(span("正文").style.fg, Some(p.body), "正文不变");
        assert_eq!(span("docs/ARCHITECTURE.md").style.fg, Some(p.mention), "本地 md 路径和网页链接一样是链接蓝");
        assert_eq!(span("markdown.rs").style.fg, Some(p.dim), "行内代码文字用 dim 淡色（不抢正文白），靠 code_bg 暗底区分");
        let inline = span("markdown.rs");
        assert_eq!(inline.content, " markdown.rs ", "行内代码左右各留一格背景色作间距");
        assert_eq!(inline.style.bg, Some(p.code_bg), "留白也带代码底色，背景不贴着字");
        let h = render(&ui, "## 标题\n结论 **白粗** 正文\n\n- 标签 **项名**：说明", 40, true, None, None);
        let h1 = h.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("标题")).unwrap();
        assert_eq!(h1.style.fg, Some(p.self_corner), "聊天里的标题与加粗同为白");
        let para_bold = h.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("白粗")).unwrap();
        assert_eq!(para_bold.style.fg, Some(p.self_corner), "段落里的加粗才是第一档纯白");
        let li_bold = h.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("项名")).unwrap();
        assert_eq!(li_bold.style.fg, Some(p.body), "列表项的标签用正文色（不抢纯白）");
        let table = render(&ui, "| 项 | 值 |\n|---|---|\n| 行数 | 3,980 |", 40, true, None, None);
        let head = table.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("项")).unwrap();
        assert_eq!(head.style.fg, Some(p.body), "表头（列头）用正文色加粗");
        assert!(head.style.add_modifier.contains(Modifier::BOLD));
        let cell = table.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("3,980")).unwrap();
        assert_eq!(cell.style.fg, Some(p.body), "表格数据落第二档");
        let doc = render_doc(&ui, "笔记", "- 角色：负责调度\n- 职责：写代码", 60, None);
        let kw = doc.lines.iter().flat_map(|l| &l.line.spans).find(|s| s.content.contains("角色")).unwrap();
        assert_eq!(kw.style.fg, Some(p.body), "笔记里列表项的关键词也是正文色");
        assert!(kw.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn tables_cards_and_urls() {
        let ui = ui();
        let md = "| 会话 | 状态 | 最后修改 | 累计场景 | 下一步 | 卡片 |\n|---|---|---|---|---|---|\n| 下单 | 进行中 | 未知 | 311 | 等待修复提交后重编验证并推进后续收口 | 2 |";
        let narrow = join(&render_doc(&ui, "表", md, 55, None).lines);
        assert!(narrow.contains("▪ 下单") && narrow.contains("状态：进行中") && !narrow.contains('┌'));
        assert!(join(&render_doc(&ui, "表", md, 112, None).lines).contains('┌'));
        let url = "https://tracker.example.test/?tenantCode=TNT221031&portfolioCode=POC250807";
        assert!(join(&render_doc(&ui, "链", &format!("会话：{url}"), 80, None).lines).contains("tracker.example.test ↗"));
    }

    #[test]
    fn dict_terms_get_underline_links_in_chat_and_docs() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("rumi-md-dict-{n}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("判据.md"), "# 判据\n\n事前定的标准。\n").unwrap();
        std::fs::write(root.join("rumi.md"), "# rumi\n\n执行助手。\n").unwrap();
        let t = super::dicts::load(&root);
        let ui = truecolor_ui();
        let base = Style::default().fg(ui.palette.body);
        let path = |name: &str| Some(root.join(name).to_string_lossy().into_owned());
        let spans = paint_inline(&ui, "先看判据，再看 rumi 与 rumi_task。", &root, base, true, Some(&t));
        let term = spans.iter().find(|s| s.content == "判据").expect("判据 要独立成 span");
        assert!(term.style.add_modifier.contains(Modifier::UNDERLINED), "加下划线");
        assert_eq!(term.style.fg, Some(ui.palette.body), "不改前景色（正文色），不染链接蓝");
        assert_eq!(term.url.as_deref().map(|u| u.to_string()), path("判据.md"), "点开指向词条文件");
        assert!(spans.iter().any(|s| s.content == "rumi" && s.url.as_deref().map(|u| u.to_string()) == path("rumi.md")));
        assert!(spans.iter().any(|s| s.content.contains("rumi_task") && s.url.is_none()), "词内不命中");
        let code = paint_inline(&ui, "判据", &root, base, false, Some(&t));
        assert!(code.iter().all(|s| s.url.is_none() && !s.style.add_modifier.contains(Modifier::UNDERLINED)), "行内代码/链接内不套");
        let bracket = paint_inline(&ui, "看【判据】", &root, base, true, Some(&t));
        let b = bracket.iter().find(|s| s.content == "判据").unwrap();
        assert_eq!(b.url.as_deref().map(|u| u.to_string()), path("判据.md"), "手写【判据】也接上词条");
        let doc = render_with(&ui, "判据 与 rumi", 40, RenderMode::Doc, None, Some(&root), Arc::new(super::dicts::load(&root)));
        let webs: Vec<_> = doc.0.iter().flat_map(|l| l.web.iter().map(|(_, _, u)| u.to_string())).collect();
        assert_eq!(webs, vec![root.join("判据.md").to_string_lossy().into_owned(), root.join("rumi.md").to_string_lossy().into_owned()], "md 详情面板也套词条链接");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn choice_keywords_are_underlined_with_body_text_and_whole_sentence_payload() {
        let ui = truecolor_ui();
        let p = ui.palette;
        let md = "要现在升级吗？\n\n- [**升级**：装好新版本并重启当前会话](rumi-choice)\n- [风险很低，可以**直接合入** main，我再推送](rumi-choice)";
        let live = render(&ui, md, 80, true, None, None);
        let spans: Vec<_> = live.iter().flat_map(|l| l.line.spans.iter()).collect();
        let key = spans.iter().find(|s| s.content == "升级").expect("句首结论词独立成 span");
        assert_eq!(key.style.fg, Some(p.self_corner), "关键词文字用纯白高亮，不用 underline_color 以免终端误判 SGR 2 Dim");
        assert!(key.style.add_modifier.contains(Modifier::BOLD), "关键词加粗高亮");
        assert!(key.style.add_modifier.contains(Modifier::UNDERLINED), "关键词带下划线");
        let rest = spans.iter().find(|s| s.content.contains("装好新版本")).expect("整句其余是暗色描述");
        assert_eq!(rest.style.fg, Some(p.dim), "描述用 dim，不抢结论词焦点");
        assert!(!rest.style.add_modifier.contains(Modifier::UNDERLINED), "描述不带下划线");
        assert!(!rest.style.add_modifier.contains(Modifier::BOLD), "描述不加粗");
        let webs: Vec<_> = live.iter().flat_map(|l| l.web.iter().map(|(_, _, u)| u.to_string())).collect();
        assert!(webs.contains(&"rumi-choice:升级：装好新版本并重启当前会话".to_string()), "{webs:?}");
        assert!(webs.iter().all(|u| u != "rumi-choice:升级"), "点关键词发回的是整句，不是关键词本身：{webs:?}");
        let texts: Vec<String> = live.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert!(texts.iter().any(|t| t.starts_with("A. 升级")), "首项带 A. 前缀且替换圆点：{texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("B. 风险很低")), "次项带 B. 前缀：{texts:?}");
        let first_idx = texts.iter().position(|t| t.starts_with("A. 升级")).unwrap();
        assert!(first_idx >= 2 && texts[first_idx - 1].is_empty() && texts[first_idx - 2].is_empty(), "首条选项上方空 2 行：{texts:?}");
        let lead = live[0].line.spans.iter().find(|s| s.content.contains("要现在升级吗")).expect("选项前有引导句");
        assert_eq!(lead.style.fg, Some(p.accent), "可点态：选项前那一句话用主题色显示");
        // 前面有正文时：引导句上方空 1 行、引导句染主题色、选项上方空 2 行。
        let with_prev = render(&ui, "先说背景。\n\n要现在升级吗？\n\n- [**升级**：装好](rumi-choice)\n- [**暂不**：保持](rumi-choice)", 80, true, None, Some(0));
        let wp_texts: Vec<String> = with_prev.iter().map(|l| l.line.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        let lead_i = wp_texts.iter().position(|t| t.contains("要现在升级吗")).unwrap();
        assert!(lead_i >= 2 && wp_texts[lead_i - 1].is_empty(), "引导句上方空 1 行：{wp_texts:?}");
        let sel_key = with_prev.iter().flat_map(|l| l.line.spans.iter()).find(|s| s.content == "升级").unwrap();
        assert_eq!(sel_key.style.bg, Some(p.accent), "默认高亮第 0 项");
        assert_eq!(sel_key.style.fg, Some(p.ink), "高亮项文字用 ink 深色");
        let unsel_key = with_prev.iter().flat_map(|l| l.line.spans.iter()).find(|s| s.content == "暂不").unwrap();
        assert_eq!(unsel_key.style.fg, Some(p.self_corner), "未高亮项结论词仍纯白高亮");
        assert_eq!(unsel_key.style.bg, None);
        // 句中关键动词：同一句里只有加粗动词带加粗、下划线和目标，前后都是暗色描述。
        let verb = spans.iter().find(|s| s.content == "直接合入").expect("句中关键动词独立成 span");
        assert_eq!(verb.style.fg, Some(p.self_corner));
        assert_eq!(verb.style.underline_color, None);
        assert!(verb.style.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
        let before = spans.iter().find(|s| s.content.contains("风险很低，可以")).expect("动词前是暗色描述");
        assert_eq!(before.style.fg, Some(p.dim));
        assert!(!before.style.add_modifier.contains(Modifier::UNDERLINED));
        let after = spans.iter().find(|s| s.content.contains("main，我再推送")).expect("动词后是暗色描述");
        assert_eq!(after.style.fg, Some(p.dim));
        assert!(!after.style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(webs.contains(&"rumi-choice:风险很低，可以直接合入 main，我再推送".to_string()), "点关键动词发回整句：{webs:?}");
        // 已选过：选中的那项结论词高亮且下划线（不带命中目标），描述 dim；未选的灰色无下划线。
        let chosen = render(&ui, md, 80, false, Some("升级：装好新版本并重启当前会话"), None);
        let cs: Vec<_> = chosen.iter().flat_map(|l| l.line.spans.iter()).collect();
        let chosen_lead = chosen[0].line.spans.iter().find(|s| s.content.contains("要现在升级吗")).expect("回复后引导句仍在");
        assert_eq!(chosen_lead.style.fg, Some(p.body), "回复后：选项前那一句话恢复正文色");
        let c_key = cs.iter().find(|s| s.content == "升级").expect("已选结论词独立成 span");
        assert_eq!(c_key.style.fg, Some(p.self_corner), "已选结论词保持纯白高亮");
        assert_eq!(c_key.style.underline_color, None);
        assert!(c_key.style.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED), "已选结论词高亮且下划线");
        assert!(!c_key.style.add_modifier.contains(Modifier::CROSSED_OUT), "不再使用删除线");
        let c_rest = cs.iter().find(|s| s.content.contains("装好新版本")).expect("已选描述仍在");
        assert_eq!(c_rest.style.fg, Some(p.dim));
        assert!(!c_rest.style.add_modifier.contains(Modifier::UNDERLINED), "已选描述不带下划线");
        let u_key = cs.iter().find(|s| s.content == "直接合入").expect("未选结论词独立成 span");
        assert_eq!(u_key.style.fg, Some(p.dim), "未选结论词压灰");
        assert!(u_key.style.add_modifier.contains(Modifier::BOLD), "未选结论词保留加粗");
        assert!(!u_key.style.add_modifier.contains(Modifier::UNDERLINED), "未选无下划线");
        assert!(chosen.iter().all(|l| l.web.is_empty()), "选过就没有命中目标");
        // 旧回复/生成中（未匹配到任何选项）：整项压灰、无下划线、不带目标。
        let dead = render(&ui, md, 80, false, None, None);
        let dead_spans: Vec<_> = dead.iter().flat_map(|l| l.line.spans.iter()).collect();
        let gone = dead_spans.iter().find(|s| s.content.contains("装好新版本")).expect("旧选项文字仍在");
        assert_eq!(gone.style.fg, Some(p.dim));
        assert!(!gone.style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!gone.style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert!(dead.iter().all(|l| l.web.is_empty()), "灰掉就没有命中目标");
        // 文档面板永远不把 rumi-choice 当可点。
        let doc = render_doc(&ui, "笔记", md, 80, None);
        assert!(doc.lines.iter().all(|l| l.web.is_empty()));
        // 旧写法（整句链接、没有加粗关键词）：仍整句可点，但样式改成正文色+加粗+主题色下划线（不再整句蓝字）。
        let legacy = render(&ui, "[先不升级](rumi-choice)", 60, true, None, None);
        let legacy_spans: Vec<_> = legacy.iter().flat_map(|l| l.line.spans.iter()).collect();
        let span = legacy_spans.iter().find(|s| s.content.contains("先不升级")).expect("旧写法仍在");
        assert_eq!(span.style.fg, Some(p.self_corner), "旧写法也不再整句蓝字");
        assert_eq!(span.style.underline_color, None);
        assert!(span.style.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
    }

    #[test]
    fn template_tokens_badge_and_dim_and_bold_work_inline() {
        let ui = truecolor_ui();
        let lines = render(&ui, "**#1  **{{已卡住}} **对齐线重构**%%，说明%%", 80, false, None, None);
        let flat: Vec<_> = lines.iter().flat_map(|l| l.line.spans.iter()).collect();
        let txt: String = flat.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(txt, "#1   已卡住  对齐线重构，说明", "模板记号只是换样式，不吞字：{txt}");
        let badge = flat.iter().find(|s| s.content.as_ref() == " 已卡住 ").expect("`{{词}}` 该成 8 列徽章");
        assert_eq!(badge.style.bg, Some(Color::Rgb(51, 25, 25)), "徽章底＝同色系明度 20%");
        assert_eq!(badge.style.fg, Some(Color::Rgb(232, 112, 112)), "徽章字＝同色系原色");
        let dim = flat.iter().find(|s| s.content.as_ref() == "，说明").expect("`%%…%%` 该压灰");
        assert_eq!(dim.style.fg, Some(ui.palette.dim));
        let bold = flat.iter().find(|s| s.content.as_ref() == "对齐线重构").expect("`**…**` 该白粗");
        assert!(bold.style.fg == Some(ui.palette.self_corner) && bold.style.add_modifier.contains(Modifier::BOLD));
        // 认不出的词不当徽章，原样留在文字里（不丢字）
        let unk = render(&ui, "{{不是状态}}", 80, false, None, None);
        let u: String = unk.iter().flat_map(|l| l.line.spans.iter().map(|s| s.content.as_ref())).collect();
        assert_eq!(u, "{{不是状态}}");
        // 行内代码里的记号不平（代码块保持原文）
        let code = render(&ui, "看 `{{已卡住}}` 原样", 80, false, None, None);
        let c: String = code.iter().flat_map(|l| l.line.spans.iter().map(|s| s.content.as_ref())).collect();
        assert!(c.contains("{{已卡住}}"), "行内代码不解释模板记号：{c}");
    }

    #[test]
    fn color_literals_show_as_swatch_with_dim_original() {
        let ui = truecolor_ui();
        let lines = render(&ui, "即 #7EC4E8；沙金 rgb(217, 180, 74) 与 #f0d，C#123456 不算", 80, false, None, None);
        let flat: Vec<_> = lines.iter().flat_map(|l| l.line.spans.iter()).collect();
        let sw: Vec<_> = flat.iter().filter(|s| s.content.as_ref() == "██").collect();
        assert_eq!(sw.len(), 3, "hex6／rgb()／hex3 三个都该换：{}", join(&lines));
        assert_eq!(sw[0].style.fg, Some(Color::Rgb(126, 196, 232)));
        assert_eq!(sw[1].style.fg, Some(Color::Rgb(217, 180, 74)));
        assert_eq!(sw[2].style.fg, Some(Color::Rgb(255, 0, 221)), "#f0d 按每位 ×17 展开");
        let tail = flat.iter().find(|s| s.content.as_ref() == " #7EC4E8").expect("原文尾巴仍在");
        assert_eq!(tail.style.fg, Some(ui.palette.dim), "尾巴是 dim 色");
        assert!(flat.iter().any(|s| s.content.as_ref() == " rgb(217, 180, 74)"), "rgb 原文也留尾巴");
        let all: String = flat.iter().map(|s| s.content.as_ref()).collect();
        assert!(all.contains("C#123456"), "C#123456 不是颜色：{all}");
        // 行内代码保持原文（可复制辨认）
        let code = render(&ui, "看 `#7EC4E8` 这个", 80, false, None, None);
        let code_all: String = code.iter().flat_map(|l| l.line.spans.iter().map(|s| s.content.as_ref())).collect();
        assert!(code_all.contains("#7EC4E8") && !code_all.contains('█'), "行内代码不换：{code_all}");
        // 无色模式（NO_COLOR）不换，保住原文
        let plain = UiState::new(crate::theme::Palette::resolve(crate::theme::ColorLevel::None), "tester".into(), ".".into());
        let none = render(&plain, "即 #7EC4E8", 80, false, None, None);
        let none_all: String = none.iter().flat_map(|l| l.line.spans.iter().map(|s| s.content.as_ref())).collect();
        assert!(none_all.contains("#7EC4E8") && !none_all.contains('█'), "无色模式保住原文：{none_all}");
    }

}
