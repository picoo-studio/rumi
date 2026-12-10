//! TUI Markdown 渲染：列表、表格、行内样式，并过滤 emoji。

use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use rumi_core::protocol::{valid_name, RUMI};

use super::dictionary::{DictLink, LinkKind};
use super::paint::{span_width, wrap_spans};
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

    fn set_spans(&mut self, spans: Vec<Span<'static>>) {
        self.links = vec![None; spans.len()];
        self.spans = spans;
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
    let text = &normalize_note_links(text);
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
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);

    for event in Parser::new_ext(text, options) {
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
                        table.current_cell.push(Span::raw("\n"));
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
                        table.current_cell.push(Span::raw("\n"));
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
        table.current_cell.extend(paint_mentions(ui, &text, style));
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
    // 反引号里正好是笔记全名、任务号或 AIDE 会话号：整段挂链接，点了直接跳，不经过模型。
    // 名字只认整名，前缀与模糊一律不链；字色仍是代码底色，链接只加可点区域。
    let target = if note_links {
        let trimmed = text.trim();
        ui.dictionary
            .note_named(&text)
            .map(|name| DictLink {
                kind: LinkKind::Note,
                target: name.to_string(),
            })
            .or_else(|| {
                task_id_at(trimmed, 0)
                    .filter(|(end, _)| *end == trimmed.len())
                    .map(|(_, id)| DictLink {
                        kind: LinkKind::Task,
                        target: id.to_string(),
                    })
            })
            .or_else(|| {
                session_id_at(trimmed, 0)
                    .filter(|(end, _)| *end == trimmed.len())
                    .map(|(_, id)| DictLink {
                        kind: LinkKind::Session,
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
        table
            .current_cell
            .extend(spans.into_iter().map(|(span, _)| span));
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

/// 任务号形态（如 `1a23fc527d1-5b3`）：首段 6 位以上小写 hex 且含字母，`-` 后 1–6 位小写 hex。
/// 两侧要求非词字符，`2026-12-04`、`SI261124-0076157` 一类不会误认。
pub(super) fn task_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }
    let bytes = text.as_bytes();
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut i = at;
    while i < bytes.len() && is_hex(bytes[i]) {
        i += 1;
    }
    let head = &text[at..i];
    if head.len() < 6 || !head.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if i >= bytes.len() || bytes[i] != b'-' {
        return None;
    }
    i += 1;
    let tail = i;
    while i < bytes.len() && is_hex(bytes[i]) {
        i += 1;
    }
    if i == tail || i - tail > 6 {
        return None;
    }
    if bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return None;
    }
    Some((i, &text[at..i]))
}

/// AIDE 会话号形态（如 `SES_2129031078013440000`）：`SES_` 后 6–32 位数字，两侧非词字符。
/// 与任务号同一套边界规则，`SI261124-0076157`、`SES_12` 一类不会误认。
pub(super) fn session_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
    const PREFIX: &str = "SES_";
    if at >= text.len() || !text.is_char_boundary(at) || !text[at..].starts_with(PREFIX) {
        return None;
    }
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    let bytes = text.as_bytes();
    let head = at + PREFIX.len();
    let mut i = head;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let digits = i - head;
    if !(6..=32).contains(&digits) {
        return None;
    }
    if bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some((i, &text[at..i]))
}

fn is_ref_word(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-')
}

pub(super) fn note_name_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    let prefix = ["R-", "P-", "A-", "Archive-"]
        .into_iter()
        .find(|prefix| rest.starts_with(prefix))?;
    if text[..at].ends_with(is_ref_word) {
        return None;
    }
    let name = &rest[prefix.len()..];
    let len = name
        .find(|ch: char| !ch.is_alphanumeric() && ch != '-')
        .unwrap_or(name.len());
    if len == 0 || name[len..].starts_with(is_ref_word) {
        return None;
    }
    let end = at + prefix.len() + len;
    let end = if text[end..].starts_with(".md") && !text[end + 3..].starts_with(is_ref_word) {
        end + 3
    } else {
        end
    };
    Some((end, &text[at..end]))
}

pub(super) fn commit_hash_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let rest = text.get(at..)?;
    if !rest.starts_with(|ch: char| ch.is_ascii_hexdigit()) || text[..at].ends_with(is_ref_word) {
        return None;
    }
    let len = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    if !(7..=40).contains(&len) || rest[len..].starts_with(is_ref_word) {
        return None;
    }
    Some((at + len, &rest[..len]))
}

/// 裸网址形态：以 http:// 或 https:// 起头，到空白或非 ASCII 字符止，尾部标点剪掉。
/// 只给任务详情与正文里的 AIDE 跳转行用，不做协议校验，点开交给浏览器。
fn url_at(text: &str, at: usize) -> Option<(usize, &str)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    let rest = &text[at..];
    if !(rest.starts_with("http://") || rest.starts_with("https://")) {
        return None;
    }
    if text[..at]
        .chars()
        .next_back()
        .is_some_and(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut end = rest.len();
    for (index, ch) in rest.char_indices() {
        if ch.is_whitespace() || !ch.is_ascii() {
            end = index;
            break;
        }
    }
    while let Some(ch) = rest[..end].chars().next_back() {
        if ".,;:!?)]}".contains(ch) {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    if end <= "https://".len() {
        return None;
    }
    Some((at + end, &text[at..at + end]))
}

/// 任务详情正文用：只认笔记全名与任务号两类，其余文字原样保留（不高亮普通词条）。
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
        let hit = ui
            .dictionary
            .note_at(text, i)
            .map(|(end, name)| {
                (
                    end,
                    DictLink {
                        kind: LinkKind::Note,
                        target: name.to_string(),
                    },
                )
            })
            .or_else(|| {
                task_id_at(text, i).map(|(end, id)| {
                    (
                        end,
                        DictLink {
                            kind: LinkKind::Task,
                            target: id.to_string(),
                        },
                    )
                })
            })
            .or_else(|| {
                session_id_at(text, i).map(|(end, id)| {
                    (
                        end,
                        DictLink {
                            kind: LinkKind::Session,
                            target: id.to_string(),
                        },
                    )
                })
            })
            .or_else(|| {
                url_at(text, i).map(|(end, href)| {
                    (
                        end,
                        DictLink {
                            kind: LinkKind::Url,
                            target: href.to_string(),
                        },
                    )
                })
            });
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
            if let Some(close) = term_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                let name = &text[i + '【'.len_utf8()..close];
                let link = ui
                    .dictionary
                    .lookup(name)
                    .and_then(|entry| entry.link.clone());
                spans.push((Span::styled(name.to_string(), term_style), link));
                i = close + '】'.len_utf8();
                plain = i;
                continue;
            }
        }
        if ch == '#' {
            if let Some((end, entry)) = hash_term_at(ui, text, i) {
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
            if let Some((end, id)) = task_id_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    Some(DictLink {
                        kind: LinkKind::Task,
                        target: id.to_string(),
                    }),
                ));
                i = end;
                plain = end;
                continue;
            }
            if let Some((end, id)) = session_id_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    Some(DictLink {
                        kind: LinkKind::Session,
                        target: id.to_string(),
                    }),
                ));
                i = end;
                plain = end;
                continue;
            }
            if let Some((end, href)) = url_at(text, i) {
                if plain < i {
                    spans.push((Span::styled(text[plain..i].to_string(), base), None));
                }
                spans.push((
                    Span::styled(text[i..end].to_string(), term_style),
                    Some(DictLink {
                        kind: LinkKind::Url,
                        target: href.to_string(),
                    }),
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

/// 正文 `#词条`：仅当 `#` 后能在词典里最长匹配到词条时识别。
/// 行首 ATX 标题（`# ` / `## ` 等）与未入典的 `#123` 一类文本保持原样。
fn hash_term_at<'a>(
    ui: &'a UiState,
    text: &'a str,
    at: usize,
) -> Option<(usize, &'a super::dictionary::DictEntry)> {
    if !lead_boundary(text, at) || is_atx_heading_marker(text, at) {
        return None;
    }
    ui.dictionary.match_at(text, at + '#'.len_utf8())
}

fn is_atx_heading_marker(text: &str, at: usize) -> bool {
    if at > 0 && !text[..at].ends_with('\n') {
        return false;
    }
    let rest = &text[at..];
    let hashes = rest.chars().take_while(|&ch| ch == '#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    let after = rest[hashes..].chars().next();
    after.is_none_or(|ch| ch == ' ' || ch == '\t')
}

/// AVG 式双链 `[[笔记名]]` 换成 markdown 链接，交给 pulldown-cmark 正常解析。
/// 围栏代码块里的内容原样保留；名字为空或含括号时不当链接。
fn normalize_note_links(text: &str) -> String {
    if !text.contains("[[") {
        return text.to_string();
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
    out
}

/// markdown 链接目标转成可点链接：只认笔记、任务和网页三类。
fn dict_link_from_dest(dest: &str) -> Option<DictLink> {
    let value = dest.trim().trim_matches(|ch| ch == '<' || ch == '>');
    if let Some(name) = value.strip_prefix("rumi-note:") {
        let name = name.replace("%20", " ");
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        return Some(DictLink {
            kind: LinkKind::Note,
            target: name.to_string(),
        });
    }
    if let Some(id) = value.strip_prefix("rumi-task:") {
        let id = id.replace("%20", " ");
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        return Some(DictLink {
            kind: LinkKind::Task,
            target: id.to_string(),
        });
    }
    if let Some(id) = value.strip_prefix("rumi-session:") {
        let id = id.replace("%20", " ");
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        return Some(DictLink {
            kind: LinkKind::Session,
            target: id.to_string(),
        });
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        return Some(DictLink {
            kind: LinkKind::Url,
            target: value.to_string(),
        });
    }
    None
}

/// 词条 `【X】`：返回 `】` 的下标；无匹配或词体非法时不识别，原样显示。
fn term_at(text: &str, at: usize) -> Option<usize> {
    let body = &text[at + '【'.len_utf8()..];
    let close = body.find('】')?;
    let name = &body[..close];
    if name.is_empty() || name.contains(['【', '】', '\n']) {
        return None;
    }
    Some(at + '【'.len_utf8() + close)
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
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
}

struct TableRow {
    cells: Vec<Vec<Span<'static>>>,
    is_header: bool,
}

impl TableBuild {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            in_head: false,
            current_row: Vec::new(),
            current_cell: Vec::new(),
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
    for spans in rendered {
        ensure_line_start(lines, at_line_start, 0);
        if let Some(line) = lines.last_mut() {
            line.set_spans(spans);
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
) -> Vec<Vec<Span<'static>>> {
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
            desired[index] = desired[index].max(span_width(cell).max(1));
        }
    }
    let widths = fit_columns(&desired, columns, width.max(1));
    let border = Style::default().fg(ui.palette.dim);
    let mut out = Vec::new();
    out.push(border_line(&widths, '┌', '┬', '┐', '─', border));
    for (index, row) in table.rows.iter().enumerate() {
        let mut wrapped_cells = Vec::with_capacity(columns);
        let mut height = 1usize;
        for col in 0..columns {
            let mut cell = row.cells.get(col).cloned().unwrap_or_default();
            if row.is_header {
                for span in &mut cell {
                    span.style = span
                        .style
                        .fg(ui.palette.summary)
                        .add_modifier(Modifier::BOLD);
                }
            }
            if let Some(check) = missing_note.as_deref_mut() {
                let mut line = MdLine::new(0);
                line.set_spans(cell);
                line.dim_missing_notes(ui.palette.dim, check);
                cell = line.spans;
            }
            let wrapped = wrap_spans(cell, widths[col].max(1));
            height = height.max(wrapped.len().max(1));
            wrapped_cells.push(wrapped);
        }
        for line_no in 0..height {
            let mut line = vec![Span::styled("│", border)];
            for col in 0..columns {
                line.push(Span::styled(" ", border));
                let content = wrapped_cells[col].get(line_no).cloned().unwrap_or_default();
                let align = table
                    .alignments
                    .get(col)
                    .copied()
                    .unwrap_or(Alignment::None);
                line.extend(align_cell(content, widths[col], align));
                line.push(Span::styled(" ", border));
                line.push(Span::styled("│", border));
            }
            out.push(line);
        }
        if row.is_header {
            out.push(border_line(&widths, '├', '┼', '┤', '─', border));
        }
        if index + 1 == table.rows.len() {
            out.push(border_line(&widths, '└', '┴', '┘', '─', border));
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

fn align_cell(spans: Vec<Span<'static>>, width: usize, align: Alignment) -> Vec<Span<'static>> {
    let used = span_width(&spans);
    let pad = width.saturating_sub(used);
    let (left, right) = match align {
        Alignment::Right => (pad, 0),
        Alignment::Center => (pad / 2, pad - pad / 2),
        Alignment::Left | Alignment::None => (0, pad),
    };
    let mut out = Vec::new();
    if left > 0 {
        out.push(Span::raw(" ".repeat(left)));
    }
    out.extend(spans);
    if right > 0 {
        out.push(Span::raw(" ".repeat(right)));
    }
    out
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

    const SESSION: &str = "SES_2129031078013440000";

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

    #[test]
    fn commit_hashes_are_complete_hex_tokens() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        for hash in ["fa8ab0b", "54e5b50", "DEADBEEF1234567", full] {
            let text = format!("提交：{hash}。");
            let at = "提交：".len();
            assert_eq!(commit_hash_at(&text, at), Some((at + hash.len(), hash)));
        }
        let overlong = format!("{full}a");
        for text in [
            "fa8ab0",
            "fa8ab0bg",
            "zfa8ab0b",
            "fa8ab0b_suffix",
            "1a25d522e35-2b61",
            &overlong,
        ] {
            assert!(
                text.char_indices()
                    .all(|(at, _)| commit_hash_at(text, at).is_none()),
                "{text}"
            );
        }
    }

    fn test_ui() -> UiState {
        let mut ui = super::super::state::bare("mac");
        ui.note_links = true;
        ui
    }

    fn render(text: &str) -> Vec<MdLine> {
        paint_markdown_with(&test_ui(), text, Style::default(), 200, true)
    }

    /// 正文里所有 AIDE 会话链接目标，按出现顺序。
    fn sessions(text: &str) -> Vec<String> {
        render(text)
            .into_iter()
            .flat_map(|line| line.links)
            .flatten()
            .filter(|link| matches!(link.kind, LinkKind::Session))
            .map(|link| link.target)
            .collect()
    }

    /// 可见字（去掉代码底色垫的空白）的样式序列，用来核对底色没被链接改动。
    fn visible_styles(lines: &[MdLine]) -> Vec<Style> {
        lines
            .iter()
            .flat_map(|line| {
                line.spans
                    .iter()
                    .filter(|span| !span.content.trim().is_empty())
                    .map(|span| span.style)
            })
            .collect()
    }

    /// 反引号里的会话号整段命中就挂 Session 链接，与裸文同一口径。
    #[test]
    fn inline_code_session_id_becomes_link() {
        assert_eq!(
            sessions(&format!("看 `{SESSION}` 这条")),
            vec![SESSION.to_string()]
        );
        assert_eq!(
            sessions(&format!("看 {SESSION} 这条")),
            vec![SESSION.to_string()],
            "裸文照旧可点"
        );
    }

    /// 字数不够、带前缀、尾巴多字的都不挂：整段命中才算会话号。
    #[test]
    fn inline_code_session_id_needs_full_match() {
        for text in [
            "`SES_12`",
            "`XSES_2129031078013440000`",
            "`SES_2129031078013440000x`",
            "`SES_`",
            "`rumi aide show SES_2129031078013440000`",
        ] {
            assert!(sessions(text).is_empty(), "{text} 不该挂链接");
        }
    }

    /// 挂上链接后还是代码形态：字色与底色跟同样的普通反引号片段逐项相同。
    #[test]
    fn inline_code_session_link_keeps_code_style() {
        let linked = render(&format!("`{SESSION}`"));
        let plain = render("`SES_12`");
        assert!(
            !visible_styles(&plain).is_empty(),
            "普通反引号片段有可见字，比对不是空对空"
        );
        assert_eq!(visible_styles(&linked), visible_styles(&plain));
        let linked_session = linked.iter().any(|line| {
            line.links
                .iter()
                .flatten()
                .any(|link| matches!(link.kind, LinkKind::Session))
        });
        assert!(linked_session, "整段挂上 Session 链接");
    }
}
