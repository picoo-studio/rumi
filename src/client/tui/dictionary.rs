//! 词条库：解析 `notes/R-dictionary.md`，并按已定规则在正文里匹配。
//!
//! 表格在既有四列（词条 / 定义 / 来源 / 登记日）之后，可加一列可选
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
use std::time::SystemTime;

pub(super) const DICTIONARY_FILE: &str = "R-dictionary.md";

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
    loaded: Option<(PathBuf, Option<SystemTime>)>,
}

impl Dictionary {
    pub(super) fn parse(markdown: &str) -> Self {
        let mut entries = parse_entries(markdown);
        entries.sort_by(|a, b| {
            b.term
                .chars()
                .count()
                .cmp(&a.term.chars().count())
                .then_with(|| a.term.cmp(&b.term))
        });
        Self {
            entries,
            loaded: None,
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
                    && (typed.is_empty()
                        || starts_with_ignore_case(&entry.term, typed).is_some())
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

    /// 从 `at` 起最长匹配。纯 ASCII 词条要求前后都是词边界。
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

    pub(super) fn refresh_from_data_dir(&mut self, data: Option<&Path>) {
        let Some(dir) = data else {
            return;
        };
        self.refresh_from_path(&dir.join("notes").join(DICTIONARY_FILE));
    }

    fn refresh_from_path(&mut self, path: &Path) {
        let meta = fs::metadata(path).ok();
        let mtime = meta.as_ref().and_then(|meta| meta.modified().ok());
        if let Some((loaded, prev)) = &self.loaded {
            if loaded == path && *prev == mtime {
                return;
            }
        }
        let parsed = match fs::read_to_string(path) {
            Ok(text) => {
                let mut dict = Self::parse(&text);
                dict.loaded = Some((path.to_path_buf(), mtime));
                dict
            }
            Err(_) => Self {
                entries: Vec::new(),
                loaded: Some((path.to_path_buf(), mtime)),
            },
        };
        *self = parsed;
    }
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
