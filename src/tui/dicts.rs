//! 术语库：一词一篇 `<词>.md`（正文一句话）。目录：`RUMI_DICTS_DIR` → `paths.dicts`，否则在 `~/.rumi` 下找
//! `**/dicts`（找不到就算没有词表）。
//! 对话记录里命中词条就给该词加下划线（不改前景色）并链到词条文件（点开走右侧面板）；
//! 按目录 mtime 惰性重载——渲染热路径只 stat 一次目录，不读文件。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(not(test))]
use std::sync::Mutex;
#[cfg(not(test))]
use std::time::{Duration, Instant, SystemTime};

#[derive(Default)]
pub(super) struct Table { terms: Vec<(String, Arc<str>)>, by_first: HashMap<char, Vec<usize>>, by_lower: HashMap<String, Arc<str>> }

impl Table {
    pub(super) fn is_empty(&self) -> bool { self.terms.is_empty() }

    /// `text[i..]` 起是否命中一个词条：长词优先、ASCII 词看边界、ASCII 大小写不敏感；返回（结束字节位, 词条文件路径）。
    pub(super) fn match_at(&self, text: &str, i: usize) -> Option<(usize, Arc<str>)> {
        let first = text[i..].chars().next()?;
        let bucket = self.by_first.get(&fold(first))?;
        let prev = text[..i].chars().next_back();
        for &k in bucket {
            let (term, path) = &self.terms[k];
            if term.chars().next().is_some_and(word_char) && prev.is_some_and(word_char) { continue; }
            let Some(end) = match_len(text, i, term) else { continue };
            if term.chars().last().is_some_and(word_char) && text[end..].chars().next().is_some_and(word_char) { continue; }
            return Some((end, path.clone()));
        }
        None
    }

    /// `【…】` 里写的词：整词相等才算命中（不分大小写）。
    pub(super) fn lookup(&self, name: &str) -> Option<Arc<str>> { self.by_lower.get(&name.trim().to_lowercase()).cloned() }
}

fn fold(c: char) -> char { if c.is_ascii() { c.to_ascii_lowercase() } else { c } }
fn word_char(c: char) -> bool { c.is_ascii_alphanumeric() || c == '_' }
fn eq_ci(a: char, b: char) -> bool { a == b || (a.is_ascii() && b.is_ascii() && a.eq_ignore_ascii_case(&b)) }

/// 词条在 `text[i..]` 占的字节数（ASCII 不分大小写，逐字符比）。
fn match_len(text: &str, i: usize, term: &str) -> Option<usize> {
    let mut it = text[i..].char_indices();
    let mut end = i;
    for tc in term.chars() {
        let (off, c) = it.next()?;
        if !eq_ci(c, tc) { return None; }
        end = i + off + c.len_utf8();
    }
    Some(end)
}

/// 词典目录：`RUMI_DICTS_DIR` → `paths.dicts` → 在 `~/.rumi` 下找 `dicts/`（`**/dicts`，含根）；找不到就是没有词表，不兜底。
#[cfg(not(test))]
fn dir() -> PathBuf {
    if let Some(explicit) = std::env::var_os("RUMI_DICTS_DIR") { return PathBuf::from(explicit) }
    if let Some(explicit) = crate::config::paths("dicts") { return explicit }
    let root = crate::data_dir().unwrap_or_else(|| PathBuf::from(".rumi"));
    find_dicts(&root, MAX_SCAN_DEPTH).unwrap_or_else(|| root.join("dicts"))
}

const MAX_SCAN_DEPTH: usize = 5;
/// 往下找 `dicts/`：深度 ≤ `depth`，跳过隐藏目录与运行态／构建目录，目录里至少要有一个 `.md`。
fn find_dicts(root: &Path, depth: usize) -> Option<PathBuf> {
    const SKIP: [&str; 12] = ["archive", "history", "cache", "logs", "rooms", "tmux", "inbox", "notify", "target", "node_modules", "worktrees", "__pycache__"];
    if depth == 0 { return None }
    let rd = std::fs::read_dir(root).ok()?;
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() { continue }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || SKIP.contains(&name.as_str()) { continue }
        if name == "dicts" && has_md(&path) { return Some(path) }
        subdirs.push(path);
    }
    subdirs.sort();
    subdirs.into_iter().find_map(|p| find_dicts(&p, depth - 1))
}

fn has_md(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| rd.filter_map(|e| e.ok()).any(|e| e.file_name().to_string_lossy().ends_with(".md")))
        .unwrap_or(false)
}

/// 读目录成表：`*.md` 的文件名（去 `.md`）即词条，跳过 `_`／`.` 开头；长词在前（同首字桶内最长优先）。
pub(super) fn load(d: &Path) -> Table {
    let mut terms: Vec<(String, Arc<str>)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.filter_map(|e| e.ok()) {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(['_', '.']) || !name.ends_with(".md") { continue; }
            let term = name[..name.len() - 3].trim().to_string();
            if term.is_empty() { continue; }
            terms.push((term, Arc::from(e.path().to_string_lossy().into_owned())));
        }
    }
    terms.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()).then_with(|| a.0.cmp(&b.0)));
    let mut by_first: HashMap<char, Vec<usize>> = HashMap::new();
    let mut by_lower: HashMap<String, Arc<str>> = HashMap::new();
    for (k, (term, path)) in terms.iter().enumerate() {
        if let Some(c) = term.chars().next() { by_first.entry(fold(c)).or_default().push(k); }
        by_lower.insert(term.to_lowercase(), path.clone());
    }
    Table { terms, by_first, by_lower }
}

#[cfg(not(test))]
struct Cached { stamp: Option<SystemTime>, table: Arc<Table>, checked: Instant }

#[cfg(not(test))]
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// 当前词表：目录 mtime 没变就复用缓存；0.5s 内只 stat 一次目录（流式逐帧渲染不反复打盘）。
#[cfg(not(test))]
pub(super) fn table() -> Arc<Table> {
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = g.as_ref() && c.checked.elapsed() < Duration::from_millis(500) { return c.table.clone(); }
    let d = dir();
    let stamp = std::fs::metadata(&d).and_then(|m| m.modified()).ok();
    let table = match g.as_ref() {
        Some(c) if c.stamp == stamp => c.table.clone(),
        _ => Arc::new(load(&d)),
    };
    *g = Some(Cached { stamp, table: table.clone(), checked: Instant::now() });
    table
}

/// 单测不碰真 `~/.rumi/dicts`：默认给空表（词条命中的渲染用 `load(tmp)` 直接构造的表测）。
#[cfg(test)]
pub(super) fn table() -> Arc<Table> { Arc::new(Table::default()) }

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rumi-dicts-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn terms_come_from_file_names_longest_first_with_word_boundaries() {
        let d = tmpdir("match");
        for n in ["判据", "判据台账", "rumi", "goal"] {
            std::fs::write(d.join(format!("{n}.md")), format!("# {n}\n\n一句话。\n")).unwrap();
        }
        std::fs::write(d.join("_index.md"), "索引不算是词条").unwrap();
        let t = load(&d);
        let m = |s: &str| t.match_at(s, 0).map(|(end, _)| s[..end].to_string());
        assert_eq!(m("判据台账：一"), Some("判据台账".into()), "长词优先");
        assert_eq!(m("判据要写原文"), Some("判据".into()));
        assert_eq!(m("rumi_task"), None, "ASCII 词按边界：不命中另一个词内部");
        assert_eq!(m("rumi 在"), Some("rumi".into()));
        assert_eq!(m("Goal 已定"), Some("Goal".into()), "ASCII 词不分大小写（原样切片）");
        assert_eq!(m("_index"), None, "索引文件不建词条");
        assert!(t.lookup("判据").is_some());
        assert!(t.lookup("没有这个词").is_none());
        let i = "先看判据".find("判据").unwrap();
        assert_eq!(t.match_at("先看判据", i).map(|(e, _)| &"先看判据"[..e]), Some("先看判据"), "从词条起点起才命中");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_dir_is_an_empty_table() {
        let t = load(&tmpdir("missing").join("ghost"));
        assert!(t.is_empty());
        assert_eq!(t.match_at("判据", 0), None);
    }

    #[test]
    fn dicts_dir_is_found_anywhere_under_root() {
        let root = tmpdir("scan");
        let want = root.join("executors").join("manas").join("dicts");
        std::fs::create_dir_all(&want).unwrap();
        std::fs::write(want.join("判据.md"), "一句话\n").unwrap();
        std::fs::create_dir_all(root.join("a").join("dicts")).unwrap();          // 空 dicts 不算
        let hidden = root.join(".hidden").join("dicts");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("判据.md"), "一句话\n").unwrap();              // 隐藏目录不扫
        assert_eq!(find_dicts(&root, MAX_SCAN_DEPTH), Some(want));
        let _ = std::fs::remove_dir_all(&root);
    }
}
