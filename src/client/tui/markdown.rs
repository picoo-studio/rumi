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
                        flush_table(ui, &mut lines, built, width, &mut at_line_start);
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
    // 反引号里正好是笔记全名或任务号：整段挂链接，点了直接跳，不经过模型。
    // 名字只认整名，前缀与模糊一律不链；字色仍是代码底色，链接只加可点区域。
    let target = if note_links {
        ui.dictionary
            .note_named(&text)
            .map(|name| DictLink {
                kind: LinkKind::Note,
                target: name.to_string(),
            })
            .or_else(|| {
                let trimmed = text.trim();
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
fn task_id_at(text: &str, at: usize) -> Option<(usize, &str)> {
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
) {
    table.push_row();
    let rendered = render_table(ui, table, width);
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

fn render_table(ui: &UiState, table: TableBuild, width: usize) -> Vec<Vec<Span<'static>>> {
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
    use super::super::paint::wrap_spans_hanging;
    use super::*;
    use ratatui::style::Modifier;

    fn render(text: &str, width: usize) -> (Vec<String>, Vec<Vec<Span<'static>>>, UiState) {
        let ui = crate::client::tui::tests::sample();
        let rows = paint_body_rows(&ui, text, width);
        let plain = rows.iter().map(|line| line_plain(line)).collect();
        (plain, rows, ui)
    }

    fn paint_body_rows(ui: &UiState, text: &str, width: usize) -> Vec<Vec<Span<'static>>> {
        let base = Style::default().fg(ui.palette.self_corner);
        let mut rows = Vec::new();
        for line in paint_markdown(ui, text, base, width) {
            let spans = if line.spans.is_empty() {
                vec![Span::styled(String::new(), base)]
            } else {
                line.spans
            };
            rows.extend(wrap_spans_hanging(spans, width, line.hang));
        }
        rows
    }

    fn assert_items_on_separate_lines(lines: &[String], markers: &[&str]) {
        let mut found = vec![false; markers.len()];
        for line in lines {
            let mut hits = 0usize;
            for (index, marker) in markers.iter().enumerate() {
                if line_has_item(line, marker) {
                    hits += 1;
                    found[index] = true;
                }
            }
            assert!(
                hits <= 1,
                "多个 list item 粘在同一行：{line:?}\n全部行：{lines:?}"
            );
        }
        for (marker, ok) in markers.iter().zip(found.iter()) {
            assert!(*ok, "缺少独立成行的列表项 {marker:?}，实际：{lines:?}");
        }
    }

    fn line_has_item(line: &str, marker: &str) -> bool {
        let mut rest = line;
        while let Some(stripped) = rest.strip_prefix("│ ") {
            rest = stripped;
        }
        rest.starts_with(marker) || rest.trim_start().starts_with(marker)
    }

    #[test]
    fn markdown_formats_basic_blocks_and_inline() {
        let (lines, _, _) = render("# 标题\n- **重点** 与 `代码`\n> 引用", 120);
        assert!(lines.iter().any(|line| line == "标题"));
        assert!(lines
            .iter()
            .any(|line| line.contains("• 重点 与") && line.contains("代码")));
        assert!(lines.iter().any(|line| line.contains("│ 引用")));
    }

    #[test]
    fn markdown_headings_have_blank_lines_and_no_prefix_or_indent() {
        let (lines, _, _) = render("前文\n\n# 标题\n\n后文", 80);
        let heading = lines
            .iter()
            .position(|line| line == "标题")
            .expect("unindented heading");

        assert_eq!(lines[heading - 1], "");
        assert_eq!(lines[heading + 1], "");
    }

    #[test]
    fn markdown_headings_are_bold_without_underline() {
        for text in ["# 一级\n\n正文", "## 二级\n\n正文"] {
            let (_, rows, ui) = render(text, 80);
            let heading = rows
                .iter()
                .flatten()
                .find(|span| span.content.as_ref().contains("级"))
                .unwrap_or_else(|| panic!("heading span @ {text:?}"));
            assert_eq!(heading.style.fg, Some(ui.palette.summary), "{text:?}");
            assert!(
                heading.style.add_modifier.contains(Modifier::BOLD),
                "标题应加粗：{text:?}"
            );
            assert!(
                !heading.style.add_modifier.contains(Modifier::UNDERLINED),
                "标题不应带下划线：{text:?}"
            );
        }
    }

    #[test]
    fn markdown_lists_have_blank_lines_around_outer_list() {
        let (lines, _, _) = render("前文\n\n- 列表项\n\n后文", 80);
        let list_item = lines
            .iter()
            .position(|line| line == "• 列表项")
            .expect("list item");

        assert_eq!(lines[list_item - 1], "");
        assert_eq!(lines[list_item + 1], "");
    }

    #[test]
    fn markdown_lists_use_copilot_style_and_stay_on_own_lines() {
        let md =
            "- 第一项 **粗体** 与 `代码`\n- 第二项\n  - 嵌套甲\n  - 嵌套乙\n1. 序号一\n2. 序号二";
        let (lines, _, _) = render(md, 80);
        assert!(lines.iter().any(|line| line.starts_with("• 第一项")
            && line.contains("粗体")
            && line.contains("代码")));
        assert!(lines
            .iter()
            .any(|line| line.trim() == "• 第二项" || line.starts_with("• 第二项")));
        assert!(lines.iter().any(|line| line.starts_with("  - 嵌套甲")));
        assert!(lines.iter().any(|line| line.starts_with("  - 嵌套乙")));
        assert!(lines.iter().any(|line| line.starts_with("1. 序号一")));
        assert!(lines.iter().any(|line| line.starts_with("2. 序号二")));
        assert_items_on_separate_lines(
            &lines,
            &[
                "• 第一项",
                "• 第二项",
                "  - 嵌套甲",
                "  - 嵌套乙",
                "1. 序号一",
                "2. 序号二",
            ],
        );
    }

    #[test]
    fn markdown_list_items_each_start_a_new_line_in_tight_loose_and_after_paragraph() {
        let tight = "前言段落\n- 甲\n- 乙";
        let (tight_lines, _, _) = render(tight, 80);
        assert!(tight_lines.iter().any(|line| line.contains("前言段落")));
        assert_items_on_separate_lines(&tight_lines, &["• 甲", "• 乙"]);
        assert!(
            tight_lines.iter().all(|line| !(line.contains("前言段落")
                && (line.contains("• 甲") || line.contains("• 乙")))),
            "列表项不应粘在段落后：{tight_lines:?}"
        );

        let loose = "- 松散甲\n\n- 松散乙";
        let (loose_lines, _, _) = render(loose, 80);
        assert_items_on_separate_lines(&loose_lines, &["• 松散甲", "• 松散乙"]);

        let nested = "- 父项\n  - 子项一\n  - 子项二\n- 下一项";
        let (nested_lines, _, _) = render(nested, 80);
        assert_items_on_separate_lines(
            &nested_lines,
            &["• 父项", "  - 子项一", "  - 子项二", "• 下一项"],
        );
    }

    #[test]
    fn markdown_wrapped_list_item_uses_hanging_indent() {
        let md = "- 这是一段很长的列表项用来检查悬挂缩进是否对齐到正文";
        let (lines, _, _) = render(md, 18);
        let first = lines
            .iter()
            .find(|line| line.starts_with("• "))
            .expect("bullet");
        assert!(first.starts_with("• "), "{first:?}");
        let continuations: Vec<&String> = lines
            .iter()
            .filter(|line| !line.starts_with("• ") && !line.trim().is_empty())
            .collect();
        assert!(!continuations.is_empty(), "长列表项应折行：{lines:?}");
        for line in continuations {
            assert!(
                line.starts_with("  "),
                "续行应对齐到正文：{line:?} / {lines:?}"
            );
            assert!(
                !line.trim_start().starts_with("• "),
                "续行不应再出现项目符号：{line:?}"
            );
        }
    }

    #[test]
    fn markdown_renders_cjk_tables_with_alignment() {
        let md = "| 名称 | 数量 | 备注 |\n| :--- | ---: | :---: |\n| 测试项 | 12 | hello |\n| hello | 3 | 中文 |";
        let (lines, _, _) = render(md, 48);
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with('┌') && line.contains('┬') && line.ends_with('┐')),
            "缺少表头上框：{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("名称")
                && line.contains("数量")
                && line.contains("备注")),
            "缺少表头：{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with('├') && line.contains('┼') && line.ends_with('┤')),
            "缺少表头分隔线：{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("测试项") && line.contains("12")),
            "缺少数据行：{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with('└') && line.contains('┴') && line.ends_with('┘')),
            "缺少表底框：{lines:?}"
        );

        let header = lines
            .iter()
            .find(|line| line.contains("数量"))
            .expect("header");
        let row = lines
            .iter()
            .find(|line| line.contains("测试项") && line.contains("12"))
            .expect("row");
        assert_eq!(
            display_end(header, "数量"),
            display_end(row, "12"),
            "数量列应右对齐：\n{header}\n{row}"
        );
        let hello = lines
            .iter()
            .find(|line| line.contains("hello") && line.contains("测试项"))
            .expect("hello cell");
        let remark_mid = display_start(header, "备注") + UnicodeWidthStr::width("备注") / 2;
        let hello_mid = display_start(hello, "hello") + UnicodeWidthStr::width("hello") / 2;
        assert!(
            remark_mid.abs_diff(hello_mid) <= 1,
            "备注列应居中：\n{header}\n{hello}"
        );
    }

    fn display_start(line: &str, needle: &str) -> usize {
        let at = line.find(needle).expect(needle);
        UnicodeWidthStr::width(&line[..at])
    }

    fn display_end(line: &str, needle: &str) -> usize {
        let at = line.find(needle).expect(needle);
        UnicodeWidthStr::width(&line[..at]) + UnicodeWidthStr::width(needle)
    }

    #[test]
    fn strip_emoji_removes_sequences_but_keeps_cjk_and_box_drawing() {
        assert_eq!(strip_emoji("你好，世界。", true), "你好，世界。");
        assert_eq!(strip_emoji("• 项目", true), "• 项目");
        assert_eq!(strip_emoji("┌─┬─┐│└┴┘├┤", true), "┌─┬─┐│└┴┘├┤");
        assert_eq!(strip_emoji("合计 ∑ 为 12", true), "合计 ∑ 为 12");
        assert_eq!(strip_emoji("你好 😀 世界", true), "你好 世界");
        assert_eq!(strip_emoji("请看☺️这里", true), "请看这里");
        assert_eq!(strip_emoji("家庭👨‍👩‍👧", true), "家庭");
        assert_eq!(strip_emoji("🚩开始", true), "开始");
        assert_eq!(strip_emoji("按 1️⃣ 键", true), "按 键");
        assert_eq!(strip_emoji("走 🎉 吧", true), "走 吧");
    }

    #[test]
    fn markdown_filters_emoji_in_prose_and_preserves_code_indent() {
        let md = "哈哈🎉 完成\n\n```\n  let a = 1\n    let b = 2\n```";
        let (lines, _, _) = render(md, 80);
        assert!(lines
            .iter()
            .any(|line| line.contains("哈哈 完成") || line.contains("哈哈完成")));
        assert!(lines.iter().all(|line| !line.contains('🎉')), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.starts_with("  let a = 1")),
            "代码缩进被破坏：{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("    let b = 2")),
            "代码缩进被破坏：{lines:?}"
        );
    }

    #[test]
    fn markdown_inline_code_uses_soft_background() {
        let (lines, rows, ui) = render("请运行 `cargo test`", 80);
        assert!(
            lines.iter().any(|line| line.contains("cargo test")),
            "{lines:?}"
        );
        let code = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref().contains("cargo test"))
            .expect("inline code span");
        assert_eq!(code.style.fg, Some(ui.palette.summary));
        assert_eq!(code.style.bg, Some(ui.palette.code_bg));
        assert!(!matches!(ui.palette.code_bg, Color::Reset));
        let padded = rows.iter().flatten().any(|span| {
            span.style.bg == Some(ui.palette.code_bg)
                && (span.content.as_ref() == " "
                    || span.content.as_ref().starts_with(' ')
                    || span.content.as_ref().ends_with(' '))
        });
        assert!(padded, "行内代码应带淡色背景留白：{rows:?}");
        assert!(
            lines.iter().any(|line| line.contains(" cargo test ")),
            "行内代码应有左右留白：{lines:?}"
        );
    }

    #[test]
    fn markdown_preserves_mention_highlight_inside_bold() {
        let (_, rows, ui) = render("**@bob**", 120);
        let mention = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref() == "@bob")
            .expect("mention span");
        assert_eq!(mention.style.fg, Some(ui.palette.mention));
        assert!(mention.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn markdown_body_sits_between_system_gray_and_bold_white() {
        let ui = crate::client::tui::tests::sample();
        let base = Style::default().fg(ui.palette.body);
        let rows: Vec<Span<'static>> = paint_markdown(&ui, "正文 **重点** 与 @bob", base, 80)
            .into_iter()
            .flat_map(|line| line.spans)
            .collect();
        let plain = rows
            .iter()
            .find(|span| span.content.trim() == "正文")
            .expect("plain span");
        assert_eq!(plain.style.fg, Some(ui.palette.body), "正文应比纯白暗一档");
        let bold = rows
            .iter()
            .find(|span| span.content.as_ref() == "重点")
            .expect("bold span");
        assert_eq!(
            bold.style.fg,
            Some(ui.palette.self_corner),
            "加粗应升到纯白"
        );
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let mention = rows
            .iter()
            .find(|span| span.content.as_ref() == "@bob")
            .expect("mention span");
        assert_eq!(mention.style.fg, Some(ui.palette.mention), "提及颜色不被正文改写");
        // 三档必须真的分得开，否则压暗没有意义。
        assert_ne!(ui.palette.body, ui.palette.summary);
        assert_ne!(ui.palette.body, ui.palette.self_corner);
    }

    #[test]
    fn markdown_term_brackets_are_stripped_and_styled() {
        let (lines, rows, ui) = render("见【词条】这里", 80);
        assert!(
            lines.iter().any(|line| line == "见词条这里"),
            "括号应去掉：{lines:?}"
        );
        let term = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref() == "词条")
            .expect("term span");
        assert_eq!(
            term.style.fg,
            Some(ui.palette.self_corner),
            "词条不再改字色"
        );
        assert!(term.style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(rows
            .iter()
            .flatten()
            .all(|span| !span.content.as_ref().contains('【')
                && !span.content.as_ref().contains('】')));
    }

    #[test]
    fn markdown_term_inside_bold_keeps_bold() {
        let (_, rows, ui) = render("**【重点词条】**", 120);
        let term = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref() == "重点词条")
            .expect("term span");
        assert_eq!(
            term.style.fg,
            Some(ui.palette.self_corner),
            "词条不再改字色"
        );
        assert!(term.style.add_modifier.contains(Modifier::BOLD));
        assert!(term.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn markdown_term_invalid_markup_stays_plain() {
        let (lines, rows, ui) = render("未闭合【词条与空【】括号", 80);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("未闭合【词条与空【】括号")),
            "非法标记应原样显示：{lines:?}"
        );
        assert!(
            !rows
                .iter()
                .flatten()
                .any(|span| span.style.add_modifier.contains(Modifier::UNDERLINED)),
            "非法标记不应带下划线：{rows:?}"
        );
    }

    #[test]
    fn markdown_term_next_to_mention_both_styled() {
        let (lines, rows, ui) = render("看【词条】和 @bob 各占一个色", 80);
        assert!(
            lines.iter().any(|line| line == "看词条和 @bob 各占一个色"),
            "{lines:?}"
        );
        let term = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref() == "词条")
            .expect("term span");
        assert_eq!(term.style.fg, Some(ui.palette.self_corner));
        assert!(term.style.add_modifier.contains(Modifier::UNDERLINED));
        let mention = rows
            .iter()
            .flatten()
            .find(|span| span.content.as_ref() == "@bob")
            .expect("mention span");
        assert_eq!(mention.style.fg, Some(ui.palette.mention));
        assert!(!mention.style.add_modifier.contains(Modifier::UNDERLINED));
    }

    fn dict_table() -> &'static str {
        r#"
| 【词条】 | 定义 | 来源 | 登记日 | link |
|---|---|---|---|---|
| 【Magic AI】 | 产品线 | 官网 | 2026-11-29 | link: url:https://example.com/magic-ai |
| 【AI】 | 泛称 | 旧条 | 2026-11-29 | |
| 【rumi】 | 工作台 | 自述 | 2026-11-29 | url:https://example.com/rumi |
| 【追问】 | 同轮追问 | 笔记 | 2026-11-29 | link: note:P-followup-attach |
| 【AIDE】 | 开发智能体 | 官网 | 2026-11-29 | link: session:SES_demo |
| 【Inbox】 | 收件 tab | 对话 | 2026-11-29 | link: task:t-inbox |
"#
    }

    fn render_dict(text: &str, width: usize) -> (Vec<MdLine>, UiState) {
        let mut ui = crate::client::tui::tests::sample();
        ui.dictionary = super::super::dictionary::Dictionary::parse(dict_table());
        let base = Style::default().fg(ui.palette.self_corner);
        (paint_markdown(&ui, text, base, width), ui)
    }

    fn line_text(line: &MdLine) -> String {
        line_plain(&line.spans)
    }

    fn linked_spans(lines: &[MdLine]) -> Vec<(String, Option<DictLink>)> {
        lines
            .iter()
            .flat_map(|line| {
                line.spans
                    .iter()
                    .zip(line.links.iter())
                    .map(|(span, link)| (span.content.to_string(), link.clone()))
            })
            .collect()
    }

    fn link_of(lines: &[MdLine], text: &str) -> Option<DictLink> {
        linked_spans(lines)
            .into_iter()
            .find(|(content, _)| content == text)
            .and_then(|(_, link)| link)
    }

    #[test]
    fn bare_task_id_gets_a_task_link_and_dates_do_not() {
        let ui = note_ui(&[], true);
        let lines = render_notes(
            &ui,
            "收市卡 1a23fc527d1-5b3 与 `1a240d1b1e1-5f`，日期 2026-12-04 不是卡号",
        );
        assert_eq!(
            link_of(&lines, "1a23fc527d1-5b3"),
            Some(DictLink {
                kind: LinkKind::Task,
                target: "1a23fc527d1-5b3".into(),
            }),
            "正文裸写任务号可点"
        );
        assert_eq!(
            link_of(&lines, "1a240d1b1e1-5f"),
            Some(DictLink {
                kind: LinkKind::Task,
                target: "1a240d1b1e1-5f".into(),
            }),
            "反引号里的任务号同样可点"
        );
        assert!(link_of(&lines, "2026-12-04").is_none(), "日期不是任务号");
    }

    #[test]
    fn inline_links_off_keeps_task_ids_plain() {
        let ui = note_ui(&[], false);
        let lines = render_notes(&ui, "卡 1a23fc527d1-5b3 与 `1a240d1b1e1-5f`");
        assert!(linked_spans(&lines).iter().all(|(_, link)| link.is_none()));
    }

    fn note_ui(names: &[&str], note_links: bool) -> UiState {
        let mut ui = crate::client::tui::tests::sample();
        ui.dictionary = super::super::dictionary::Dictionary::parse(dict_table());
        ui.dictionary.set_note_names(names);
        ui.note_links = note_links;
        ui
    }

    fn render_notes(ui: &UiState, text: &str) -> Vec<MdLine> {
        let base = Style::default().fg(ui.palette.self_corner);
        paint_markdown_with(ui, text, base, 80, ui.note_links)
    }

    fn same_rows(left: &[MdLine], right: &[MdLine]) -> bool {
        left.len() == right.len()
            && left.iter().zip(right).all(|(a, b)| {
                a.hang == b.hang
                    && a.links == b.links
                    && a.spans.len() == b.spans.len()
                    && a.spans
                        .iter()
                        .zip(&b.spans)
                        .all(|(x, y)| x.content == y.content && x.style == y.style)
            })
    }

    #[test]
    fn backticked_note_name_gets_a_note_link() {
        let ui = note_ui(&["P-会话lane隔离"], true);
        let lines = render_notes(&ui, "开工前先读 `P-会话lane隔离`，再读 `P-不存在`");
        // 代码底色会加左右留白，比对文字时把留白折叠掉。
        let squashed: String = lines
            .iter()
            .map(|line| {
                line_text(line)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            squashed, "开工前先读 P-会话lane隔离 ，再读 P-不存在",
            "文字本身不变"
        );
        assert_eq!(
            link_of(&lines, "P-会话lane隔离"),
            Some(DictLink {
                kind: LinkKind::Note,
                target: "P-会话lane隔离".into(),
            })
        );
        assert_eq!(link_of(&lines, "P-不存在"), None, "未命中保持纯文本");
    }

    #[test]
    fn backticked_note_name_never_matches_prefix_or_partial() {
        let ui = note_ui(&["P-自助餐-S1"], true);
        for text in [
            "`P-自助餐`",
            "`自助餐-S1`",
            "`P-自助餐-S`",
            "`R-*.md`",
            "`P-自助餐-S1.md`",
        ] {
            let lines = render_notes(&ui, text);
            let want = if text == "`P-自助餐-S1.md`" {
                Some(DictLink {
                    kind: LinkKind::Note,
                    target: "P-自助餐-S1".into(),
                })
            } else {
                None
            };
            let got: Option<DictLink> = lines
                .iter()
                .flat_map(|line| line.links.clone())
                .flatten()
                .next();
            assert_eq!(got, want, "{text}");
        }
    }

    #[test]
    fn note_links_off_renders_exactly_as_before() {
        let text = "见 `P-会话lane隔离`、`P-不存在` 与【rumi】";
        let ui = note_ui(&["P-会话lane隔离"], false);
        let base = Style::default().fg(ui.palette.self_corner);
        let plain = paint_markdown(&ui, text, base, 80);
        let off = render_notes(&ui, text);
        assert!(same_rows(&plain, &off), "开关关着必须与今日渲染逐字节一致");
        assert_eq!(link_of(&off, "P-会话lane隔离"), None, "关着不挂笔记链接");
        assert_eq!(link_of(&off, "P-不存在"), None);
    }

    #[test]
    fn note_link_wins_over_term_link_inside_backticks() {
        // 篇名带 `#` 只能靠测试夹具造：验证同一段里反引号优先，不是靠真实篇名。
        let ui = note_ui(&["#rumi"], true);
        let lines = render_notes(&ui, "看 `#rumi` 与 #rumi");
        let code = lines
            .iter()
            .flat_map(|line| line.spans.iter().zip(line.links.iter()))
            .find(|(span, _)| span.content.as_ref() == "#rumi")
            .expect("code span");
        assert_eq!(
            code.1,
            &Some(DictLink {
                kind: LinkKind::Note,
                target: "#rumi".into(),
            }),
            "反引号里挂笔记链接"
        );
        assert!(
            code.0.style.add_modifier.contains(Modifier::UNDERLINED),
            "词条下划线照旧，两套机制共存"
        );
        let prose = lines
            .iter()
            .flat_map(|line| line.spans.iter().zip(line.links.iter()))
            .filter(|(span, _)| span.content.as_ref() == "#rumi")
            .last()
            .expect("prose span");
        assert!(
            matches!(prose.1.as_ref().map(|link| &link.kind), Some(LinkKind::Url)),
            "正文 #词条 的词条链接不受影响：{:?}",
            prose.1
        );
    }

    #[test]
    fn note_link_and_term_highlight_coexist_in_one_line() {
        let ui = note_ui(&["P-followup-attach"], true);
        let lines = render_notes(&ui, "【rumi】见 `P-followup-attach`");
        assert_eq!(
            link_of(&lines, "P-followup-attach"),
            Some(DictLink {
                kind: LinkKind::Note,
                target: "P-followup-attach".into(),
            })
        );
        assert_eq!(
            link_of(&lines, "rumi"),
            Some(DictLink {
                kind: LinkKind::Url,
                target: "https://example.com/rumi".into(),
            }),
            "【rumi】的词条链接原样保留"
        );
        let term = linked_spans(&lines)
            .into_iter()
            .find(|(content, _)| content == "rumi")
            .map(|(_, link)| link);
        assert!(term.is_some());
        assert!(
            lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.content.as_ref() == "rumi"
                    && span.style.add_modifier.contains(Modifier::UNDERLINED)),
            "裸词高亮仍在"
        );
    }

    #[test]
    fn markdown_url_link_is_carried_and_old_entries_stay_unlinked() {
        let (lines, ui) = render_dict("见【rumi】与【AI】", 80);
        assert!(
            lines.iter().any(|line| line_text(line) == "见rumi与AI"),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        let rumi = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref() == "rumi")
            .expect("rumi");
        assert!(rumi.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(rumi.style.fg, Some(ui.palette.self_corner));
        assert_eq!(
            link_of(&lines, "rumi"),
            Some(DictLink {
                kind: super::super::dictionary::LinkKind::Url,
                target: "https://example.com/rumi".into(),
            })
        );
        assert_eq!(link_of(&lines, "AI"), None, "无 link 的旧词条不应带出链接");
    }

    #[test]
    fn markdown_autolink_is_longest_first_and_ascii_bounded() {
        let (lines, ui) = render_dict("See Magic AI in rumi_task and rumi.", 80);
        assert!(
            lines
                .iter()
                .any(|line| line_text(line).contains("See Magic AI in rumi_task and rumi.")),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        let magic = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref() == "Magic AI")
            .expect("Magic AI span");
        assert!(magic.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(magic.style.fg, Some(ui.palette.self_corner));
        assert_eq!(
            link_of(&lines, "Magic AI"),
            Some(DictLink {
                kind: super::super::dictionary::LinkKind::Url,
                target: "https://example.com/magic-ai".into(),
            })
        );
        let rumi_task = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref().contains("rumi_task"));
        assert!(
            rumi_task.is_some_and(|span| !span.style.add_modifier.contains(Modifier::UNDERLINED)),
            "rumi 不应吃掉 rumi_task：{:?}",
            linked_spans(&lines)
        );
        assert_eq!(
            link_of(&lines, "rumi"),
            Some(DictLink {
                kind: super::super::dictionary::LinkKind::Url,
                target: "https://example.com/rumi".into(),
            })
        );
        assert!(
            !linked_spans(&lines)
                .iter()
                .any(|(text, link)| text.contains("rumi_task") && link.is_some()),
            "rumi_task 不应带出 rumi 的 link"
        );
        let _ = ui;
    }

    #[test]
    fn markdown_note_task_session_links_are_carried_without_action() {
        let (lines, ui) = render_dict("【追问】【AIDE】【Inbox】", 80);
        assert!(
            lines.iter().any(|line| line_text(line) == "追问AIDEInbox"),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        use super::super::dictionary::LinkKind;
        for (name, kind, target) in [
            ("追问", LinkKind::Note, "P-followup-attach"),
            ("AIDE", LinkKind::Session, "SES_demo"),
            ("Inbox", LinkKind::Task, "t-inbox"),
        ] {
            let span = lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .find(|span| span.content.as_ref() == name)
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(span.style.fg, Some(ui.palette.self_corner), "{name}");
            assert!(
                span.style.add_modifier.contains(Modifier::UNDERLINED),
                "{name} 应带下划线"
            );
            assert_eq!(
                link_of(&lines, name),
                Some(DictLink {
                    kind,
                    target: target.into(),
                }),
                "{name} 应带出解析后的 link，但不动作"
            );
        }
    }

    #[test]
    fn markdown_hash_term_is_styled_and_keeps_hash() {
        let (lines, ui) = render_dict("见 #rumi 与 #追问", 80);
        assert!(
            lines
                .iter()
                .any(|line| line_text(line).contains("见 #rumi 与 #追问")),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        let rumi = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref() == "#rumi")
            .expect("#rumi");
        assert!(rumi.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(rumi.style.fg, Some(ui.palette.self_corner));
        assert!(rumi.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(
            link_of(&lines, "#rumi"),
            Some(DictLink {
                kind: super::super::dictionary::LinkKind::Url,
                target: "https://example.com/rumi".into(),
            })
        );
        assert_eq!(
            link_of(&lines, "#追问"),
            Some(DictLink {
                kind: super::super::dictionary::LinkKind::Note,
                target: "P-followup-attach".into(),
            })
        );
    }

    #[test]
    fn markdown_hash_unknown_and_digits_stay_plain() {
        let (lines, ui) = render_dict("见 #不存在 和 #123 以及 #rumi_task", 80);
        let plain = lines.iter().map(line_text).collect::<Vec<_>>();
        assert!(
            plain.iter().any(|line| line.contains("#不存在")
                && line.contains("#123")
                && line.contains("#rumi_task")),
            "{plain:?}"
        );
        let marked: Vec<_> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.add_modifier.contains(Modifier::UNDERLINED))
            .map(|span| span.content.as_ref().to_string())
            .collect();
        assert!(
            marked.is_empty(),
            "未入典或边界不满足的 # 文本不应带下划线：{marked:?}"
        );
    }

    #[test]
    fn markdown_hash_picks_longest_term() {
        let (lines, ui) = render_dict("试用 #Magic AI 与 #AI", 80);
        let magic = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref() == "#Magic AI")
            .expect("#Magic AI");
        assert!(magic.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(magic.style.fg, Some(ui.palette.self_corner));
        let ai = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.as_ref() == "#AI")
            .expect("#AI");
        assert!(ai.style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(ai.style.fg, Some(ui.palette.self_corner));
        let _ = ui;
    }

    #[test]
    fn markdown_atx_heading_is_not_eaten_by_hash_term() {
        let (lines, ui) = render_dict("# 追问\n\n后文", 80);
        let texts: Vec<_> = lines.iter().map(line_text).collect();
        assert!(
            texts.iter().any(|line| line == "追问"),
            "行首 `# ` 应仍是标题：{texts:?}"
        );
        assert!(texts.iter().any(|line| line == "后文"), "{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|line| line.contains("# 追问") || line.contains("#追问")),
            "标题不应留下 # 标记：{texts:?}"
        );
        let _ = ui;
    }

    #[test]
    fn markdown_old_bracket_terms_remain_compatible() {
        let (lines, ui) = render_dict("见【rumi】和 #追问", 80);
        assert!(
            lines
                .iter()
                .any(|line| line_text(line).contains("见rumi和 #追问")),
            "{:?}",
            lines.iter().map(line_text).collect::<Vec<_>>()
        );
        assert!(lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.as_ref() == "rumi"
                && span.style.add_modifier.contains(Modifier::UNDERLINED)));
        assert!(lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.as_ref() == "#追问"
                && span.style.add_modifier.contains(Modifier::UNDERLINED)));
    }
}

#[cfg(test)]
mod note_link_tests {
    use super::super::dictionary::LinkKind;
    use super::*;

    fn links_of(lines: &[MdLine]) -> Vec<(String, Option<DictLink>)> {
        lines
            .iter()
            .flat_map(|line| {
                line.spans
                    .iter()
                    .zip(line.links.iter())
                    .map(|(span, link)| (span.content.to_string(), link.clone()))
            })
            .collect()
    }

    #[test]
    fn double_bracket_becomes_clickable_note_link() {
        let ui = crate::client::tui::tests::sample();
        let lines = paint_markdown(&ui, "见 [[P-会话lane隔离]] 一卡", Style::default(), 80);
        let found = links_of(&lines)
            .into_iter()
            .find(|(text, _)| text == "P-会话lane隔离")
            .expect("双链文字应渲染出来");
        assert_eq!(
            found.1,
            Some(DictLink {
                kind: LinkKind::Note,
                target: "P-会话lane隔离".into(),
            }),
            "双链要带出 note 链接，点击时才能跳"
        );
    }

    #[test]
    fn double_bracket_keeps_trailing_brackets_literal() {
        let lines = links_of(&paint_markdown(
            &crate::client::tui::tests::sample(),
            "[[P-x]]",
            Style::default(),
            80,
        ));
        let texts: String = lines.iter().map(|(text, _)| text.as_str()).collect();
        assert!(!texts.contains("]]"), "链接文字不该带上右括号");
    }

    #[test]
    fn empty_or_multiline_double_bracket_stays_plain_text() {
        for raw in ["[[ ]]", "[[a\nb]]"] {
            let lines = links_of(&paint_markdown(
                &crate::client::tui::tests::sample(),
                raw,
                Style::default(),
                80,
            ));
            assert!(
                lines.iter().all(|(_, link)| link.is_none()),
                "{raw} 不该被识别成链接"
            );
        }
    }
}
