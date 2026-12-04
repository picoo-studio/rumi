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
    pub(super) fn parse(markdown: &str) -> Self {
        Self {
            entries: finish_entries(parse_entries(markdown)),
            ..Self::default()
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 内容指纹：词条库变了，正文的缓存段落就要重算。
    pub(super) fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.entries.hash(&mut hasher);
        hasher.finish()
    }

    pub(super) fn entries(&self) -> &[DictEntry] {
        &self.entries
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

    /// 单测用：直接塞一份篇名索引，省得铺一个笔记目录。
    #[cfg(test)]
    pub(super) fn set_note_names(&mut self, names: &[&str]) {
        self.note_names = Some((
            Vec::new(),
            names.iter().map(|name| (*name).to_string()).collect(),
        ));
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

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = r#"
# 词条库（dictionary）

| 【词条】 | 定义 | 来源 | 登记日 | link |
|---|---|---|---|---|
| 【Magic AI】 | 产品线 | 官网 | 2026-11-29 | link: url:https://example.com/magic-ai |
| 【AI】 | 泛称 | 旧条 | 2026-11-29 | |
| 【rumi】 | 工作台 | 自述 | 2026-11-29 | url:https://example.com/rumi |
| 【追问】 | 同轮追问 | 笔记 | 2026-11-29 | link: note:P-followup-attach |
| 【AIDE】 | 开发智能体 | 官网 | 2026-11-29 | link: session:SES_demo |
| 【Inbox】 | 收件 tab | 对话 | 2026-11-29 | link: task:t-inbox |
"#;

    fn dict() -> Dictionary {
        Dictionary::parse(TABLE)
    }

    #[test]
    fn old_rows_without_link_column_stay_compatible() {
        let dict = Dictionary::parse(
            r#"
| 【词条】 | 定义 | 来源 | 登记日 |
|---|---|---|---|
| 【TUI】 | 终端界面 | wiki | 2026-11-29 |
| 【MCP】 | 协议 | wiki | 2026-11-29 |
"#,
        );
        let tui = dict.lookup("TUI").expect("TUI");
        assert_eq!(tui.definition, "终端界面");
        assert!(tui.link.is_none());
        assert!(dict.lookup("【mcp】").is_some());
    }

    #[test]
    fn parses_optional_link_kinds_without_acting() {
        let dict = dict();
        let magic = dict.lookup("magic ai").expect("Magic AI");
        assert_eq!(
            magic.link,
            Some(DictLink {
                kind: LinkKind::Url,
                target: "https://example.com/magic-ai".into(),
            })
        );

        let rumi = dict.lookup("【RUMI】").expect("rumi");
        assert_eq!(
            rumi.link,
            Some(DictLink {
                kind: LinkKind::Url,
                target: "https://example.com/rumi".into(),
            })
        );

        let note = dict.lookup("追问").expect("追问");
        assert!(matches!(
            note.link.as_ref().map(|link| &link.kind),
            Some(LinkKind::Note)
        ));
        assert_eq!(note.link.as_ref().unwrap().target, "P-followup-attach");

        let session = dict.lookup("aide").expect("AIDE");
        assert!(matches!(
            session.link.as_ref().map(|link| &link.kind),
            Some(LinkKind::Session)
        ));
        assert_eq!(session.link.as_ref().unwrap().target, "SES_demo");

        let task = dict.lookup("Inbox").expect("Inbox");
        assert!(matches!(
            task.link.as_ref().map(|link| &link.kind),
            Some(LinkKind::Task)
        ));
        assert_eq!(task.link.as_ref().unwrap().target, "t-inbox");
    }

    #[test]
    fn cmd_is_parsed_but_not_acted_on() {
        let dict = Dictionary::parse(
            r#"
| 词条 | 定义 | 来源 | 登记日 | link |
|---|---|---|---|---|
| src | 目录 | 本地 | 2026-11-30 | link: cmd:open -a Cursor src |
"#,
        );
        let entry = dict.lookup("src").expect("src");
        assert!(matches!(
            entry.link.as_ref().map(|link| &link.kind),
            Some(LinkKind::Cmd)
        ));
        assert_eq!(entry.link.as_ref().unwrap().target, "open -a Cursor src");
    }

    #[test]
    fn longest_match_wins_over_shorter_ascii_term() {
        let dict = dict();
        let text = "See Magic AI and AI here";
        let at = text.find("Magic").unwrap();
        let (end, entry) = dict.match_at(text, at).expect("Magic AI");
        assert_eq!(entry.term, "Magic AI");
        assert_eq!(&text[at..end], "Magic AI");

        let ai_at = text.rfind("AI").unwrap();
        let (end, entry) = dict.match_at(text, ai_at).expect("AI");
        assert_eq!(entry.term, "AI");
        assert_eq!(&text[ai_at..end], "AI");
    }

    #[test]
    fn ascii_terms_use_word_boundaries() {
        let dict = dict();
        assert!(dict.match_at("rumi_task", 0).is_none());
        assert!(dict.match_at("arumi", 1).is_none());
        let (end, entry) = dict.match_at("use rumi today", 4).expect("rumi");
        assert_eq!(entry.term, "rumi");
        assert_eq!(end, 8);
    }

    #[test]
    fn cjk_terms_match_without_ascii_boundaries() {
        let dict = dict();
        let text = "支持同轮追问机制";
        let at = text.find("追问").unwrap();
        let (end, entry) = dict.match_at(text, at).expect("追问");
        assert_eq!(entry.term, "追问");
        assert_eq!(&text[at..end], "追问");
        assert!(matches!(
            entry.link.as_ref().map(|link| &link.kind),
            Some(LinkKind::Note)
        ));
    }

    #[test]
    fn rejects_control_characters_in_link_targets() {
        assert!(parse_link("url:https://example.com/\u{0007}").is_none());
        assert!(parse_link("url:https://example.com/ok").is_some());
    }

    fn temp_notes(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("rumi-dict-{tag}-{stamp}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn fresh(dir: &Path) -> Dictionary {
        fresh_with(dir, false)
    }

    fn fresh_with(dir: &Path, note_names: bool) -> Dictionary {
        let mut dict = Dictionary::default();
        dict.refresh_from_notes_dir(dir, note_names);
        dict
    }

    fn rescanned(dir: &Path, mut dict: Dictionary) -> Dictionary {
        rescanned_with(dir, dict, false)
    }

    fn rescanned_with(dir: &Path, dict: Dictionary, note_names: bool) -> Dictionary {
        let mut dict = dict;
        dict.checked_at = None;
        dict.refresh_from_notes_dir(dir, note_names);
        dict
    }

    #[test]
    fn entry_notes_become_entries_and_unflagged_rules_stay_out() {
        let dir = temp_notes("entries");
        fs::write(
            dir.join("R-AIDE.md"),
            "---\nentry: true\n---\n# AIDE\n\n浏览器全栈生成多端应用\n\n来源：maxiot 官网 · 2026-11-29\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-Grok Bot.md"),
            "---\nentry: true\n---\n# Grok Bot\n\n个人助理型 agent\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-代码改动.md"),
            "---\nsummary: 代码改动六约\npriority: 36\n---\n# 代码改动六约\n\n正文\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-dictionary.md"),
            "# 词条库\n\n只有口径，没有表\n",
        )
        .unwrap();

        let dict = fresh(&dir);
        assert_eq!(dict.entries().len(), 2);
        let aide = dict.lookup("aide").expect("AIDE 由篇名得来");
        assert_eq!(aide.term, "AIDE");
        assert_eq!(aide.definition, "浏览器全栈生成多端应用");
        assert_eq!(aide.source, "maxiot 官网");
        assert_eq!(aide.registered, "2026-11-29");
        assert!(dict.lookup("Grok Bot").is_some());
        assert!(dict.lookup("代码改动").is_none());
    }

    #[test]
    fn rule_note_with_entry_uses_summary_as_definition() {
        let dir = temp_notes("rule-entry");
        fs::write(
            dir.join("R-决策边界.md"),
            "---\npriority: 50\nentry: true\nsummary: 判定链：禁止→越权→改形态→难回滚→自决；后续分句不进定义\ndate: 2026-12-04\n---\n# 决策边界\n\n- **管什么**：这条不该当定义\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-长摘要.md"),
            "---\nentry: true\nsummary: 一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十\ndate: 2026-12-04\n---\n# 长摘要\n\n正文\n",
        )
        .unwrap();
        let dict = fresh(&dir);
        let rule = dict.lookup("决策边界").expect("规则篇也是词条");
        assert_eq!(rule.definition, "判定链：禁止→越权→改形态→难回滚→自决");
        assert_eq!(rule.source, "规则摘要");
        assert_eq!(rule.registered, "2026-12-04");
        let long = dict.lookup("长摘要").expect("长摘要");
        assert_eq!(long.definition.chars().count(), 48);
        assert!(long.definition.ends_with('…'));
    }

    #[test]
    fn entry_flag_must_be_truthy() {
        let dir = temp_notes("flag");
        fs::write(
            dir.join("R-Nope.md"),
            "---\nentry: false\n---\n# Nope\n\n不算\n",
        )
        .unwrap();
        fs::write(dir.join("R-Plain.md"), "# Plain\n\n没有 frontmatter\n").unwrap();
        fs::write(dir.join("R-Yes.md"), "---\nentry: yes\n---\n# Yes\n\n算\n").unwrap();
        let dict = fresh(&dir);
        let terms: Vec<&str> = dict.entries().iter().map(|e| e.term.as_str()).collect();
        assert_eq!(terms, ["Yes"]);
    }

    #[test]
    fn note_entry_wins_over_table_row_with_same_term() {
        let dir = temp_notes("merge");
        fs::write(
            dir.join("R-dictionary.md"),
            "| 词条 | 定义 | 来源 | 登记日 |\n|---|---|---|---|\n| 【AIDE】 | 表里的旧定义 | 旧 | 2026-11-01 |\n| 【MCP】 | 协议 | wiki | 2026-11-02 |\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-AIDE.md"),
            "---\nentry: true\n---\n# AIDE\n\n篇里的新定义\n",
        )
        .unwrap();

        let dict = fresh(&dir);
        assert_eq!(dict.entries().len(), 2, "同名词条只留一条");
        assert_eq!(dict.lookup("AIDE").unwrap().definition, "篇里的新定义");
        assert_eq!(dict.lookup("MCP").unwrap().definition, "协议");
    }

    #[test]
    fn refresh_picks_up_new_and_edited_notes_but_not_every_frame() {
        let dir = temp_notes("refresh");
        fs::write(
            dir.join("R-TUI.md"),
            "---\nentry: true\n---\n# TUI\n\n第一版定义\n",
        )
        .unwrap();
        let mut dict = fresh(&dir);
        assert_eq!(dict.lookup("TUI").unwrap().definition, "第一版定义");

        fs::write(
            dir.join("R-TUI.md"),
            "---\nentry: true\n---\n# TUI\n\n改过的定义，长度也不同\n",
        )
        .unwrap();
        fs::write(
            dir.join("R-MCP.md"),
            "---\nentry: true\n---\n# MCP\n\n协议\n",
        )
        .unwrap();

        dict.refresh_from_notes_dir(&dir, false);
        assert_eq!(
            dict.lookup("TUI").unwrap().definition,
            "第一版定义",
            "节流窗口内不重扫"
        );

        let dict = rescanned(&dir, dict);
        assert_eq!(
            dict.lookup("TUI").unwrap().definition,
            "改过的定义，长度也不同"
        );
        assert_eq!(dict.entries().len(), 2);
    }

    #[test]
    fn deletion_drops_the_entry() {
        let dir = temp_notes("delete");
        fs::write(dir.join("R-A.md"), "---\nentry: true\n---\n# A\n\n甲\n").unwrap();
        fs::write(dir.join("R-B.md"), "---\nentry: true\n---\n# B\n\n乙\n").unwrap();
        let dict = fresh(&dir);
        assert_eq!(dict.entries().len(), 2);
        fs::remove_file(dir.join("R-B.md")).unwrap();
        let dict = rescanned(&dir, dict);
        assert_eq!(dict.entries().len(), 1);
        assert!(dict.lookup("B").is_none());
    }

    #[test]
    fn note_index_covers_every_markdown_not_only_entries() {
        let dir = temp_notes("note-names");
        fs::write(
            dir.join("R-词条.md"),
            "---\nentry: true\n---\n# 词条\n\n甲\n",
        )
        .unwrap();
        fs::write(dir.join("P-会话lane隔离.md"), "# 会话 lane\n\n正文\n").unwrap();
        fs::write(dir.join("Archive-旧事-2026-12-03.md"), "# 归档\n").unwrap();
        fs::write(dir.join("notes.json"), "{}").unwrap();
        let dict = fresh_with(&dir, true);
        assert_eq!(dict.note_named("P-会话lane隔离"), Some("P-会话lane隔离"));
        assert_eq!(dict.note_named("R-词条"), Some("R-词条"));
        assert_eq!(
            dict.note_named("Archive-旧事-2026-12-03"),
            Some("Archive-旧事-2026-12-03")
        );
        assert_eq!(
            dict.note_named("P-会话lane隔离.md"),
            Some("P-会话lane隔离"),
            "带 .md 的写法也认，返回的仍是篇名"
        );
        assert!(dict.note_named("notes.json").is_none(), "只认 .md");
        assert_eq!(
            dict.entries().len(),
            1,
            "篇名索引不扩 entry：entry: true 语义照旧"
        );
    }

    #[test]
    fn note_index_needs_whole_name_never_prefix_or_fuzzy() {
        let dir = temp_notes("note-prefix");
        fs::write(dir.join("P-自助餐-S1.md"), "# 自助餐\n").unwrap();
        let dict = fresh_with(&dir, true);
        assert_eq!(dict.note_named("P-自助餐-S1"), Some("P-自助餐-S1"));
        for miss in [
            "P-自助餐",
            "P-自助餐-S",
            "自助餐-S1",
            "P-*",
            "R-x.md",
            "P-自助餐-S1.csv",
        ] {
            assert!(dict.note_named(miss).is_none(), "{miss} 不该命中");
        }
    }

    #[test]
    fn note_index_is_off_by_default_and_refreshes_on_change() {
        let dir = temp_notes("note-switch");
        fs::write(dir.join("P-甲.md"), "# 甲\n").unwrap();
        let mut dict = fresh_with(&dir, false);
        assert!(dict.note_named("P-甲").is_none(), "开关关着不建索引");
        dict.checked_at = None;
        dict.refresh_from_notes_dir(&dir, true);
        assert_eq!(dict.note_named("P-甲"), Some("P-甲"));
        fs::write(dir.join("P-乙.md"), "# 乙\n").unwrap();
        let dict = rescanned_with(&dir, dict, true);
        assert_eq!(dict.note_named("P-乙"), Some("P-乙"), "新篇进索引");
    }

    #[test]
    fn note_at_matches_whole_names_and_takes_the_longest() {
        let mut dict = Dictionary::default();
        dict.set_note_names(&["P-甲", "P-甲-更长的篇名"]);
        let text = "见 P-甲-更长的篇名 与 P-甲。";
        let long = text.find("P-甲-更长").unwrap();
        assert_eq!(
            dict.note_at(text, long),
            Some((long + "P-甲-更长的篇名".len(), "P-甲-更长的篇名")),
            "最长优先"
        );
        let short = text.rfind("P-甲").unwrap();
        assert_eq!(
            dict.note_at(text, short),
            Some((short + "P-甲".len(), "P-甲"))
        );
        assert_eq!(dict.note_at("P-不存在", 0), None, "只认整名");
        assert_eq!(dict.note_at("xP-甲", 1), None, "词内不切分");
    }

    /// 拿真实笔记目录量一次笔记内引用：精确命中多少条代码片段。
    /// `cargo test --lib measure_real_note_links -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn measure_real_note_links() {
        let dir = crate::agent::tools::note::notes_dir();
        let mut dict = Dictionary::default();
        dict.refresh_from_notes_dir(&dir, true);
        let mut notes = 0usize;
        let mut spans = 0usize;
        let mut hits = 0usize;
        let mut targets = std::collections::BTreeSet::new();
        let Ok(read) = fs::read_dir(&dir) else {
            return;
        };
        for item in read.filter_map(Result::ok) {
            let name = item.file_name().to_string_lossy().into_owned();
            if !name.ends_with(ENTRY_EXT) {
                continue;
            }
            notes += 1;
            let Ok(body) = fs::read_to_string(item.path()) else {
                continue;
            };
            let mut in_fence = false;
            for line in body.lines() {
                if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
                    in_fence = !in_fence;
                    continue;
                }
                if in_fence {
                    continue;
                }
                let mut parts = line.split('`');
                parts.next();
                let mut inside = true;
                for part in parts {
                    if inside {
                        spans += 1;
                        if let Some(hit) = dict.note_named(part) {
                            hits += 1;
                            targets.insert(hit.to_string());
                        }
                    }
                    inside = !inside;
                }
            }
        }
        println!(
            "notes={notes} code_spans={spans} exact_hits={hits} distinct_targets={}",
            targets.len()
        );
    }

    /// 拿真实笔记目录量一次词条库：`cargo test --lib measure_real_dictionary -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn measure_real_dictionary() {
        let dir = crate::agent::tools::note::notes_dir();
        let mut dict = Dictionary::default();
        dict.refresh_from_notes_dir(&dir, false);
        println!(
            "notes={} entries={} empty={}",
            dir.display(),
            dict.entries().len(),
            dict.is_empty()
        );
        for entry in dict.entries().iter().take(5) {
            println!("{} | {} | {}", entry.term, entry.definition, entry.source);
        }
    }

    #[test]
    fn completions_list_all_and_filter_by_prefix() {
        let dict = Dictionary::parse(
            r#"
| 词条 | 定义 |
| --- | --- |
| 【银杏茶】 | 虚构茶饮 |
| 【星图仪】 | 虚构仪器 |
| 【北风草】 | 虚构植物 |
"#,
        );
        let all: Vec<_> = dict
            .completions("")
            .into_iter()
            .map(|entry| entry.term.as_str())
            .collect();
        assert_eq!(all, ["北风草", "星图仪", "银杏茶"]);
        let filtered: Vec<_> = dict
            .completions("星")
            .into_iter()
            .map(|entry| entry.term.as_str())
            .collect();
        assert_eq!(filtered, ["星图仪"]);
        let mixed = Dictionary::parse(
            r#"
| 词条 | 定义 |
| --- | --- |
| 【Nimbus Oak】 | 虚构乔木 |
| 【nimbus】 | 虚构云 |
"#,
        );
        let folded: Vec<_> = mixed
            .completions("nimb")
            .into_iter()
            .map(|entry| entry.term.as_str())
            .collect();
        assert_eq!(folded, ["Nimbus Oak", "nimbus"]);
    }
}
