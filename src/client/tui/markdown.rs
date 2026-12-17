//! TUI Markdown 渲染：列表、表格、行内样式，并过滤 emoji。

use pulldown_cmark::{Alignment, Event, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use rumi_core::protocol::{valid_name, RUMI};

use crate::presentation::glossary::{hash_term_start, marked_term_at};
use crate::presentation::links::{
    bare_link_at, builtin_bare_at, dict_link_from_dest, note_name_at, rule_code_link, rule_link_at,
    task_id_at, DictLink, LinkKind,
};
use crate::presentation::markdown::DisplayMarkdown;

use super::paint::{span_width, wrap_spans_links_hanging};
use super::{lead_boundary, token_start, trail_boundary, UiState};

pub(super) struct MdLine {
    pub spans: Vec<Span<'static>>,
    pub hang: usize,
    /// 与 `spans` 平行：词条解析出的可选 link，本层只带出，不动作。
    pub links: Vec<Option<DictLink>>,
}

impl MdLine {
    pub(super) fn new(hang: usize) -> Self {
        Self {
            spans: Vec::new(),
            hang,
            links: Vec::new(),
        }
    }

    pub(super) fn push_span(&mut self, span: Span<'static>) {
        self.push_linked(span, None);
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

    fn set_linked(&mut self, spans: Vec<Span<'static>>, links: Vec<Option<DictLink>>) {
        let mut links = links;
        links.resize(spans.len(), None);
        self.spans = spans;
        self.links = links;
    }

    fn dim_missing_notes(&mut self, dim: Color, missing_note: &mut dyn FnMut(&str) -> bool) {
        let text = line_plain(&self.spans);
        // Match the visible title across inline spans, before wrapping can split it.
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

pub(super) fn paint_markdown(ui: &UiState, text: &str, base: Style, width: usize) -> Vec<MdLine> {
    paint_markdown_with(ui, text, base, width, false)
}

/// 笔记阅读页专用入口：`note_links` 打开时，反引号里精确命中笔记全名的片段挂 Note 链接。
/// 关着（默认）走的就是 `paint_markdown` 同一条路径，渲染与今天逐字节一致。
pub(super) fn paint_markdown_with(
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
    note_links: bool,
) -> Vec<MdLine> {
    paint_markdown_with_note_check(ui, text, base, width, note_links, None)
}

pub(super) fn paint_markdown_with_note_check(
    ui: &UiState,
    text: &str,
    base: Style,
    width: usize,
    note_links: bool,
    mut missing_note: Option<&mut dyn FnMut(&str) -> bool>,
) -> Vec<MdLine> {
    let markdown = DisplayMarkdown::new(text);
    let mut lines: Vec<MdLine> = vec![MdLine::new(0)];
    let mut styles = vec![base];
    let mut list_stack: Vec<ListState> = Vec::new();
    let mut quote_depth = 0usize;
    let mut item_depth = 0usize;
    let mut in_code_block = false;
    // 当前 markdown 链接目标，与 styles 同步进出，只作用于链接内的文字。
    let mut link_stack: Vec<Option<DictLink>> = vec![None];
    let mut at_line_start = true;
    let mut table: Option<TableBuild> = None;
    let mut first_unstyled_line = 0;
    for event in markdown.events() {
        match event {
            Event::Start(tag) => match tag {
                Tag::Strong => {
                    let style = current_style(&styles).add_modifier(Modifier::BOLD);
                    // 正文压暗之后，加粗靠亮度再上一层：只在正文色上抬到纯白，
                    // 词条、提及、标题、代码各保持自己的颜色。
                    let style = if style.fg == Some(ui.palette.body) {
                        style.fg(ui.palette.self_corner)
                    } else {
                        style
                    };
                    styles.push(style);
                }
                Tag::Emphasis => styles.push(current_style(&styles).add_modifier(Modifier::ITALIC)),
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
                Tag::Heading { .. } => {
                    ensure_line_start(&mut lines, &mut at_line_start, 0);
                    if lines.iter().any(|line| !line.spans.is_empty()) {
                        ensure_heading_gap(&mut lines);
                    }
                    // 标题只靠加粗和留白分层：下划线留给词条，避免两种含义撞在一起。
                    let style = current_style(&styles)
                        .fg(ui.palette.summary)
                        .add_modifier(Modifier::BOLD);
                    styles.push(style);
                }
                Tag::BlockQuote(_) => {
                    ensure_line_start(&mut lines, &mut at_line_start, current_hang(&list_stack));
                    quote_depth = quote_depth.saturating_add(1);
                }
                Tag::List(start) => {
                    if list_stack.is_empty() {
                        ensure_line_start(&mut lines, &mut at_line_start, 0);
                        if lines.iter().any(|line| !line.spans.is_empty()) {
                            ensure_heading_gap(&mut lines);
                        }
                    }
                    list_stack.push(ListState {
                        ordered: start,
                        next: start.unwrap_or(1),
                        item_hang: 0,
                    });
                    ensure_line_start(&mut lines, &mut at_line_start, current_hang(&list_stack));
                }
                Tag::Item => {
                    ensure_line_start(&mut lines, &mut at_line_start, 0);
                    item_depth = item_depth.saturating_add(1);
                    write_line_prefix(
                        ui,
                        &mut lines,
                        quote_depth,
                        &mut list_stack,
                        item_depth,
                        true,
                    );
                    at_line_start = false;
                }
                Tag::CodeBlock(_) => {
                    if table.is_none() {
                        ensure_line_start(&mut lines, &mut at_line_start, 0);
                    }
                    in_code_block = true;
                    styles.push(current_style(&styles).fg(ui.palette.summary));
                }
                Tag::Table(alignments) => {
                    ensure_line_start(&mut lines, &mut at_line_start, 0);
                    table = Some(TableBuild::new(alignments));
                }
                Tag::TableHead => {
                    if let Some(table) = table.as_mut() {
                        table.in_head = true;
                    }
                }
                Tag::TableRow => {
                    if let Some(table) = table.as_mut() {
                        table.current_row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(table) = table.as_mut() {
                        table.current_cell.clear();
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
                            ensure_newline(&mut lines, &mut at_line_start, 0);
                        }
                    }
                }
                TagEnd::Heading(_) => {
                    if styles.len() > 1 {
                        styles.pop();
                    }
                    ensure_newline(&mut lines, &mut at_line_start, 0);
                    ensure_heading_gap(&mut lines);
                }
                TagEnd::Paragraph => {
                    if table.is_none() {
                        ensure_newline(&mut lines, &mut at_line_start, current_hang(&list_stack));
                    }
                }
                TagEnd::BlockQuote(_) => {
                    quote_depth = quote_depth.saturating_sub(1);
                    ensure_newline(&mut lines, &mut at_line_start, current_hang(&list_stack));
                }
                TagEnd::Item => {
                    item_depth = item_depth.saturating_sub(1);
                    ensure_newline(&mut lines, &mut at_line_start, current_hang(&list_stack));
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    ensure_newline(&mut lines, &mut at_line_start, current_hang(&list_stack));
                    if list_stack.is_empty() {
                        ensure_heading_gap(&mut lines);
                    }
                }
                TagEnd::TableCell => {
                    if let Some(table) = table.as_mut() {
                        table
                            .current_row
                            .push(std::mem::take(&mut table.current_cell));
                    }
                }
                TagEnd::TableRow => {
                    if let Some(table) = table.as_mut() {
                        table.push_row();
                    }
                }
                TagEnd::TableHead => {
                    if let Some(table) = table.as_mut() {
                        if !table.current_row.is_empty() {
                            table.push_row();
                        }
                        table.in_head = false;
                    }
                }
                TagEnd::Table => {
                    if let Some(built) = table.take() {
                        if let Some(check) = missing_note.as_deref_mut() {
                            for line in &mut lines[first_unstyled_line..] {
                                line.dim_missing_notes(ui.palette.dim, check);
                            }
                        }
                        flush_table(
                            ui,
                            &mut lines,
                            built,
                            width,
                            &mut at_line_start,
                            &mut missing_note,
                        );
                        first_unstyled_line = lines.len() - 1;
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                let style = current_style(&styles);
                let link = link_stack.last().cloned().flatten();
                append_text(
                    ui,
                    &mut lines,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    text.as_ref(),
                    style,
                    !in_code_block,
                    link,
                    note_links,
                );
            }
            Event::Code(code) => {
                append_inline_code(
                    ui,
                    &mut lines,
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
                        ensure_newline(&mut lines, &mut at_line_start, 0);
                    } else if let Some(table) = table.as_mut() {
                        table.current_cell.push(Span::raw("\n"), None);
                    }
                } else {
                    append_text(
                        ui,
                        &mut lines,
                        table.as_mut(),
                        &mut list_stack,
                        quote_depth,
                        item_depth,
                        &mut at_line_start,
                        " ",
                        current_style(&styles),
                        false,
                        link_stack.last().cloned().flatten(),
                        note_links,
                    );
                }
            }
            Event::HardBreak => {
                if table.is_some() {
                    if let Some(table) = table.as_mut() {
                        table.current_cell.push(Span::raw("\n"), None);
                    }
                } else {
                    ensure_newline(&mut lines, &mut at_line_start, current_hang(&list_stack));
                }
            }
            Event::Rule => {
                if table.is_none() {
                    ensure_line_start(&mut lines, &mut at_line_start, 0);
                    let style = Style::default().fg(ui.palette.dim);
                    if let Some(line) = lines.last_mut() {
                        line.push_span(Span::styled("─".repeat(12), style));
                    }
                    ensure_newline(&mut lines, &mut at_line_start, 0);
                }
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                append_text(
                    ui,
                    &mut lines,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    raw.as_ref(),
                    current_style(&styles),
                    !in_code_block,
                    link_stack.last().cloned().flatten(),
                    note_links,
                );
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                append_text(
                    ui,
                    &mut lines,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    math.as_ref(),
                    current_style(&styles).fg(ui.palette.summary),
                    !in_code_block,
                    link_stack.last().cloned().flatten(),
                    note_links,
                );
            }
            Event::TaskListMarker(checked) => {
                let mark = if checked { "[x] " } else { "[ ] " };
                append_text(
                    ui,
                    &mut lines,
                    table.as_mut(),
                    &mut list_stack,
                    quote_depth,
                    item_depth,
                    &mut at_line_start,
                    mark,
                    current_style(&styles).fg(ui.palette.summary),
                    false,
                    link_stack.last().cloned().flatten(),
                    note_links,
                );
            }
            _ => {}
        }
    }

    while lines.last().is_some_and(|line| line.spans.is_empty()) && lines.len() > 1 {
        lines.pop();
    }
    if let Some(check) = missing_note {
        for line in lines.iter_mut().skip(first_unstyled_line) {
            line.dim_missing_notes(ui.palette.dim, check);
        }
    }
    lines
}

pub(super) fn line_plain(spans: &[Span<'static>]) -> String {
    let mut text = String::new();
    for span in spans {
        text.push_str(span.content.as_ref());
    }
    text
}

fn current_style(styles: &[Style]) -> Style {
    *styles.last().unwrap_or(&Style::default())
}

fn current_hang(list_stack: &[ListState]) -> usize {
    list_stack.last().map(|list| list.item_hang).unwrap_or(0)
}

fn ensure_line_start(lines: &mut Vec<MdLine>, at_line_start: &mut bool, hang: usize) {
    if !*at_line_start || lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(MdLine::new(hang));
    } else if let Some(line) = lines.last_mut() {
        line.hang = hang;
    }
    *at_line_start = true;
}

fn ensure_newline(lines: &mut Vec<MdLine>, at_line_start: &mut bool, hang: usize) {
    if lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(MdLine::new(hang));
    } else if let Some(line) = lines.last_mut() {
        line.hang = hang;
    }
    *at_line_start = true;
}

fn ensure_heading_gap(lines: &mut Vec<MdLine>) {
    while lines
        .iter()
        .rev()
        .take_while(|line| line.spans.is_empty())
        .count()
        < 2
    {
        lines.push(MdLine::new(0));
    }
}

fn write_line_prefix(
    ui: &UiState,
    lines: &mut Vec<MdLine>,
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
        line.push_span(Span::styled(text, Style::default().fg(ui.palette.dim)));
    }
    if emit_marker {
        let depth = list_stack.len().saturating_sub(1);
        if let Some(list) = list_stack.last_mut() {
            if depth > 0 {
                let indent = "  ".repeat(depth);
                hang += indent.len();
                line.push_span(Span::raw(indent));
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
            line.push_span(Span::styled(
                marker,
                Style::default().fg(ui.palette.summary),
            ));
            list.item_hang = hang;
        }
    } else if item_depth > 0 {
        let target = list_stack.last().map(|list| list.item_hang).unwrap_or(hang);
        if target > hang {
            line.push_span(Span::raw(" ".repeat(target - hang)));
            hang = target;
        }
    }
    line.hang = hang;
    hang
}

fn append_text(
    ui: &UiState,
    lines: &mut Vec<MdLine>,
    table: Option<&mut TableBuild>,
    list_stack: &mut [ListState],
    quote_depth: usize,
    item_depth: usize,
    at_line_start: &mut bool,
    text: &str,
    style: Style,
    collapse_spaces: bool,
    link: Option<DictLink>,
    note_links: bool,
) {
    let text = strip_emoji(text, collapse_spaces);
    if let Some(table) = table {
        // 单元格与正文同规则着色；链接（词条自身或外层 markdown 链接）随段带出。
        let pieces = paint_inline(ui, &text, style, false, false)
            .into_iter()
            .map(|(span, inner)| (span, inner.or_else(|| link.clone())));
        table.current_cell.extend_linked(pieces);
        return;
    }
    if text.contains('\n') {
        let ends_nl = text.ends_with('\n');
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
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
        &text,
        style,
        link,
        note_links,
    );
}

fn append_text_line(
    ui: &UiState,
    lines: &mut Vec<MdLine>,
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
        // 词条自身的链接优先；链接文字里的普通文字继承外层 markdown 链接。
        let pieces = paint_inline(ui, text, style, true, note_links)
            .into_iter()
            .map(|(span, inner)| (span, inner.or_else(|| link.clone())));
        line.extend_linked(pieces);
    }
}

fn append_inline_code(
    ui: &UiState,
    lines: &mut Vec<MdLine>,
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
    let style = inline_code_style(ui, base);
    let pad = !matches!(ui.palette.code_bg, Color::Reset);
    // 反引号里正好是笔记全名或任务号：整段挂链接，点了直接跳，不经过模型。
    // 名字只认整名，前缀与模糊一律不链；字色仍是代码底色，链接只加可点区域。
    let target = if note_links {
        let trimmed = text.trim();
        rule_code_link(trimmed)
            .or_else(|| {
                ui.dictionary.note_named(&text).map(|name| DictLink {
                    kind: LinkKind::Note,
                    target: name.to_string(),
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
    let mut spans: Vec<(Span<'static>, Option<DictLink>)> = Vec::new();
    if pad {
        spans.push((Span::styled(" ", style), None));
    }
    let mut inner = paint_mentions(ui, &text, style);
    if !matches!(ui.palette.code_bg, Color::Reset) {
        for span in &mut inner {
            span.style = span.style.bg(ui.palette.code_bg);
        }
    }
    // 反引号优先：`【词条】` 的裸词高亮照旧，但链接统一归这一段的笔记链接。
    spans.extend(inner.into_iter().map(|span| (span, target.clone())));
    if pad {
        spans.push((Span::styled(" ", style), None));
    }
    if let Some(table) = table {
        table.current_cell.extend_linked(spans);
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

fn inline_code_style(ui: &UiState, base: Style) -> Style {
    let style = base.fg(ui.palette.summary);
    if matches!(ui.palette.code_bg, Color::Reset) {
        style
    } else {
        style.bg(ui.palette.code_bg)
    }
}

fn paint_mentions(ui: &UiState, text: &str, base: Style) -> Vec<Span<'static>> {
    paint_inline(ui, text, base, false, false)
        .into_iter()
        .map(|(span, _)| span)
        .collect()
}

/// 任务详情正文用：链接已知笔记、任务号和网址，不高亮普通词条。
pub(super) fn linked_plain_spans(
    ui: &UiState,
    text: &str,
    base: Style,
) -> (Vec<Span<'static>>, Vec<Option<DictLink>>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut links: Vec<Option<DictLink>> = Vec::new();
    if text.is_empty() || !ui.note_links {
        spans.push(Span::styled(text.to_string(), base));
        links.push(None);
        return (spans, links);
    }
    let link_style = base.add_modifier(Modifier::UNDERLINED);
    let mut plain = 0;
    let mut i = 0;
    while i < text.len() {
        let hit = rule_link_at(text, i)
            .or_else(|| {
                ui.dictionary.note_at(text, i).map(|(end, name)| {
                    (
                        end,
                        DictLink {
                            kind: LinkKind::Note,
                            target: name.to_string(),
                        },
                    )
                })
            })
            .or_else(|| builtin_bare_at(text, i));
        let Some((end, link)) = hit else {
            i += text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            continue;
        };
        if plain < i {
            spans.push(Span::styled(text[plain..i].to_string(), base));
            links.push(None);
        }
        spans.push(Span::styled(text[i..end].to_string(), link_style));
        links.push(Some(link));
        i = end;
        plain = end;
    }
    if plain < text.len() {
        spans.push(Span::styled(text[plain..].to_string(), base));
        links.push(None);
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
        links.push(None);
    }
    (spans, links)
}

fn paint_inline(
    ui: &UiState,
    text: &str,
    base: Style,
    autolink: bool,
    note_links: bool,
) -> Vec<(Span<'static>, Option<DictLink>)> {
    let mut spans = Vec::new();
    let mut i = 0;
    let mut plain = 0;
    // 词条只靠下划线区分，不改字色，与正文保持同一前景。
    let term_style = base.add_modifier(Modifier::UNDERLINED);
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch == '@' && lead_boundary(text, i) {
            if let Some((end, color)) = mention_at(ui, text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((Span::styled(text[i..end].to_string(), base.fg(color)), None));
                i = end;
                plain = end;
                continue;
            }
        }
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
        if autolink && note_links {
            if let Some((end, link)) = bare_link_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    Some(link),
                ));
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

fn mention_at(ui: &UiState, text: &str, at: usize) -> Option<(usize, Color)> {
    let after = &text[at + 1..];
    if after.is_empty() {
        return None;
    }
    let mut names = Vec::with_capacity(ui.peers.len() + 3);
    names.push("llm".to_string());
    names.push("rumi".to_string());
    names.push(RUMI.to_string());
    if !ui.name.is_empty() {
        names.push(ui.name.clone());
    }
    names.extend(ui.peers.iter().cloned());
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names.dedup();
    if let Some(name) = names.iter().find(|n| {
        !n.is_empty() && after.starts_with(n.as_str()) && trail_boundary(text, at + 1 + n.len())
    }) {
        return Some((at + 1 + name.len(), ui.palette.mention));
    }
    if !token_start(text, at) {
        return None;
    }
    let raw = after.split(char::is_whitespace).next().unwrap_or("");
    let token = raw.trim_end_matches(|c: char| "，。！？、,.!?:：;；".contains(c));
    if token.is_empty() || token.contains('/') || token.contains('@') {
        return None;
    }
    if !rumi_core::protocol::is_rumi(token) && !valid_name(token) {
        return None;
    }
    Some((at + 1 + token.len(), ui.palette.mention))
}

struct ListState {
    ordered: Option<u64>,
    next: u64,
    item_hang: usize,
}

struct TableBuild {
    alignments: Vec<Alignment>,
    rows: Vec<TableRow>,
    in_head: bool,
    current_row: Vec<TableCell>,
    current_cell: TableCell,
}

struct TableRow {
    cells: Vec<TableCell>,
    is_header: bool,
}

/// 表格单元格：spans 与 links 平行，单元格里的链接要一路带到 `MdLine.links`。
#[derive(Clone, Default)]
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

    fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    fn width(&self) -> usize {
        span_width(&self.spans)
    }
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
        if !self.current_cell.is_empty() {
            self.current_row
                .push(std::mem::take(&mut self.current_cell));
        }
        if !self.current_row.is_empty() {
            self.rows.push(TableRow {
                cells: std::mem::take(&mut self.current_row),
                is_header: self.in_head,
            });
        }
    }
}

/// 一行表格输出：spans 与 links 平行。
type TableLine = (Vec<Span<'static>>, Vec<Option<DictLink>>);

fn plain_line(spans: Vec<Span<'static>>) -> TableLine {
    let links = vec![None; spans.len()];
    (spans, links)
}

fn flush_table(
    ui: &UiState,
    lines: &mut Vec<MdLine>,
    mut table: TableBuild,
    width: usize,
    at_line_start: &mut bool,
    missing_note: &mut Option<&mut dyn FnMut(&str) -> bool>,
) {
    table.push_row();
    let rendered = render_table(ui, table, width, missing_note);
    for (spans, links) in rendered {
        ensure_line_start(lines, at_line_start, 0);
        if let Some(line) = lines.last_mut() {
            line.set_linked(spans, links);
            line.hang = 0;
        }
        *at_line_start = false;
        ensure_newline(lines, at_line_start, 0);
    }
}

fn render_table(
    ui: &UiState,
    table: TableBuild,
    width: usize,
    missing_note: &mut Option<&mut dyn FnMut(&str) -> bool>,
) -> Vec<TableLine> {
    let columns = table.alignments.len().max(
        table
            .rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0),
    );
    if columns == 0 {
        return Vec::new();
    }
    let mut desired = vec![1usize; columns];
    for row in &table.rows {
        for (index, cell) in row.cells.iter().enumerate() {
            desired[index] = desired[index].max(cell.width().max(1));
        }
    }
    let widths = fit_columns(&desired, columns, width.max(1));
    let border = Style::default().fg(ui.palette.dim);
    let mut out = Vec::new();
    out.push(plain_line(border_line(
        &widths, '┌', '┬', '┐', '─', border,
    )));
    for (index, row) in table.rows.iter().enumerate() {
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
                // 表头只做栏名，不挂链接。
                cell.links = vec![None; cell.spans.len()];
            }
            if let Some(check) = missing_note.as_deref_mut() {
                let mut line = MdLine::new(0);
                line.set_linked(cell.spans, cell.links);
                line.dim_missing_notes(ui.palette.dim, check);
                cell.spans = line.spans;
                cell.links = line.links;
            }
            let wrapped = wrap_spans_links_hanging(
                std::mem::take(&mut cell.spans),
                std::mem::take(&mut cell.links),
                widths[col].max(1),
                0,
            );
            height = height.max(wrapped.len().max(1));
            wrapped_cells.push(wrapped);
        }
        for line_no in 0..height {
            let mut line = vec![Span::styled("│", border)];
            let mut line_links: Vec<Option<DictLink>> = vec![None];
            for col in 0..columns {
                line.push(Span::styled(" ", border));
                line_links.push(None);
                let (content, content_links) = wrapped_cells[col]
                    .get(line_no)
                    .map(|row| (row.spans.clone(), row.links.clone()))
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
            out.push((line, line_links));
        }
        if row.is_header {
            out.push(plain_line(border_line(
                &widths, '├', '┼', '┤', '─', border,
            )));
        }
        if index + 1 == table.rows.len() {
            out.push(plain_line(border_line(
                &widths, '└', '┴', '┘', '─', border,
            )));
        }
    }
    out
}

fn fit_columns(desired: &[usize], columns: usize, total_width: usize) -> Vec<usize> {
    let overhead = 3 * columns + 1;
    let budget = total_width.saturating_sub(overhead).max(columns);
    let mut widths: Vec<usize> = desired.iter().map(|width| (*width).max(1)).collect();
    let mut sum: usize = widths.iter().sum();
    while sum > budget {
        if let Some((index, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, width)| **width > 1)
            .max_by_key(|(_, width)| *width)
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
        for _ in 0..(width + 2) {
            text.push(fill);
        }
        if index + 1 == widths.len() {
            text.push(right);
        } else {
            text.push(mid);
        }
    }
    vec![Span::styled(text, style)]
}

fn align_cell(
    spans: Vec<Span<'static>>,
    links: Vec<Option<DictLink>>,
    width: usize,
    align: Alignment,
) -> TableLine {
    let used = span_width(&spans);
    let pad = width.saturating_sub(used);
    let (left, right) = match align {
        Alignment::Right => (pad, 0),
        Alignment::Center => (pad / 2, pad - pad / 2),
        Alignment::Left | Alignment::None => (0, pad),
    };
    let mut out = Vec::new();
    let mut out_links: Vec<Option<DictLink>> = Vec::new();
    if left > 0 {
        out.push(Span::raw(" ".repeat(left)));
        out_links.push(None);
    }
    out.extend(spans);
    out_links.extend(links);
    if right > 0 {
        out.push(Span::raw(" ".repeat(right)));
        out_links.push(None);
    }
    (out, out_links)
}

pub(super) fn strip_emoji(input: &str, collapse_spaces: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut just_removed = false;
    while let Some(ch) = chars.next() {
        if consume_emoji(ch, &mut chars) {
            just_removed = true;
            continue;
        }
        if collapse_spaces && ch == ' ' && just_removed && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(ch);
        just_removed = false;
    }
    out
}

fn consume_emoji(first: char, rest: &mut std::iter::Peekable<impl Iterator<Item = char>>) -> bool {
    if is_keycap_base(first) && matches!(rest.peek(), Some(&'\u{FE0F}' | &'\u{20E3}')) {
        while matches!(rest.peek(), Some(&'\u{FE0F}' | &'\u{20E3}')) {
            rest.next();
        }
        return true;
    }
    if is_regional_indicator(first) {
        if rest.peek().copied().is_some_and(is_regional_indicator) {
            rest.next();
        }
        consume_emoji_tail(rest);
        return true;
    }
    if is_emoji_base(first) {
        consume_emoji_tail(rest);
        return true;
    }
    is_variation_selector(first)
        || first == '\u{200D}'
        || first == '\u{20E3}'
        || is_emoji_tag(first)
}

fn consume_emoji_tail(rest: &mut std::iter::Peekable<impl Iterator<Item = char>>) {
    loop {
        match rest.peek().copied() {
            Some(ch) if is_variation_selector(ch) || is_skin_tone(ch) || is_emoji_tag(ch) => {
                rest.next();
            }
            Some('\u{200D}') => {
                rest.next();
                if let Some(next) = rest.peek().copied() {
                    if is_emoji_base(next)
                        || is_regional_indicator(next)
                        || is_variation_selector(next)
                    {
                        let taken = rest.next().unwrap();
                        if is_regional_indicator(taken)
                            && rest.peek().copied().is_some_and(is_regional_indicator)
                        {
                            rest.next();
                        }
                    }
                }
            }
            _ => break,
        }
    }
}

fn is_keycap_base(ch: char) -> bool {
    matches!(ch, '#' | '*' | '0'..='9')
}

fn is_regional_indicator(ch: char) -> bool {
    (0x1F1E6..=0x1F1FF).contains(&(ch as u32))
}

fn is_skin_tone(ch: char) -> bool {
    (0x1F3FB..=0x1F3FF).contains(&(ch as u32))
}

fn is_variation_selector(ch: char) -> bool {
    ch == '\u{FE0E}' || ch == '\u{FE0F}'
}

fn is_emoji_tag(ch: char) -> bool {
    (0xE0020..=0xE007F).contains(&(ch as u32))
}

fn is_emoji_base(ch: char) -> bool {
    let unit = ch as u32;
    matches!(
        unit,
        0x203C
            | 0x2049
            | 0x2139
            | 0x231A
            | 0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x25AA
            | 0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x2934
            | 0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B
            | 0x2B1C
            | 0x2B50
            | 0x2B55
    ) || (0x1F000..=0x1FAFF).contains(&unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_ui() -> UiState {
        super::super::state::bare("tester")
    }

    /// 表格行里链接文字与链接目标的一一对应：每行 spans 与 links 必须等长。
    fn linked_pieces(lines: &[MdLine]) -> Vec<(String, Option<DictLink>)> {
        for line in lines {
            assert_eq!(
                line.spans.len(),
                line.links.len(),
                "spans 与 links 不平行：{:?}",
                line_plain(&line.spans)
            );
        }
        lines
            .iter()
            .flat_map(|line| line.spans.iter().zip(line.links.iter()))
            .map(|(span, link)| (span.content.to_string(), link.clone()))
            .collect()
    }

    fn linked_text(lines: &[MdLine]) -> String {
        linked_pieces(lines)
            .into_iter()
            .filter(|(_, link)| link.is_some())
            .map(|(text, _)| text)
            .collect()
    }

    /// 单元格里的 markdown 链接：链接文字整段挂在同一目标上，纯文本单元格不带链接。
    #[test]
    fn table_cell_keeps_markdown_link() {
        let ui = table_ui();
        let text = "| 会话 | 备注 |\n|---|---|\n| [下单](https://aide.maxiot.com/?a=1&sessionId=SES_000001) | 纯文本 |\n";
        let lines = paint_markdown(&ui, text, Style::default(), 120);
        let pieces = linked_pieces(&lines);
        let hit = pieces
            .iter()
            .find(|(text, _)| text == "下单")
            .expect("单元格里的链接文字");
        assert_eq!(
            hit.1,
            Some(DictLink {
                kind: LinkKind::Url,
                target: "https://aide.maxiot.com/?a=1&sessionId=SES_000001".to_string(),
            })
        );
        assert!(
            pieces
                .iter()
                .filter(|(text, _)| text.contains("纯文本"))
                .all(|(_, link)| link.is_none()),
            "纯文本单元格不该带链接：{pieces:?}"
        );
        // 表头只是栏名，不挂链接。
        assert!(
            pieces
                .iter()
                .filter(|(text, _)| text.contains("会话") || text.contains("备注"))
                .all(|(_, link)| link.is_none()),
            "表头不该带链接：{pieces:?}"
        );
    }

    /// 单元格被压窄折行：链接随文字段落到各行，仍与 spans 平行且不丢。
    #[test]
    fn table_cell_link_survives_wrapping() {
        let ui = table_ui();
        let text = "| 链接 | 备注 |\n|---|---|\n| [abcdefghijklmnopqrstuvwxyz](https://example.com/x) | ok |\n";
        let lines = paint_markdown(&ui, text, Style::default(), 30);
        linked_pieces(&lines);
        assert_eq!(
            linked_text(&lines),
            "abcdefghijklmnopqrstuvwxyz",
            "折行后链接文字不完整"
        );
        let urls: Vec<String> = lines
            .iter()
            .flat_map(|line| line.links.iter().flatten())
            .map(|link| link.target.clone())
            .collect();
        assert!(
            !urls.is_empty() && urls.iter().all(|url| url == "https://example.com/x"),
            "折行后链接目标不对：{urls:?}"
        );
    }

    /// 没有链接的表格逐字保持原样，links 全空。
    #[test]
    fn plain_table_cells_carry_no_links() {
        let ui = table_ui();
        let text = "| 名称 | 数量 |\n|---|---|\n| 苹果 | 3 |\n";
        let lines = paint_markdown(&ui, text, Style::default(), 60);
        let pieces = linked_pieces(&lines);
        assert!(
            pieces.iter().all(|(_, link)| link.is_none()),
            "纯文本表格不该出现链接：{pieces:?}"
        );
        let plain = lines
            .iter()
            .map(|line| line_plain(&line.spans))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("苹果") && plain.contains("数量"), "{plain}");
    }

    #[test]
    fn note_names_are_complete_tokens() {
        for name in ["R-Rumi-任务卡", "P-项目2.md", "A-build-2", "Archive-记录"] {
            let text = format!("笔记（{name}），已完成");
            let at = "笔记（".len();
            assert_eq!(note_name_at(&text, at), Some((at + name.len(), name)));
        }
        assert_eq!(note_name_at("wordR-任务卡", 4), None);
        assert_eq!(note_name_at("R-任务卡_extra", 0), None);
        assert_eq!(note_name_at("R-.md", 0), None);
    }
}
