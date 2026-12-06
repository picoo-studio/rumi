//! 词条库：两个来源——`notes/R-<词条名>.md` 里 frontmatter 写 `entry: true` 的篇，
//! 以及 `notes/R-dictionary.md` 里的旧表格。一篇一词条是正路，表只为兼容旧数据。
//!
//! 篇形态：篇名去掉 `R-` 前缀即词条名；定义优先取 frontmatter `summary:`（规则篇的概念解释
//! 就写在 summary 里），没有 summary 才取正文第一句；`来源：X · 日期` 行给出来源与登记日。
//! 规则篇与纯词条一视同仁：名字就是词条，summary 就是解释，一个概念只留一篇。
//! 同名时篇优先，表格行只补篇里没有的词条。
//!
//! 表格形态（兼容）：既有四列（词条 / 定义 / 来源 / 登记日）之后，可加一列可选
//! `link: <kind>:<target>`。旧条目不带该列或该格为空，无需迁移。
//!
//! kind（本次只解析并带出，不动作、不做成可点）：
//! - `url:` 浏览器地址
//! - `note:` / `task:` / `session:` 应用内目标，仅留位
//! - `cmd:` 本次不实现，解析后同样不动作
//!
//! 匹配：忽略大小写、显式字符串、最长优先；纯 ASCII 词条加词边界。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::agent::rule_notes::split_frontmatter;

pub(super) const DICTIONARY_FILE: &str = "R-dictionary.md";
const ENTRY_PREFIX: &str = "R-";
const ENTRY_EXT: &str = ".md";
/// 绘制每帧都会调 refresh；词条目录按秒级节流，同一秒内的重绘不重复 stat。
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum LinkKind {
    Url,
    Note,
    Task,
    Session,
    Cmd,
    Other(String),
}

impl LinkKind {
    fn parse(kind: &str) -> Self {
        match kind {
            "url" => Self::Url,
            "note" => Self::Note,
            "task" => Self::Task,
            "session" => Self::Session,
            "cmd" => Self::Cmd,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DictLink {
    pub kind: LinkKind,
    pub target: String,
}

/// 笔记 frontmatter `links:` 里的一种登记，转成可点的词条链接。
///
/// 只认能落地的四类：note 跳篇、task 跳卡、url 开浏览器、aide 开会话页；
/// 其余 kind（pr、branch、llm 一类只是标记）忽略，不报错也不画死链。
pub(super) fn dict_link_from_frontmatter(kind: &str, target: &str) -> Option<DictLink> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let kind = match kind.trim().to_ascii_lowercase().as_str() {
        "note" => LinkKind::Note,
        "task" => LinkKind::Task,
        "url" => LinkKind::Url,
        "aide" | "session" => LinkKind::Session,
        _ => return None,
    };
    Some(DictLink {
        kind,
        target: target.to_string(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DictEntry {
    pub term: String,
    pub definition: String,
    pub source: String,
    pub registered: String,
    pub link: Option<DictLink>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Dictionary {
    entries: Vec<DictEntry>,
    /// 表格缓存：路径、mtime、解析结果。
    table: Option<(PathBuf, Option<SystemTime>, Vec<DictEntry>)>,
    /// 词条篇缓存：目录签名与解析结果。
    notes: Option<NoteCache>,
    /// 笔记名索引：全部 `.md` 的篇名（不只 `entry: true`），同样按签名缓存。
    note_names: Option<NoteNameCache>,
    /// 上次扫目录的时刻，用于节流。
    checked_at: Option<Instant>,
}

/// 词条篇的缓存签名：逐篇（路径、mtime、字节数）。任一变化就重读该目录。
type NoteSign = Vec<(PathBuf, Option<SystemTime>, u64)>;
type NoteCache = (NoteSign, Vec<DictEntry>);
/// 笔记名索引：签名 + 去 `.md` 的篇名，供反引号精确匹配。
type NoteNameCache = (NoteSign, Vec<String>);

impl Dictionary {
    /// 内容指纹：词条库变了，正文的缓存段落就要重算。
    pub(super) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.entries.hash(&mut hasher);
        hasher.finish()
    }

    /// `#` 补全：忽略大小写按词条名前缀过滤；空前缀返回全部，按词条名排序。
    pub(super) fn completions(&self, typed: &str) -> Vec<&DictEntry> {
        let mut found: Vec<&DictEntry> = self
            .entries
            .iter()
            .filter(|entry| {
                !entry.term.is_empty()
                    && (typed.is_empty() || starts_with_ignore_case(&entry.term, typed).is_some())
            })
            .collect();
        found.sort_by(|a, b| a.term.cmp(&b.term));
        found
    }

    pub(super) fn lookup(&self, name: &str) -> Option<&DictEntry> {
        let name = strip_term_brackets(name);
        self.entries
            .iter()
            .find(|entry| eq_ignore_case(&entry.term, name))
    }

    /// 反引号内容精确命中笔记全名时返回篇名（去 `.md`）。
    /// 只认整名：不做前缀、不做模糊，`R-*` 一类模板占位符一律不命中。
    pub(super) fn note_named(&self, text: &str) -> Option<&str> {
        let text = text.trim();
        let stem = text.strip_suffix(ENTRY_EXT).unwrap_or(text);
        if stem.is_empty() {
            return None;
        }
        let (_, names) = self.note_names.as_ref()?;
        names
            .iter()
            .find(|name| name.as_str() == stem)
            .map(String::as_str)
    }

    /// 正文里任意位置的笔记全名：从 `at` 起最长优先，两侧要求非词字符。
    /// 与 `note_named` 同为整名匹配，不做前缀与模糊；任务详情、笔记正文用它挂行内链接。
    pub(super) fn note_at(&self, text: &str, at: usize) -> Option<(usize, &str)> {
        if at >= text.len() || !text.is_char_boundary(at) {
            return None;
        }
        if text[..at].chars().next_back().is_some_and(is_name_char) {
            return None;
        }
        let (_, names) = self.note_names.as_ref()?;
        let mut best: Option<(usize, &str)> = None;
        for name in names {
            if name.is_empty() || !text[at..].starts_with(name.as_str()) {
                continue;
            }
            let end = at + name.len();
            if text[end..].chars().next().is_some_and(is_name_char) {
                continue;
            }
            if best.is_none_or(|(best_end, _)| end > best_end) {
                best = Some((end, name.as_str()));
            }
        }
        best
    }

    /// 从 `at` 起最长匹配。纯 ASCII 词条要求前后是词边界。
    pub(super) fn match_at(&self, text: &str, at: usize) -> Option<(usize, &DictEntry)> {
        if at >= text.len() || !text.is_char_boundary(at) {
            return None;
        }
        for entry in &self.entries {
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

    /// `note_names`：笔记内引用开关（`notes.inline_links`）开着才扫全量篇名——
    /// 关着连目录都不多读一次，渲染与行为都与今天逐字节一致。
    pub(super) fn refresh_from_data_dir(&mut self, data: Option<&Path>, note_names: bool) {
        let Some(dir) = data else {
            return;
        };
        self.refresh_from_notes_dir(&dir.join("notes"), note_names);
    }

    fn refresh_from_notes_dir(&mut self, notes_dir: &Path, note_names: bool) {
        if let Some(at) = self.checked_at {
            if at.elapsed() < SCAN_INTERVAL {
                return;
            }
        }
        self.checked_at = Some(Instant::now());
        self.refresh_table(&notes_dir.join(DICTIONARY_FILE));
        self.refresh_notes(notes_dir);
        if note_names {
            self.refresh_note_names(notes_dir);
        }
        self.rebuild();
    }

    fn refresh_table(&mut self, path: &Path) {
        let mtime = fs::metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        if let Some((cached_path, cached_mtime, _)) = &self.table {
            if cached_path == path && *cached_mtime == mtime {
                return;
            }
        }
        let parsed = fs::read_to_string(path)
            .map(|text| parse_entries(&text))
            .unwrap_or_default();
        self.table = Some((path.to_path_buf(), mtime, parsed));
    }

    fn refresh_notes(&mut self, dir: &Path) {
        let sign = scan_entry_files(dir);
        if let Some((cached, _)) = &self.notes {
            if *cached == sign {
                return;
            }
        }
        let parsed = sign
            .iter()
            .filter_map(|(path, _, _)| {
                fs::read_to_string(path)
                    .ok()
                    .and_then(|text| entry_from_note(path, &text))
            })
            .collect();
        self.notes = Some((sign, parsed));
    }

    /// 全量 `.md` 篇名：`.md` 一个不少，`entry: true` 与否跟词条无关。
    fn refresh_note_names(&mut self, dir: &Path) {
        let sign = scan_note_files(dir);
        if let Some((cached, _)) = &self.note_names {
            if *cached == sign {
                return;
            }
        }
        let names = sign
            .iter()
            .filter_map(|(path, _, _)| Some(path.file_stem()?.to_string_lossy().into_owned()))
            .collect();
        self.note_names = Some((sign, names));
    }

    fn rebuild(&mut self) {
        let mut all = Vec::new();
        if let Some((_, entries)) = &self.notes {
            all.extend(entries.iter().cloned());
        }
        if let Some((_, _, entries)) = &self.table {
            all.extend(entries.iter().cloned());
        }
        self.entries = finish_entries(all);
    }
}

/// 排序：长词条优先（最长匹配靠它），同长度按名字；同名（忽略大小写）只留先到的那个，
/// 词条篇排在表行前面，所以篇里的定义赢。
fn finish_entries(mut entries: Vec<DictEntry>) -> Vec<DictEntry> {
    entries.sort_by(|a, b| {
        b.term
            .chars()
            .count()
            .cmp(&a.term.chars().count())
            .then_with(|| a.term.cmp(&b.term))
    });
    let mut seen: Vec<String> = Vec::new();
    entries.retain(|entry| {
        let key = entry.term.to_lowercase();
        if seen.contains(&key) {
            return false;
        }
        seen.push(key);
        true
    });
    entries
}

fn scan_entry_files(dir: &Path) -> NoteSign {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: NoteSign = read
        .filter_map(Result::ok)
        .filter(|item| is_note_name(&item.file_name().to_string_lossy()))
        .filter_map(|item| {
            let meta = item.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((item.path(), meta.modified().ok(), meta.len()))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// 全量 `.md` 的文件签名：笔记内引用要认所有篇，不按 `R-` 前缀过滤。
fn scan_note_files(dir: &Path) -> NoteSign {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: NoteSign = read
        .filter_map(Result::ok)
        .filter(|item| item.file_name().to_string_lossy().ends_with(ENTRY_EXT))
        .filter_map(|item| {
            let meta = item.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((item.path(), meta.modified().ok(), meta.len()))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

fn is_note_name(name: &str) -> bool {
    name.starts_with(ENTRY_PREFIX)
        && name.ends_with(ENTRY_EXT)
        && name.len() > ENTRY_PREFIX.len() + ENTRY_EXT.len()
}

/// 只有 frontmatter 明写 `entry: true` 的篇才算词条；规则篇与纯词条同一判据。
/// 定义优先取 `summary:`——规则篇的概念解释就写在那里，正文首段是职责行、口语化成不了定义。
fn entry_from_note(path: &Path, content: &str) -> Option<DictEntry> {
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
    if head.chars().count() <= DEFINITION_MAX_CHARS {
        return Some(head.to_string());
    }
    let mut out: String = head.chars().take(DEFINITION_MAX_CHARS - 1).collect();
    out.push('…');
    Some(out)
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

fn parse_entries(markdown: &str) -> Vec<DictEntry> {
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

pub(super) fn parse_link(raw: &str) -> Option<DictLink> {
    let mut value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(rest) = value
        .strip_prefix("link:")
        .or_else(|| value.strip_prefix("Link:"))
        .or_else(|| value.strip_prefix("LINK:"))
    {
        value = rest.trim();
    }
    let (kind, target) = value.split_once(':')?;
    let kind = kind.trim().to_ascii_lowercase();
    let target = target.trim();
    if kind.is_empty() || target.is_empty() || target.chars().any(char::is_control) {
        return None;
    }
    Some(DictLink {
        kind: LinkKind::parse(&kind),
        target: target.to_string(),
    })
}

pub(super) fn strip_term_brackets(name: &str) -> &str {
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

fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.chars()
        .flat_map(|ch| ch.to_lowercase())
        .eq(b.chars().flat_map(|ch| ch.to_lowercase()))
}

fn starts_with_ignore_case(hay: &str, needle: &str) -> Option<usize> {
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

