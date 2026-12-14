use std::path::Path;

use super::links::{parse_link, DictLink};
use crate::agent::rule_notes::split_frontmatter;

pub(crate) const ENTRY_PREFIX: &str = "R-";
pub(crate) const ENTRY_EXT: &str = ".md";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct DictEntry {
    pub term: String,
    pub definition: String,
    pub source: String,
    pub registered: String,
    pub link: Option<DictLink>,
}

/// 只有 frontmatter 明写 `entry: true` 的篇才算词条；规则篇与纯词条同一判据。
/// 定义优先取 `summary:`——规则篇的概念解释就写在那里，正文首段是职责行、口语化成不了定义。
pub(crate) fn entry_from_note(path: &Path, content: &str) -> Option<DictEntry> {
    let (fields, body) = split_frontmatter(content);
    if !fields.get("entry").is_some_and(|value| is_true(value)) {
        return None;
    }
    let term = term_from_path(path)?;
    let (body_definition, body_source, body_registered) = note_body_parts(body);
    let from_summary = fields
        .get("summary")
        .and_then(|raw| summary_definition(raw));
    let (definition, source, registered) = match from_summary {
        Some(definition) => (
            definition,
            "规则摘要".to_string(),
            fields
                .get("date")
                .map(|d| d.trim().to_string())
                .unwrap_or(body_registered),
        ),
        None => (body_definition, body_source, body_registered),
    };
    Some(DictEntry {
        term,
        definition,
        source,
        registered,
        link: fields.get("link").and_then(|raw| parse_link(raw)),
    })
}

/// 词条定义的长度上限：弹窗一行放得下，也逼 summary 第一分句就说清是什么。
const DEFINITION_MAX_CHARS: usize = 48;

/// summary 当定义：取第一个分句，再按字符数截断，超出加省略号。
fn summary_definition(raw: &str) -> Option<String> {
    let text = raw.trim().trim_start_matches('-').trim();
    if text.is_empty() {
        return None;
    }
    let head = text
        .split(['；', ';', '。'])
        .map(str::trim)
        .find(|part| !part.is_empty())
        .unwrap_or(text);
    Some(clamp_chars(head))
}

/// 定义／hint 的长度上限：按字符截断，末位换成省略号。
fn clamp_chars(text: &str) -> String {
    if text.chars().count() <= DEFINITION_MAX_CHARS {
        return text.to_string();
    }
    let mut out: String = text.chars().take(DEFINITION_MAX_CHARS - 1).collect();
    out.push('…');
    out
}

/// `#` 补全的 hint：frontmatter `summary` 第一分句优先，没有就回退正文首句，同样截断。
pub(crate) fn note_hint(content: &str) -> Option<String> {
    let (fields, body) = split_frontmatter(content);
    if let Some(hint) = fields
        .get("summary")
        .and_then(|raw| summary_definition(raw))
    {
        return Some(hint);
    }
    let (first_sentence, _, _) = note_body_parts(body);
    summary_definition(&first_sentence)
}

fn is_true(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "1"
    )
}

fn term_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix(ENTRY_PREFIX)?.strip_suffix(ENTRY_EXT)?;
    let term = strip_term_brackets(stem);
    (!term.is_empty()).then(|| term.to_string())
}

/// 正文第一句即定义；`来源：X · 日期` 行给出来源与登记日。
fn note_body_parts(body: &str) -> (String, String, String) {
    let mut definition = String::new();
    let mut source = String::new();
    let mut registered = String::new();
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let plain = line.trim_start_matches(['-', '*', '>']).trim();
        if let Some(rest) = plain
            .strip_prefix("来源：")
            .or_else(|| plain.strip_prefix("来源:"))
        {
            let (src, date) = match rest.split_once('·') {
                Some((src, date)) => (src, date),
                None => (rest, ""),
            };
            source = src.trim().to_string();
            registered = date.trim().to_string();
            continue;
        }
        if definition.is_empty() {
            definition = plain.to_string();
        }
    }
    (definition, source, registered)
}

pub(crate) fn parse_entries(markdown: &str) -> Vec<DictEntry> {
    let mut entries = Vec::new();
    let mut headers: Option<Vec<String>> = None;
    for raw in markdown.lines() {
        let line = raw.trim();
        if !line.starts_with('|') {
            headers = None;
            continue;
        }
        let cells = split_row(line);
        if cells.is_empty() {
            continue;
        }
        if is_separator_row(&cells) {
            continue;
        }
        if headers
            .as_ref()
            .is_none_or(|existing| existing.len() != cells.len() && looks_like_header(&cells))
            && looks_like_header(&cells)
        {
            headers = Some(cells);
            continue;
        }
        let Some(headers) = headers.as_ref() else {
            continue;
        };
        if let Some(entry) = entry_from_row(headers, &cells) {
            entries.push(entry);
        }
    }
    entries
}

fn looks_like_header(cells: &[String]) -> bool {
    cells.iter().any(|cell| {
        let lower = cell.to_ascii_lowercase();
        lower.contains("词条") || lower.contains("term") || lower.contains("术语")
    })
}

fn is_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let t = cell.trim();
            !t.is_empty() && t.chars().all(|ch| matches!(ch, '-' | ':' | '—'))
        })
}

fn split_row(line: &str) -> Vec<String> {
    let mut line = line.trim();
    if let Some(rest) = line.strip_prefix('|') {
        line = rest;
    }
    if let Some(rest) = line.strip_suffix('|') {
        line = rest;
    }
    line.split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn entry_from_row(headers: &[String], cells: &[String]) -> Option<DictEntry> {
    let term = strip_term_brackets(cell_by(headers, cells, &["词条", "term", "术语"])?);
    if term.is_empty() {
        return None;
    }
    Some(DictEntry {
        term: term.to_string(),
        definition: cell_by(headers, cells, &["定义", "definition", "释义"])
            .unwrap_or_default()
            .to_string(),
        source: cell_by(headers, cells, &["来源", "source"])
            .unwrap_or_default()
            .to_string(),
        registered: cell_by(headers, cells, &["登记日", "日期", "date", "registered"])
            .unwrap_or_default()
            .to_string(),
        link: cell_by(headers, cells, &["link", "链接"]).and_then(parse_link),
    })
}

fn cell_by<'a>(headers: &[String], cells: &'a [String], names: &[&str]) -> Option<&'a str> {
    headers.iter().enumerate().find_map(|(index, header)| {
        let header = header.trim().trim_matches('【').trim_matches('】');
        let lower = header.to_ascii_lowercase();
        names
            .iter()
            .any(|name| lower == *name || lower.contains(name))
            .then(|| cells.get(index).map(|cell| cell.as_str()))
            .flatten()
    })
}

pub(crate) fn strip_term_brackets(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix('【')
        .and_then(|inner| inner.strip_suffix('】'))
        .map(str::trim)
        .filter(|inner| !inner.is_empty())
        .unwrap_or(name)
}

fn is_ascii_term(term: &str) -> bool {
    !term.is_empty() && term.chars().all(|ch| ch.is_ascii())
}

/// ASCII 词边界：字母数字和下划线连续，避免 `rumi` 命中 `rumi_task`；
/// 句读（`.` `,`）不算词的一部分，所以 `rumi.` 仍可命中。
fn ascii_word_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn ascii_lead(text: &str, at: usize) -> bool {
    at == 0 || !ascii_word_cont(text[..at].chars().next_back().unwrap())
}

fn ascii_trail(text: &str, end: usize) -> bool {
    end >= text.len() || !ascii_word_cont(text[end..].chars().next().unwrap())
}

pub(crate) fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(|ch| ch.to_lowercase())
        .eq(b.chars().flat_map(|ch| ch.to_lowercase()))
}

pub(crate) fn starts_with_ignore_case(hay: &str, needle: &str) -> Option<usize> {
    let mut chars = hay.chars();
    let mut consumed = 0usize;
    for expected in needle.chars() {
        let got = chars.next()?;
        if !expected.to_lowercase().eq(got.to_lowercase()) {
            return None;
        }
        consumed += got.len_utf8();
    }
    Some(consumed)
}

pub(crate) fn marked_term_at(text: &str, at: usize) -> Option<(usize, &str)> {
    let body = text.get(at..)?.strip_prefix('【')?;
    let close = body.find('】')?;
    let name = &body[..close];
    if name.is_empty() || name.contains(['【', '】', '\n']) {
        return None;
    }
    Some((at + '【'.len_utf8() + close + '】'.len_utf8(), name))
}

/// 行首 ATX 标题不是 `#词条`。
pub(crate) fn hash_term_start(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    if !rest.starts_with('#') {
        return None;
    }
    if at == 0 || text[..at].ends_with('\n') {
        let hashes = rest.bytes().take_while(|&ch| ch == b'#').count();
        if hashes <= 6
            && rest[hashes..]
                .chars()
                .next()
                .is_none_or(|ch| matches!(ch, ' ' | '\t'))
        {
            return None;
        }
    }
    Some(at + 1)
}

pub(crate) fn match_at<'a>(
    entries: &'a [DictEntry],
    text: &str,
    at: usize,
) -> Option<(usize, &'a DictEntry)> {
    if at >= text.len() || !text.is_char_boundary(at) {
        return None;
    }
    for entry in entries {
        if entry.term.is_empty() {
            continue;
        }
        let Some(consumed) = starts_with_ignore_case(&text[at..], &entry.term) else {
            continue;
        };
        let end = at + consumed;
        if is_ascii_term(&entry.term) && (!ascii_lead(text, at) || !ascii_trail(text, end)) {
            continue;
        }
        return Some((end, entry));
    }
    None
}
