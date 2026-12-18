//! 开场提示从磁盘现读规则笔记：注入哪些前缀、全文还是目录，由 `rumi.config.json`
//! 的 `rules.inject` 决定；节缺失或非法时整表回退内建缺省（覆盖升级前的 `R-` 全文行为）。

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::note_name;

const HEADER: &str = crate::prompts::system::RULE_NOTES_HEADER;
const HINT: &str = crate::prompts::system::RULE_NOTES_HINT;
const INDEX_HEADER: &str = crate::prompts::system::RULE_INDEX_HEADER;
const INDEX_HINT: &str = crate::prompts::system::RULE_INDEX_HINT;
const SUMMARY_MAX_CHARS: usize = 80;

/// 一条前缀的注入形态：全文进规则块，摘要进目录块。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inject {
    Full,
    Summary,
}

/// 内建缺省：`Rule-` 全文；`R-` 全文是升级前的旧前缀，保留回退，避免升级瞬间规则全空；
/// `A-` 只进目录。`P-`、`Archive-` 不在表内，永不注入。
const DEFAULT_INJECT: &[(&str, Inject)] = &[
    ("Rule-", Inject::Full),
    ("R-", Inject::Full),
    ("A-", Inject::Summary),
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InjectEntry {
    prefix: String,
    mode: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Full,
    Summary,
    Outline,
}

#[derive(Clone, Debug)]
pub(crate) struct RenderOpts {
    pub mode: Mode,
    pub lead_max_chars: usize,
    /// 执行器范围：只注入匹配的规则以及显式全局规则。
    pub scope: String,
}

/// 从当前笔记目录组装规则块；失败或没有可展示条目时返回空串。
pub(crate) fn preamble_block_with(notes: &Path, max_chars: usize, opts: &RenderOpts) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let rules = match collect_rules(notes, opts) {
        Some(rules) if !rules.is_empty() => rules,
        _ => return String::new(),
    };
    let (full, index): (Vec<RuleNote>, Vec<RuleNote>) = rules
        .into_iter()
        .partition(|note| note.kind == Inject::Full);
    // 顺序固定：frontmatter 的 `priority:` 越大越靠前，同值按名，保证同输入同输出。
    let rules_block = render_notes(&sorted(full), max_chars, opts);
    let index_block = render_index(&sorted(index), max_chars);
    match (rules_block.is_empty(), index_block.is_empty()) {
        (true, true) => String::new(),
        (false, true) => rules_block,
        (true, false) => index_block,
        (false, false) => format!("{rules_block}\n{index_block}"),
    }
}

/// 注入表：读 `{data}/rumi.config.json` 的 `rules.inject`（`notes` 的上一级就是数据目录）。
/// 节缺失用内建缺省；写了但非法则提示一次并整表回退缺省——宁可多注入，不把规则清空。
/// 显式写 `[]` 是用户主动关掉注入，照办。
fn inject_table(notes: &Path) -> Vec<(String, Inject)> {
    let Some(dir) = notes.parent() else {
        return default_inject_table();
    };
    let Some(section) = crate::config::section(dir, crate::config::RULES) else {
        return default_inject_table();
    };
    let Some(raw) = section.get("inject") else {
        return default_inject_table();
    };
    let entries = match serde_json::from_value::<Vec<InjectEntry>>(raw.clone()) {
        Ok(entries) => entries,
        Err(error) => {
            crate::config::warn_section_error(
                "rules",
                &format!("inject {error}；整表回退内建缺省"),
            );
            return default_inject_table();
        }
    };
    match parsed_inject_table(&entries) {
        Some(table) => table,
        None => {
            crate::config::warn_section_error(
                "rules",
                "inject 的 prefix 须形如 `Rule-`、mode 须是 full|summary 且前缀不重复；整表回退内建缺省",
            );
            default_inject_table()
        }
    }
}

fn default_inject_table() -> Vec<(String, Inject)> {
    DEFAULT_INJECT
        .iter()
        .map(|(prefix, kind)| ((*prefix).to_string(), *kind))
        .collect()
}

/// 逐条校验：前缀必须是「ASCII 字母＋`-`」（与 `note_name::prefix_badge` 同形），
/// mode 只认 full|summary，前缀不许重复。任一条不合格整表作废，不做半截生效。
fn parsed_inject_table(entries: &[InjectEntry]) -> Option<Vec<(String, Inject)>> {
    let mut out: Vec<(String, Inject)> = Vec::new();
    for entry in entries {
        let prefix = entry.prefix.trim();
        let head = prefix.strip_suffix('-')?;
        if head.is_empty() || !head.bytes().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        let kind = match entry.mode.trim().to_ascii_lowercase().as_str() {
            "full" => Inject::Full,
            "summary" => Inject::Summary,
            _ => return None,
        };
        if out
            .iter()
            .any(|(known, _)| known.eq_ignore_ascii_case(prefix))
        {
            return None;
        }
        out.push((prefix.to_string(), kind));
    }
    Some(out)
}

/// 命中的前缀决定注入形态；表里没有的前缀（`P-`、`Archive-` 等）一律不注入。
fn inject_kind(table: &[(String, Inject)], stem: &str) -> Option<Inject> {
    let badge = note_name::prefix_badge(stem)?;
    table
        .iter()
        .find(|(prefix, _)| {
            prefix
                .strip_suffix('-')
                .is_some_and(|head| head.eq_ignore_ascii_case(badge))
        })
        .map(|(_, kind)| *kind)
}

#[derive(Debug)]
struct Section {
    title: String,
    lead: String,
}

#[derive(Debug)]
struct RuleNote {
    name: String,
    summary: String,
    priority: i64,
    sections: Vec<Section>,
    body: String,
    kind: Inject,
}

fn collect_rules(notes: &Path, opts: &RenderOpts) -> Option<Vec<RuleNote>> {
    let entries = std::fs::read_dir(notes).ok()?;
    let table = inject_table(notes);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = note_name::stem(&name);
        let Some(kind) = inject_kind(&table, stem) else {
            continue;
        };
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let (fields, body) = split_frontmatter(&content);
        if is_retired_status(fields.get("status").map(String::as_str)) {
            continue;
        }
        if !scope_allows(stem, &fields, opts.scope.as_str()) {
            continue;
        }
        out.push(RuleNote {
            summary: if kind == Inject::Summary {
                index_summary(&fields)
            } else {
                rule_summary(&fields)
            },
            priority: priority_of(&fields),
            sections: if opts.mode == Mode::Outline {
                sections_of(body, opts.lead_max_chars)
            } else {
                Vec::new()
            },
            body: if opts.mode == Mode::Full {
                body.to_string()
            } else {
                String::new()
            },
            name: stem.to_string(),
            kind,
        });
    }
    Some(out)
}

/// 执行器范围：文件名 `R-<执行器>-<概念>` 给默认值，frontmatter `scope:` 覆盖它。
/// 显式 `global` 对所有执行器生效；其余规则必须命中至少一个执行器。
fn scope_allows(stem: &str, fields: &BTreeMap<String, String>, wanted: &str) -> bool {
    let own = note_scope(stem, fields);
    let wanted = scope_set(wanted);
    own.iter()
        .any(|one| one == "global" || wanted.contains(one))
}

/// `R-TUI-xxx` → `[tui]`；`scope: runner` 直接取字段，`scope: rumi,workerone` 取多值。
/// 都不是则返回空集（不自动注入）。前缀按注入表命中的那一段剥掉，`Rule-`／`A-` 同理。
fn note_scope(stem: &str, fields: &BTreeMap<String, String>) -> Vec<String> {
    if let Some(scope) = fields.get("scope") {
        let scope = scope_set(scope);
        if !scope.is_empty() {
            return scope;
        }
    }
    let rest = match note_name::prefix_badge(stem) {
        Some(badge) => &stem[badge.len() + note_name::PREFIX_SEP.len_utf8()..],
        None => stem,
    };
    match rest.split_once('-') {
        Some((tag, tail))
            if !tail.is_empty()
                && !tag.is_empty()
                && tag.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            vec![tag.to_ascii_lowercase()]
        }
        _ => Vec::new(),
    }
}

/// 逗号分隔的执行器名 → 集合，去空白、落小写、丢空项；仅空白即空集。
pub(crate) fn scope_set(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|one| one.trim().to_ascii_lowercase())
        .filter(|one| !one.is_empty())
        .collect()
}

/// 正文 `##` 章节即条目：标题照抄，首句取该节第一行。
fn sections_of(body: &str, lead_max: usize) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim_end();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            let title = rest.trim();
            // 只收「序号＋概念」式章节：来源、背景这类非判据段落不进开场。
            // 非序号段落也占位（标题留空、末尾滤掉），否则它的首行会被算进上一节。
            out.push(Section {
                title: if is_index_section(title) {
                    title.to_string()
                } else {
                    String::new()
                },
                lead: String::new(),
            });
            continue;
        }
        let Some(section) = out.last_mut() else {
            continue;
        };
        if !section.lead.is_empty() {
            continue;
        }
        let text = trimmed.trim();
        if text.is_empty() || text.starts_with('#') || text.starts_with('|') {
            continue;
        }
        section.lead = lead_of(text, lead_max);
    }
    out.retain(|section| !section.title.is_empty());
    out
}

/// 章节是否进开场：必须是「序号＋概念」形态（`一 `／`一、`／`1 `／`2.5 `）。
/// 规则：严格到能机械判定，非序号段落（来源、背景、附注）一律不进开场。
fn is_index_section(title: &str) -> bool {
    let mut rest = title.trim();
    if rest.is_empty() {
        return false;
    }
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let numbered = if first.is_ascii_digit() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        true
    } else if "一二三四五六七八九十".contains(first) {
        rest = rest.trim_start_matches(|c: char| "一二三四五六七八九十".contains(c));
        true
    } else {
        false
    };
    if !numbered {
        return false;
    }
    let rest = rest.trim_start_matches(['、', '.', '．', ' ', '　']);
    !rest.trim().is_empty()
}

/// 章节首句：去列表符号与强调标记，取到第一个句号；`lead_max` 为 0 时不出首句。
fn lead_of(line: &str, lead_max: usize) -> String {
    if lead_max == 0 {
        return String::new();
    }
    let mut body = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = body.strip_prefix(marker) {
            body = rest.trim_start();
            break;
        }
    }
    if let Some((head, rest)) = body.split_once(". ") {
        if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) {
            body = rest.trim_start();
        }
    }
    let body = body.replace("**", "").replace('`', "");
    let head = body.split('\u{3002}').next().unwrap_or(body.as_str());
    let head = if head.chars().count() >= 6 {
        head
    } else {
        body.as_str()
    };
    clip_clause(head, lead_max)
}

/// 首句超长时按停顿标点回退，不在词中间硬切：模型读到「三类按动作分：不做、问、自决」
/// 比「三类按动作分：不做、问、自…」有用。停顿标点太靠前（不足半宽）或根本没有，
/// 才退回硬切加省略号——宁可短，不留半句。
fn clip_clause(text: &str, max_chars: usize) -> String {
    let trimmed = crate::one_line_ws(text);
    if max_chars == 0 || trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max_chars {
        return trimmed;
    }
    const STOPS: [char; 5] = ['，', '、', '；', '：', ' '];
    if let Some(pos) = chars[..max_chars].iter().rposition(|c| STOPS.contains(c)) {
        if pos + 1 > max_chars / 2 {
            return chars[..pos].iter().collect();
        }
    }
    let mut out: String = chars[..max_chars.saturating_sub(1)].iter().collect();
    out.push('…');
    out
}

fn is_retired_status(status: Option<&str>) -> bool {
    let Some(status) = status else {
        return false;
    };
    matches!(
        status.trim(),
        "archived"
            | "archive"
            | "obsolete"
            | "void"
            | "voided"
            | "retired"
            | "deprecated"
            | "cancelled"
            | "canceled"
            | "作废"
            | "已作废"
            | "已归档"
            | "归档"
    )
}

/// `priority:` 缺省 0，非数字也按 0 处理：排序退化回名字顺序，不让坏字段丢条目。
pub(crate) fn priority_of(fields: &BTreeMap<String, String>) -> i64 {
    fields
        .get("priority")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

pub(crate) fn split_frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (BTreeMap::new(), text);
    };
    let close = rest
        .find("\n---\n")
        .map(|i| (i, 5))
        .or_else(|| rest.find("\n---\r\n").map(|i| (i, 6)))
        .or_else(|| rest.find("\r\n---\r\n").map(|i| (i, 8)));
    let Some((idx, skip)) = close else {
        return (BTreeMap::new(), text);
    };
    let mut fields = BTreeMap::new();
    for line in rest[..idx].lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        fields.insert(key, unquote(value.trim()).to_string());
    }
    let body = rest[idx + skip..].trim_start_matches(['\r', '\n']);
    (fields, body)
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return &value[1..value.len() - 1];
        }
    }
    value
}

/// 摘要和大纲模式的摘要只取 frontmatter，不从正文猜测。
fn rule_summary(fields: &BTreeMap<String, String>) -> String {
    fields
        .get("summary")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| clip(s, SUMMARY_MAX_CHARS))
        .unwrap_or_default()
}

/// 目录条目的摘要：只取 frontmatter 手写的 `summary:`，整句照抄。
/// 不截断、不从正文取首句——自动截断会截出半句话，目录里半句话比没有更坏。
fn index_summary(fields: &BTreeMap<String, String>) -> String {
    fields
        .get("summary")
        .map(|s| crate::one_line_ws(s.trim()))
        .unwrap_or_default()
}

fn clip(text: &str, max_chars: usize) -> String {
    let trimmed = crate::one_line_ws(text);
    if max_chars == 0 || trimmed.is_empty() {
        return String::new();
    }
    let total = trimmed.chars().count();
    if total <= max_chars {
        return trimmed;
    }
    let take = max_chars.saturating_sub(1);
    let mut out = String::new();
    for (i, ch) in trimmed.chars().enumerate() {
        if i >= take {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

struct Block {
    name: String,
    head: Option<String>,
    lines: Vec<String>,
}

fn blocks_of(rules: &[RuleNote], opts: &RenderOpts) -> Vec<Block> {
    let mut out = Vec::new();
    for note in rules {
        let (head, lines) = match opts.mode {
            Mode::Full => {
                if note.body.trim().is_empty() {
                    continue;
                }
                (
                    Some(format!("### {}\n", note.name)),
                    vec![format!("{}\n\n", note.body.trim_end_matches(['\r', '\n']))],
                )
            }
            Mode::Summary => {
                if note.summary.is_empty() {
                    continue;
                }
                (None, vec![format!("- {}：{}\n", note.name, note.summary)])
            }
            Mode::Outline => {
                let head = Some(format!("### {}\n", note.name));
                if note.sections.is_empty() {
                    if note.summary.is_empty() {
                        continue;
                    }
                    (head, vec![format!("- {}\n", note.summary)])
                } else {
                    (
                        head,
                        note.sections
                            .iter()
                            .map(|section| {
                                format!("- {}\n", item_text(&section.title, &section.lead))
                            })
                            .collect(),
                    )
                }
            }
        };
        out.push(Block {
            name: note.name.clone(),
            head,
            lines,
        });
    }
    out
}

fn item_text(title: &str, lead: &str) -> String {
    if title.is_empty() {
        return lead.to_string();
    }
    if lead.is_empty() {
        title.to_string()
    } else {
        format!("{title}：{lead}")
    }
}

fn render_notes(rules: &[RuleNote], max_chars: usize, opts: &RenderOpts) -> String {
    let blocks = blocks_of(rules, opts);
    if opts.mode == Mode::Full {
        if blocks.is_empty() {
            return String::new();
        }
        let mut out = String::from(HEADER);
        for block in blocks {
            out.push_str(block.head.as_deref().unwrap_or_default());
            for line in block.lines {
                out.push_str(&line);
            }
        }
        return out;
    }
    fit_blocks(&blocks, max_chars, HEADER, HINT)
}

/// 常驻口径目录：一篇一行 `篇名：手写 summary`，没有 summary 的不出条目，
/// 也不拿正文顶替。预算与规则块同一套逐条试放逻辑，放不下的篇名逐个点名。
fn render_index(notes: &[RuleNote], max_chars: usize) -> String {
    let blocks: Vec<Block> = notes
        .iter()
        .filter(|note| !note.summary.is_empty())
        .map(|note| Block {
            name: note.name.clone(),
            head: None,
            lines: vec![format!("- {}：{}\n", note.name, note.summary)],
        })
        .collect();
    if blocks.is_empty() {
        return String::new();
    }
    fit_blocks(&blocks, max_chars, INDEX_HEADER, INDEX_HINT)
}

fn sorted(mut rules: Vec<RuleNote>) -> Vec<RuleNote> {
    rules.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.name.cmp(&b.name))
    });
    rules
}

fn render_blocks(blocks: &[Block], taken: &[usize], header: &str, hint: &str) -> String {
    let mut out = String::from(header);
    for (i, block) in blocks.iter().enumerate() {
        let n = taken[i].min(block.lines.len());
        if n == 0 {
            continue;
        }
        if let Some(head) = &block.head {
            out.push_str(head);
        }
        for line in &block.lines[..n] {
            out.push_str(line);
        }
    }
    out.push_str(hint);
    // 只写条数，模型不知道该去读哪篇——丢掉的篇名必须逐个点名，否则那几条等于不存在。
    let omitted: Vec<&str> = blocks
        .iter()
        .enumerate()
        .filter(|(i, block)| !block.lines.is_empty() && taken[*i] == 0)
        .map(|(_, block)| block.name.as_str())
        .collect();
    if !omitted.is_empty() {
        out.push_str(&format!(
            "另有 {} 篇未展示：{}。\n",
            omitted.len(),
            omitted.join("、")
        ));
    }
    out
}

/// 逐条试放：一篇要么整篇进，要么整篇不进；进到一半即停，后面的优先级更低。
fn fit_blocks(blocks: &[Block], max_chars: usize, header: &str, hint: &str) -> String {
    let mut taken = vec![0usize; blocks.len()];
    if char_len(&render_blocks(blocks, &taken, header, hint)) > max_chars {
        return String::new();
    }
    for (i, block) in blocks.iter().enumerate() {
        let mut got = 0;
        for k in 1..=block.lines.len() {
            taken[i] = k;
            if char_len(&render_blocks(blocks, &taken, header, hint)) > max_chars {
                taken[i] = got;
                break;
            }
            got = k;
        }
        taken[i] = got;
        if got < block.lines.len() {
            break;
        }
    }
    render_blocks(blocks, &taken, header, hint)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::model_gateway::ChatConfig;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_notes() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rule-notes-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("建临时笔记目录");
        dir
    }

    fn fields(scope: &str) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        out.insert("scope".to_string(), scope.to_string());
        out
    }

    /// 多值 scope 命中其中之一即注入：`scope: rumi,workerone` 两个执行器都拿得到。
    #[test]
    fn multi_scope_matches_each_listed_executor() {
        let fields = fields("rumi,workerone");
        assert!(scope_allows("R-通用-纪律.md", &fields, "workerone"));
        assert!(scope_allows("R-通用-纪律.md", &fields, "rumi"));
        assert_eq!(
            note_scope("R-通用-纪律.md", &fields),
            vec!["rumi".to_string(), "workerone".to_string()]
        );
    }

    /// 多值 scope 不命中：交集为空就不进开场，不退化成全给。
    #[test]
    fn multi_scope_misses_unlisted_executor() {
        let fields = fields("rumi,workerone");
        assert!(!scope_allows("R-通用-纪律.md", &fields, "workertwo"));
        assert!(!scope_allows("R-通用-纪律.md", &fields, "runner"));
    }

    #[test]
    fn only_explicit_global_rules_go_to_everyone() {
        let none = BTreeMap::new();
        for wanted in ["workerone", "rumi", "workertwo", ""] {
            assert!(!scope_allows("R-任务卡.md", &none, wanted));
            assert!(scope_allows("R-任务卡.md", &fields("global"), wanted));
        }
        assert!(!scope_allows("R-任务卡.md", &fields(" , "), "workerone"));
        assert!(scope_allows(
            "R-Workerone-任务卡.md",
            &fields(" , "),
            "workerone"
        ));
    }

    /// `scope:` 覆盖文件名推导：文件名写 workerone，字段写 rumi 就只给 rumi。
    #[test]
    fn frontmatter_scope_overrides_filename_tag() {
        let fields = fields("rumi");
        assert!(scope_allows("R-Workerone-纪律.md", &fields, "rumi"));
        assert!(!scope_allows("R-Workerone-纪律.md", &fields, "workerone"));
        // 没有字段时仍按文件名单值推导，行为不变。
        let none = BTreeMap::new();
        assert_eq!(note_scope("R-Workerone-纪律.md", &none), vec!["workerone"]);
        assert!(scope_allows("R-Workerone-纪律.md", &none, "Workerone"));
    }

    /// 空白与大小写不敏感，两侧都成立；`rules_scope` 侧同样可写逗号多值。
    #[test]
    fn scope_match_ignores_case_and_spaces() {
        let fields = fields(" Rumi , WORKERONE ");
        assert!(scope_allows("R-通用-纪律.md", &fields, "workerone"));
        assert!(scope_allows("R-通用-纪律.md", &fields, "RUMI"));
        assert!(scope_allows(
            "R-Workerone-纪律.md",
            &BTreeMap::new(),
            " workerone "
        ));
        assert!(scope_allows(
            "R-WORKERTWO-用法.md",
            &BTreeMap::new(),
            "workerone,workertwo"
        ));
        assert!(!scope_allows(
            "R-WORKERTWO-用法.md",
            &BTreeMap::new(),
            "workerone,runner"
        ));
    }

    /// 端到端：同一篇 `scope: rumi,workerone` 在两份执行器开场里都出现，别的执行器没有。
    #[test]
    fn preamble_injects_multi_scope_note_to_both_executors() {
        let dir = temp_notes();
        std::fs::write(
            dir.join("R-通用-纪律.md"),
            "---\nsummary: 通用纪律\nscope: rumi,workerone\n---\n## 1 通用\n\n判据一句话。\n",
        )
        .expect("写笔记");
        let render = |scope: &str| {
            preamble_block_with(
                &dir,
                100_000,
                &RenderOpts {
                    scope: scope.to_string(),
                    ..ChatConfig::default().rule_notes_opts()
                },
            )
        };
        assert!(render("workerone").contains("R-通用-纪律"));
        assert!(render("rumi").contains("R-通用-纪律"));
        assert!(render("").is_empty());
        assert!(!render("workertwo").contains("R-通用-纪律"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_preamble_includes_complete_active_bodies_despite_the_legacy_cap() {
        let dir = temp_notes();
        let body = "首段原文\n\n## 背景\n\n| 规则 | 原文 |\n| --- | --- |\n| A | B |\n\n末尾规则。";
        for (name, content) in [
            (
                "R-A.md",
                "---\nscope: global\n---\n另一篇没有摘要，也没有标题。".into(),
            ),
            (
                "R-Z.md",
                format!("---\npriority: 20\nscope: rumi\n---\n\n{body}\n"),
            ),
            ("R-Runner-规则.md", "别的执行器正文。".into()),
            ("R-废弃.md", "---\nstatus: retired\n---\n废弃正文。".into()),
            ("P-项目.md", "项目正文。".into()),
        ] {
            std::fs::write(dir.join(name), content).expect("写笔记");
        }
        let config = ChatConfig {
            rule_notes_preamble_max_chars: 12,
            ..ChatConfig::default()
        };
        let prompt = crate::prompts::system::compose_prompt(&dir, &config, "职责", "", "rumi");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(prompt.contains(&format!("### R-Z\n{body}")));
        assert!(prompt.contains("### R-A\n另一篇没有摘要，也没有标题。"));
        assert!(prompt.find("### R-Z").unwrap() < prompt.find("### R-A").unwrap());
        for absent in ["priority:", "别的执行器正文", "废弃正文", "项目正文"] {
            assert!(!prompt.contains(absent), "{absent}");
        }
    }

    #[test]
    fn explicit_legacy_modes_and_disable_switch_still_work() {
        let dir = temp_notes();
        std::fs::write(
            dir.join("R-规则.md"),
            "---\nscope: global\nsummary: 摘要材料\n---\n## 1 章节要点\n\n完整正文",
        )
        .expect("写笔记");
        let config = ChatConfig::default();
        assert!(preamble_block_with(&dir, 0, &config.rule_notes_opts()).is_empty());
        for (mode, expected) in [("outline", "章节要点"), ("summary", "摘要材料")] {
            let config = ChatConfig {
                rule_notes_preamble_mode: mode.into(),
                ..ChatConfig::default()
            };
            let opts = config.rule_notes_opts();
            let text = preamble_block_with(&dir, 1000, &opts);
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("完整正文"), "{text}");
            assert!(preamble_block_with(&dir, 1, &opts).is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 数据目录夹具：`base/rumi.config.json` + `base/notes/`，与生产布局一致。
    fn temp_data(config: Option<&str>) -> PathBuf {
        let base = temp_notes();
        let notes = base.join("notes");
        std::fs::create_dir_all(&notes).expect("建笔记目录");
        if let Some(text) = config {
            std::fs::write(base.join(crate::config::CONFIG_FILE), text).expect("写配置");
        }
        for (name, content) in [
            (
                "Rule-硬规矩.md",
                "---\nscope: global\n---\n硬规矩全文判据。\n",
            ),
            ("R-旧规矩.md", "---\nscope: global\n---\n旧前缀全文判据。\n"),
            (
                "A-常驻口径.md",
                "---\nscope: global\nsummary: 常驻口径的一句话定位\n---\n口径正文不该进开场。\n",
            ),
            ("P-项目.md", "---\nscope: global\n---\n项目正文。\n"),
            ("Archive-旧账.md", "---\nscope: global\n---\n归档正文。\n"),
        ] {
            std::fs::write(notes.join(name), content).expect("写笔记");
        }
        base
    }

    fn render_data(base: &Path) -> String {
        preamble_block_with(
            &base.join("notes"),
            100_000,
            &RenderOpts {
                scope: "rumi".into(),
                ..ChatConfig::default().rule_notes_opts()
            },
        )
    }

    /// 配置驱动：`rules.inject` 说注入谁、什么形态，就只注入谁；R- 移出表即不再当规则。
    #[test]
    fn config_inject_table_drives_prefixes_and_modes() {
        let base = temp_data(Some(
            r#"{"rules":{"inject":[{"prefix":"Rule-","mode":"full"},{"prefix":"A-","mode":"summary"}]}}"#,
        ));
        let text = render_data(&base);
        let _ = std::fs::remove_dir_all(&base);
        assert!(text.contains("### Rule-硬规矩\n硬规矩全文判据。"), "{text}");
        assert!(
            text.contains("- A-常驻口径：常驻口径的一句话定位"),
            "{text}"
        );
        assert!(text.contains("这是目录，动手前读全文"), "{text}");
        for absent in [
            "旧前缀全文判据",
            "R-旧规矩",
            "口径正文不该进开场",
            "项目正文",
            "归档正文",
        ] {
            assert!(!text.contains(absent), "{absent}：{text}");
        }
    }

    /// 缺省保守：没有 rules 节时旧 `R-` 全文行为保留，`Rule-` 全文、`A-` 目录同时生效。
    #[test]
    fn missing_rules_section_keeps_legacy_full_injection() {
        let base = temp_data(None);
        let text = render_data(&base);
        let _ = std::fs::remove_dir_all(&base);
        assert!(text.contains("### R-旧规矩\n旧前缀全文判据。"), "{text}");
        assert!(text.contains("### Rule-硬规矩\n硬规矩全文判据。"), "{text}");
        assert!(
            text.contains("- A-常驻口径：常驻口径的一句话定位"),
            "{text}"
        );
        assert!(!text.contains("项目正文"), "{text}");
        assert!(!text.contains("归档正文"), "{text}");
    }

    /// 非法配置整表回退缺省，绝不出现「规则一条都不注入」。
    #[test]
    fn invalid_inject_falls_back_to_the_builtin_default() {
        for config in [
            r#"{"rules":{"inject":[{"prefix":"Rule-","mode":"bogus"}]}}"#,
            r#"{"rules":{"inject":[{"prefix":"Rule","mode":"full"}]}}"#,
            r#"{"rules":{"inject":[{"prefix":"R-","mode":"full"},{"prefix":"r-","mode":"summary"}]}}"#,
            r#"{"rules":{"inject":"Rule-"}}"#,
            r#"{"rules":{"inject":[{"prefix":"Rule-","mode":"full","extra":1}]}}"#,
        ] {
            let base = temp_data(Some(config));
            let text = render_data(&base);
            let _ = std::fs::remove_dir_all(&base);
            assert!(text.contains("旧前缀全文判据"), "{config} → {text}");
            assert!(text.contains("硬规矩全文判据"), "{config} → {text}");
            assert!(text.contains("- A-常驻口径："), "{config} → {text}");
        }
    }

    /// 显式空表是用户主动关注入，与「配置缺失」不同，照办。
    #[test]
    fn explicit_empty_inject_disables_injection() {
        let base = temp_data(Some(r#"{"rules":{"inject":[]}}"#));
        let text = render_data(&base);
        let _ = std::fs::remove_dir_all(&base);
        assert!(text.is_empty(), "{text}");
    }

    /// 目录摘要整句照抄手写字段：超过旧的 80 字上限也不截断，且不拿正文顶替。
    #[test]
    fn index_summary_is_the_whole_handwritten_frontmatter_sentence() {
        let base = temp_data(Some(
            r#"{"rules":{"inject":[{"prefix":"A-","mode":"summary"}]}}"#,
        ));
        let long = "一".repeat(SUMMARY_MAX_CHARS + 40);
        std::fs::write(
            base.join("notes").join("A-长摘要.md"),
            format!("---\nscope: global\nsummary: {long}\n---\n正文首句不该被截来当摘要。\n"),
        )
        .expect("写笔记");
        std::fs::write(
            base.join("notes").join("A-无摘要.md"),
            "---\nscope: global\n---\n没有手写摘要就不出条目。\n",
        )
        .expect("写笔记");
        let text = render_data(&base);
        let _ = std::fs::remove_dir_all(&base);
        assert!(text.contains(&format!("- A-长摘要：{long}")), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(!text.contains("A-无摘要"), "{text}");
        assert!(!text.contains("正文首句"), "{text}");
    }

    /// 前缀剥离对 `Rule-`／`A-` 同样成立：文件名域段仍能推导执行器范围。
    #[test]
    fn filename_scope_tag_works_for_every_injected_prefix() {
        let none = BTreeMap::new();
        assert_eq!(note_scope("Rule-Rumi-口味", &none), vec!["rumi"]);
        assert_eq!(note_scope("A-Rumi-笔记命名", &none), vec!["rumi"]);
        assert_eq!(note_scope("R-Workerone-纪律", &none), vec!["workerone"]);
        assert!(note_scope("Rule-先执行再声明", &none).is_empty());
    }
}
