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
pub(super) const ENTRY_PREFIX: &str = "R-";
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

/// `#` 补全的一条候选：插入用的篇名（或词条名）、hint、来源时间。
/// 不带顺序——排序只在 `completion::hash_hits` 里按 mtime 做一次。
#[derive(Debug, Clone)]
pub(super) struct Completion<'a> {
    pub name: &'a str,
    pub hint: &'a str,
    pub mtime: Option<SystemTime>,
}

/// 笔记篇名索引里的一条：篇名（去 `.md`）、`#` 补全的 hint、文件 mtime。
/// hint 取 frontmatter `summary` 第一分句，缺了回退正文首句；mtime 用来把近改的排前面。
#[derive(Debug, Clone)]
pub(super) struct NoteName {
    pub name: String,
    pub hint: Option<String>,
    pub mtime: Option<SystemTime>,
}

/// `#` 补全认的前缀：规则篇、进行中的事、活动记录。
/// 只为补全与 hint 存在，**不入词条库**——`entries` 参与 `match_at`，入典会改正文高亮。
pub(super) const HASH_PREFIXES: &[&str] = &["R-", "P-", "A-"];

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
/// 笔记名索引：签名 + 篇名（去 `.md`）与 `#` 补全用的 hint、mtime。
type NoteNameCache = (NoteSign, Vec<NoteName>);

impl Dictionary {
    /// 内容指纹：词条库变了，正文的缓存段落就要重算。
    pub(super) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.entries.hash(&mut hasher);
        hasher.finish()
    }

    /// `#` 补全第一路：词条库按词条名前缀过滤（忽略大小写），空前缀返回全部。
    /// 顺序不在这里定——补全要按笔记 mtime 排，见 `completion::hash_hits`。
    /// 词条时间按 `R-<词条>.md` 从笔记签名回查；表行没有对应篇，一律 `None`。
    pub(super) fn entry_completions(&self, typed: &str) -> Vec<Completion<'_>> {
        self.entries
            .iter()
            .filter(|entry| {
                !entry.term.is_empty()
                    && (typed.is_empty() || starts_with_ignore_case(&entry.term, typed).is_some())
            })
            .map(|entry| Completion {
                name: &entry.term,
                hint: &entry.definition,
                mtime: self.note_mtime(&note_file_name(&entry.term)),
            })
            .collect()
    }

    /// `#` 补全第二路：给定前缀的笔记篇名，`typed` 为空给全部，忽略大小写。
    /// 只读篇名索引，**不写入 `entries`**：P-／A- 不进词条库，正文高亮语义不变。
    pub(super) fn note_completions(&self, typed: &str, prefixes: &[&str]) -> Vec<Completion<'_>> {
        let Some((_, names)) = self.note_names.as_ref() else {
            return Vec::new();
        };
        names
            .iter()
            .filter(|note| {
                !note.name.is_empty()
                    && prefixes
                        .iter()
                        .any(|prefix| starts_with_ignore_case(&note.name, prefix).is_some())
                    && (typed.is_empty() || starts_with_ignore_case(&note.name, typed).is_some())
            })
            .map(|note| Completion {
                name: &note.name,
                hint: note.hint.as_deref().unwrap_or(""),
                mtime: note.mtime,
            })
            .collect()
    }

    /// 篇名对回笔记签名里的 mtime；不在索引里（表行、已删篇）为 `None`。
    fn note_mtime(&self, file_name: &str) -> Option<SystemTime> {
        let (sign, _) = self.note_names.as_ref()?;
        sign.iter()
            .find(|(path, _, _)| path.file_name().and_then(|name| name.to_str()) == Some(file_name))
            .and_then(|(_, mtime, _)| *mtime)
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
            .find(|note| note.name == stem)
            .map(|note| note.name.as_str())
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
        for note in names {
            let name = note.name.as_str();
            if name.is_empty() || !text[at..].starts_with(name) {
                continue;
            }
            let end = at + name.len();
            if text[end..].chars().next().is_some_and(is_name_char) {
                continue;
            }
            if best.is_none_or(|(best_end, _)| end > best_end) {
                best = Some((end, name));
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
            .filter_map(|(path, mtime, _)| {
                let name = path.file_stem()?.to_string_lossy().into_owned();
                // 只有 `#` 补全会列到的篇才读正文取 hint；`Archive-*` 等只留篇名。
                let wanted = HASH_PREFIXES
                    .iter()
                    .any(|prefix| starts_with_ignore_case(&name, prefix).is_some());
                let hint = if wanted {
                    fs::read_to_string(path)
                        .ok()
                        .and_then(|text| note_hint(&text))
                } else {
                    None
                };
                Some(NoteName {
                    name,
                    hint,
                    mtime: *mtime,
                })
            })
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

/// 词条名对应的笔记篇名（带 `.md`）：词条只有在 `R-<词条>.md` 里才有自己的 mtime。
fn note_file_name(term: &str) -> String {
    format!("{ENTRY_PREFIX}{term}{ENTRY_EXT}")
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
fn note_hint(content: &str) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    /// 钉死的口径时间：排序类断言不信真实时钟。
    const BASE_SECS: u64 = 1_700_000_000;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rumi-dict-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// 写一篇笔记并把 mtime 钉在 `BASE_SECS + secs`。
    fn note(dir: &Path, name: &str, content: &str, secs: u64) {
        let path = dir.join(format!("{name}{ENTRY_EXT}"));
        fs::write(&path, content).expect("write note");
        let file = fs::File::options()
            .write(true)
            .open(&path)
            .expect("open note");
        file.set_modified(UNIX_EPOCH + Duration::from_secs(BASE_SECS + secs))
            .expect("set mtime");
    }

    fn refreshed(dir: &Path) -> Dictionary {
        let mut dict = Dictionary::default();
        dict.refresh_from_notes_dir(dir, true);
        dict
    }

    /// `#P-` 的 hint 是 frontmatter `summary` 第一分句，不是正文首句。
    #[test]
    fn p_note_hint_is_summary_first_clause() {
        let dir = temp_dir("p-hint");
        note(
            &dir,
            "P-决策板",
            "---\nsummary: 唯一决策入口：待拍板 3 项；合并冻结到 S7 完成\ndate: 2026-12-04\n---\n\n# 决策板\n\n正文首句不该被选。\n",
            10,
        );
        let dict = refreshed(&dir);
        let found = dict.note_completions("P-", HASH_PREFIXES);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "P-决策板");
        assert_eq!(found[0].hint, "唯一决策入口：待拍板 3 项");
        assert_eq!(
            found[0].mtime,
            Some(UNIX_EPOCH + Duration::from_secs(BASE_SECS + 10))
        );
    }

    /// 没有 summary 时 hint 回退正文首句，一样取第一分句。
    #[test]
    fn note_without_summary_falls_back_to_body_sentence() {
        let dir = temp_dir("body-hint");
        note(
            &dir,
            "P-无摘要",
            "---\ndate: 2026-12-01\n---\n\n# 标题\n\n正文首句在这里；第二句不取。\n",
            0,
        );
        let dict = refreshed(&dir);
        let found = dict.note_completions("P-", HASH_PREFIXES);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].hint, "正文首句在这里");
    }

    /// 只认 R-／P-／A- 三个前缀；前缀过滤忽略大小写；零篇为空不报错；
    /// 不在补全范围的篇（`Archive-*`）仍能被整名链接。
    #[test]
    fn hash_prefixes_only_and_case_insensitive() {
        let dir = temp_dir("prefixes");
        note(
            &dir,
            "P-一件事",
            "---\nsummary: 一件进行中的事\n---\n\n正文\n",
            0,
        );
        note(
            &dir,
            "Archive-旧账",
            "---\nsummary: 归档篇不该入列\n---\n\n正文\n",
            0,
        );
        let dict = refreshed(&dir);
        let names: Vec<&str> = dict
            .note_completions("", HASH_PREFIXES)
            .iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, vec!["P-一件事"]);
        assert_eq!(
            dict.note_completions("p-", HASH_PREFIXES).len(),
            1,
            "前缀过滤忽略大小写"
        );
        assert!(
            dict.note_completions("A-", HASH_PREFIXES).is_empty(),
            "`#A-` 零篇时为空"
        );
        assert!(
            dict.note_named("Archive-旧账").is_some(),
            "补全范围外的篇仍可整名链接"
        );
    }

    /// P-／A- 篇只进补全，不进 `entries`：`match_at` 与 `lookup` 语义不变。
    #[test]
    fn p_and_a_notes_stay_out_of_entries() {
        let dir = temp_dir("not-entries");
        note(
            &dir,
            "P-一件事",
            "---\nsummary: 一件进行中的事\n---\n\n正文\n",
            0,
        );
        note(
            &dir,
            "A-一次记录",
            "---\nsummary: 一次活动记录\n---\n\n正文\n",
            0,
        );
        note(
            &dir,
            "R-规则甲",
            "---\nentry: true\nsummary: 规则甲。\n---\n\n正文\n",
            0,
        );
        let dict = refreshed(&dir);
        assert_eq!(dict.entries.len(), 1, "只有 entry: true 的 R- 篇入典");
        assert_eq!(dict.entries[0].term, "规则甲");
        assert!(dict.match_at("P-一件事", 0).is_none(), "P- 篇不进 match_at");
        assert!(
            dict.match_at("A-一次记录", 0).is_none(),
            "A- 篇不进 match_at"
        );
        assert!(dict.lookup("A-一次记录").is_none());
    }

    /// 篇名索引换结构后，`note_at` 仍是「最长优先」。
    #[test]
    fn note_at_still_takes_the_longest_name() {
        let dir = temp_dir("longest");
        note(&dir, "P-决策板", "---\nsummary: 决策板\n---\n\n正文\n", 0);
        note(
            &dir,
            "P-决策板-已代决",
            "---\nsummary: 已代决\n---\n\n正文\n",
            0,
        );
        let dict = refreshed(&dir);
        let text = "见 P-决策板-已代决 与 P-决策板。";
        let at = text.find("P-决策板").expect("命中位置");
        assert_eq!(
            dict.note_at(text, at),
            Some((at + "P-决策板-已代决".len(), "P-决策板-已代决"))
        );
    }

    /// 词条时间从笔记签名回查；表行没有对应篇，一律 `None`。
    #[test]
    fn entry_completion_time_comes_from_note_signature() {
        let dir = temp_dir("entry-time");
        note(
            &dir,
            "R-规则甲",
            "---\nentry: true\nsummary: 规则甲。\n---\n\n正文\n",
            30,
        );
        note(
            &dir,
            "R-dictionary",
            "| 词条 | 定义 | 来源 | 登记日 |\n| --- | --- | --- | --- |\n| 表行词 | 表里的定义 | 手册 | 2026-12-01 |\n",
            0,
        );
        let dict = refreshed(&dir);
        let found = dict.entry_completions("");
        let mtime = |name: &str| {
            found
                .iter()
                .find(|item| item.name == name)
                .and_then(|item| item.mtime)
        };
        assert_eq!(
            mtime("规则甲"),
            Some(UNIX_EPOCH + Duration::from_secs(BASE_SECS + 30))
        );
        assert_eq!(mtime("表行词"), None, "表行没有独立 mtime");
    }
}
