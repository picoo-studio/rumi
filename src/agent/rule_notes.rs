//! 把 PARA 规则类笔记（`R-` 前缀）的摘要注入开场提示。
//!
//! 每次生成开场提示时从笔记目录现读。目录不存在、为空或读取失败时静默跳过。
//!
//! 只注入显式写了 `summary:` 的 R- 篇：纯概念词条不写 summary，就不占开场预算；
//! 正文永不进开场，按需 `rumi_note get`。

use std::collections::BTreeMap;
use std::path::Path;

const HEADER: &str = "## 规则笔记\n";
const HINT: &str = "每篇一节，条目取正文 `##` 章节；判据细节用 rumi_note 读全文。\n";
const SUMMARY_MAX_CHARS: usize = 80;
/// 章节首句截断上限：取到第一个句号，最多这么多字；0 表示条目只出章节名。
/// 缺省取 `local_model` 的那份（现为 0，标题已是判据句），否则写笔记时的预算告警会用
/// 一套数（带首句，只装得下 6 篇）、实跑用另一套（不带首句，10 篇），两边对不上。
pub(crate) const SECTION_LEAD_MAX_CHARS: usize =
    crate::agent::local_model::DEFAULT_RULE_NOTES_SECTION_LEAD_MAX_CHARS as usize;

/// 开场注入形态：`Summary` 每篇一行 80 字摘要；`Outline` 每篇一节、条目取自正文 `##` 章节。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Summary,
    Outline,
}

#[derive(Clone, Debug)]
pub(crate) struct RenderOpts {
    pub mode: Mode,
    pub lead_max_chars: usize,
    /// 执行器范围：空＝全给；非空只给 `scope` 取空值或同值的篇。
    pub scope: String,
}

impl RenderOpts {
    pub(crate) fn summary() -> Self {
        Self {
            mode: Mode::Summary,
            ..Self::default()
        }
    }
}

impl Default for RenderOpts {
    fn default() -> Self {
        Self {
            mode: Mode::Outline,
            lead_max_chars: SECTION_LEAD_MAX_CHARS,
            scope: String::new(),
        }
    }
}

/// 从当前笔记目录组装规则块；失败或没有可展示条目时返回空串。
pub(crate) fn preamble_block(max_chars: usize) -> String {
    preamble_block_with(
        &crate::agent::tools::note::notes_dir(),
        max_chars,
        &RenderOpts::default(),
    )
}

pub(crate) fn preamble_block_with(notes: &Path, max_chars: usize, opts: &RenderOpts) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let rules = match collect_rules(notes, opts) {
        Some(rules) if !rules.is_empty() => rules,
        _ => return String::new(),
    };
    // 顺序固定：frontmatter 的 `priority:` 越大越靠前，同值按名，保证同输入同输出。
    // 预算不够时从末尾丢，所以先丢的正是优先级最低的那些。
    let rules = sorted(rules);
    render_notes(&rules, max_chars, opts)
}

/// 摘要形态的旧入口：按篇一行 80 字，保留给需要逐条核对的调用点与测试。
pub(crate) fn preamble_block_from(notes: &Path, max_chars: usize) -> String {
    preamble_block_with(notes, max_chars, &RenderOpts::summary())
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
}

fn collect_rules(notes: &Path, opts: &RenderOpts) -> Option<Vec<RuleNote>> {
    let entries = std::fs::read_dir(notes).ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = note_stem(&name).to_string();
        if !is_rule_note(&stem) || is_archived_name(&stem) {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let (fields, body) = split_frontmatter(&content);
        if is_retired_status(fields.get("status").map(String::as_str)) {
            continue;
        }
        if !scope_allows(&stem, &fields, opts.scope.as_str()) {
            continue;
        }
        out.push(RuleNote {
            summary: rule_summary(&fields),
            priority: priority_of(&fields),
            sections: sections_of(body, opts.lead_max_chars),
            name: stem,
        });
    }
    Some(out)
}

/// 执行器范围：文件名 `R-<执行器>-<概念>` 给默认值，frontmatter `scope:` 覆盖它。
/// 空范围＝给所有执行器；写了范围的篇不再进其他执行器的开场。
fn scope_allows(stem: &str, fields: &BTreeMap<String, String>, wanted: &str) -> bool {
    let own = note_scope(stem, fields);
    wanted.is_empty() || own.is_empty() || own.eq_ignore_ascii_case(wanted)
}

/// `R-TUI-xxx` → `tui`；`scope: runner` 直接取字段。都不是则返回空串（全给）。
fn note_scope(stem: &str, fields: &BTreeMap<String, String>) -> String {
    if let Some(scope) = fields.get("scope").map(|s| s.trim()) {
        if !scope.is_empty() {
            return scope.to_ascii_lowercase();
        }
    }
    let rest = stem.strip_prefix("R-").unwrap_or(stem);
    match rest.split_once('-') {
        Some((tag, tail))
            if !tail.is_empty()
                && !tag.is_empty()
                && tag.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            tag.to_ascii_lowercase()
        }
        _ => String::new(),
    }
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
    let head = if head.chars().count() >= 6 { head } else { body.as_str() };
    clip_clause(head, lead_max)
}

/// 首句超长时按停顿标点回退，不在词中间硬切：模型读到「三类按动作分：不做、问、自决」
/// 比「三类按动作分：不做、问、自…」有用。停顿标点太靠前（不足半宽）或根本没有，
/// 才退回硬切加省略号——宁可短，不留半句。
fn clip_clause(text: &str, max_chars: usize) -> String {
    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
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

pub(crate) fn note_stem(name: &str) -> &str {
    name.strip_suffix(".md").unwrap_or(name)
}

/// 与 Ruminations 列表同一套 PARA 前缀规则：第一个 `-` 前若全是 ASCII 字母，则作为前缀。
fn prefix_badge(stem: &str) -> Option<&str> {
    let (head, rest) = stem.split_once('-')?;
    if rest.is_empty() {
        return None;
    }
    if !head.is_empty() && head.chars().all(|c| c.is_ascii_alphabetic()) {
        Some(head)
    } else {
        None
    }
}

pub(crate) fn is_rule_note(stem: &str) -> bool {
    prefix_badge(stem).is_some_and(|badge| badge.eq_ignore_ascii_case("R"))
}

fn is_archived_name(stem: &str) -> bool {
    prefix_badge(stem).is_some_and(|badge| badge.eq_ignore_ascii_case("Archive"))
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

/// 只有 frontmatter 写了 `summary:` 才注入；没有 summary 视为纯概念词条，不进开场。
/// 不回退正文首段：正文长度不该决定注入内容，纯概念篇也就不必为了上开场而写摘要。
fn rule_summary(fields: &BTreeMap<String, String>) -> String {
    fields
        .get("summary")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| clip(s, SUMMARY_MAX_CHARS))
        .unwrap_or_default()
}

/// 单篇是否可能进开场：有 `summary:` 或正文有 `##` 章节，二者有一即可（章节形态用后者）。
pub(crate) fn injectable(content: &str) -> bool {
    let (fields, body) = split_frontmatter(content);
    !rule_summary(&fields).is_empty() || body.lines().any(|line| line.starts_with("## "))
}

fn clip(text: &str, max_chars: usize) -> String {
    let trimmed = text.split_whitespace().collect::<Vec<_>>().join(" ");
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
    fit_blocks(&blocks, max_chars).0
}

/// 开场注入被略过的篇数；0 表示全部放得下。写笔记时据此提示预算已溢出。
pub(crate) fn preamble_omitted(notes: &Path, max_chars: usize, opts: &RenderOpts) -> usize {
    if max_chars == 0 {
        return 0;
    }
    let Some(rules) = collect_rules(notes, opts) else {
        return 0;
    };
    if rules.is_empty() {
        return 0;
    }
    fit_blocks(&blocks_of(&sorted(rules), opts), max_chars).1
}

fn sorted(mut rules: Vec<RuleNote>) -> Vec<RuleNote> {
    rules.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.name.cmp(&b.name))
    });
    rules
}

fn render_blocks(blocks: &[Block], taken: &[usize]) -> String {
    let mut out = String::from(HEADER);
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
    out.push_str(HINT);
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
fn fit_blocks(blocks: &[Block], max_chars: usize) -> (String, usize) {
    let mut taken = vec![0usize; blocks.len()];
    if char_len(&render_blocks(blocks, &taken)) > max_chars {
        return (String::new(), blocks.len());
    }
    for (i, block) in blocks.iter().enumerate() {
        let mut got = 0;
        for k in 1..=block.lines.len() {
            taken[i] = k;
            if char_len(&render_blocks(blocks, &taken)) > max_chars {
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
    let omitted = blocks
        .iter()
        .enumerate()
        .filter(|(i, block)| !block.lines.is_empty() && taken[*i] == 0)
        .count();
    (render_blocks(blocks, &taken), omitted)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rule-notes-{name}-{}",
            rumi_core::protocol::nid()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_note(dir: &Path, name: &str, body: &str) {
        fs::write(dir.join(name), body).unwrap();
    }

    #[test]
    fn missing_dir_is_silent() {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rule-notes-missing-{}",
            rumi_core::protocol::nid()
        ));
        assert!(preamble_block_from(&dir, 2000).is_empty());
    }

    #[test]
    fn skips_archived_and_retired_keeps_r_prefix() {
        let dir = scratch("filter");
        write_note(
            &dir,
            "R-keep.md",
            "---\nsummary: 留下这条\n---\n# 标题\n\n正文。\n",
        );
        write_note(&dir, "Archive-old.md", "# 旧\n\n不该出现。\n");
        write_note(
            &dir,
            "R-retired.md",
            "---\nstatus: 已作废\nsummary: 作废了\n---\n",
        );
        write_note(&dir, "P-project.md", "# 项目\n\n不是规则。\n");
        let block = preamble_block_from(&dir, 2000);
        assert!(block.contains("R-keep：留下这条"));
        assert!(!block.contains("Archive-old"));
        assert!(!block.contains("R-retired"));
        assert!(!block.contains("P-project"));
        assert!(block.contains("判据细节用 rumi_note 读全文。"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn orders_by_name_not_write_order() {
        let dir = scratch("order");
        write_note(&dir, "R-zeta.md", "---\nsummary: 后写的\n---\n");
        write_note(&dir, "R-alpha.md", "---\nsummary: 先写的\n---\n");
        let block = preamble_block_from(&dir, 2000);
        let alpha = block.find("R-alpha").unwrap();
        let zeta = block.find("R-zeta").unwrap();
        assert!(alpha < zeta, "按名固定顺序，与写入先后无关：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn priority_beats_name_order() {
        let dir = scratch("priority");
        write_note(&dir, "R-alpha.md", "---\nsummary: 名字靠前优先级低\n---\n");
        write_note(
            &dir,
            "R-zeta.md",
            "---\npriority: 5\nsummary: 名字靠后优先级高\n---\n",
        );
        let block = preamble_block_from(&dir, 2000);
        let zeta = block.find("R-zeta").unwrap();
        let alpha = block.find("R-alpha").unwrap();
        assert!(zeta < alpha, "priority 大的先入：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn budget_drops_lowest_priority_first() {
        let dir = scratch("budget-priority");
        let long = "很长的摘要内容".repeat(8);
        write_note(&dir, "R-alpha.md", &format!("---\nsummary: {long}\n---\n"));
        write_note(
            &dir,
            "R-zeta.md",
            "---\npriority: 9\nsummary: 高优先级要保住\n---\n",
        );
        let block = preamble_block_from(&dir, 100);
        assert!(block.contains("R-zeta"), "高优先级必须留下：{block}");
        assert!(
            !block.contains("很长的摘要内容"),
            "预算不够先丢低优先级：{block}"
        );
        // 名字出现在块尾不算「留下」：那是点名它被丢了。
        assert!(block.contains("未展示：R-alpha"), "丢掉的篇名要点出来：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_priority_falls_back_to_name_order() {
        let dir = scratch("bad-priority");
        write_note(&dir, "R-alpha.md", "---\nsummary: 先\n---\n");
        write_note(&dir, "R-zeta.md", "---\npriority: 高\nsummary: 后\n---\n");
        let block = preamble_block_from(&dir, 2000);
        assert!(
            block.find("R-alpha").unwrap() < block.find("R-zeta").unwrap(),
            "非数字 priority 不该打乱名字顺序：{block}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn no_summary_is_not_injected() {
        let dir = scratch("no-summary");
        write_note(
            &dir,
            "R-rule.md",
            "---\nsummary: 有摘要有注入\n---\n# 标题\n\n正文。\n",
        );
        write_note(
            &dir,
            "R-词条-纯概念.md",
            "# 词条：纯概念\n\n首段看着像摘要，但不该进开场。\n",
        );
        let block = preamble_block_from(&dir, 2000);
        assert!(block.contains("R-rule：有摘要有注入"));
        assert!(
            !block.contains("词条"),
            "没写 summary 的篇不进开场：{block}"
        );
        assert!(
            !block.contains("首段看着像摘要"),
            "正文首段不回退注入：{block}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn caps_long_summary_with_ellipsis() {
        let dir = scratch("clip");
        let long = "超长摘要内容".repeat(20); // 120 字，必被裁到 80 并补省略号
        write_note(&dir, "R-alpha.md", &format!("---\nsummary: {long}\n---\n"));
        let block = preamble_block_from(&dir, 2000);
        assert!(block.contains("…"));
        assert!(!block.contains(&long), "摘要不裁会顶爆开场预算：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reports_omitted_count_over_budget() {
        let dir = scratch("omitted");
        for name in ["alpha", "beta", "gamma"] {
            write_note(
                &dir,
                &format!("R-{name}.md"),
                &format!("---\nsummary: {}\n---\n", "很长的摘要内容".repeat(8)),
            );
        }
        let block = preamble_block_from(&dir, 150);
        assert!(block.contains("另有"), "超预算要报略过条数：{block}");
        // 只写条数，模型不知道该读哪篇；丢掉的篇名必须逐个点名。
        assert!(block.contains("未展示：R-"), "块尾要点名丢掉的篇：{block}");
        let opts = RenderOpts::summary();
        let omitted = preamble_omitted(&dir, 150, &opts);
        assert!(omitted >= 2, "150 字预算装不下三条：omitted={omitted}");
        assert_eq!(
            preamble_omitted(&dir, 2000, &opts),
            0,
            "预算够就不该报略过"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lead_falls_back_to_pause_instead_of_cutting_mid_phrase() {
        let line = "三类按动作分：不做、问、自决；固定顺序判，命中即停，后面还有很长很长的解释";
        let got = lead_of(line, 28);
        assert!(got.starts_with("三类按动作分"), "{got}");
        assert!(!got.contains('…'), "有停顿标点就不该硬切：{got}");
        assert!(got.chars().count() <= 28, "{got}");
        // 停顿标点太靠前（不足半宽）时宁可硬切加省略号，也不交回一句过短的开头。
        let dense = "没有标点的一长串文字没有标点的一长串文字没有标点的一长串文字";
        let got = lead_of(dense, 12);
        assert!(got.ends_with('…') && got.chars().count() == 12, "{got}");
    }

    #[test]
    fn injectable_accepts_summary_or_sections() {
        assert!(injectable("---\nsummary: 有\n---\n正文\n"));
        assert!(
            injectable("---\npriority: 1\n---\n## 一 有章节\n\n- 内容\n"),
            "章节形态不靠 summary 也能注入"
        );
        assert!(!injectable("---\npriority: 1\n---\n正文\n"));
        assert!(!injectable("# 标题\n\n正文\n"), "无 frontmatter 也无章节");
    }

    #[test]
    fn outline_renders_one_section_per_note_with_heading_items() {
        let dir = scratch("outline");
        write_note(
            &dir,
            "R-alpha.md",
            "---\npriority: 5\n---\n# 甲\n\n## 一 先判动作\n\n- 按动作分三类，命中即停。后面还有细节，不该展开。\n\n## 二 可逆\n\n- 一条命令能退就算可逆。\n",
        );
        // 缺省 lead 为 0（只出章节名）；要测「章节名＋首句」就得显式给 28。
        let opts = RenderOpts {
            lead_max_chars: 28,
            ..RenderOpts::default()
        };
        let block = preamble_block_with(&dir, 4000, &opts);
        assert!(block.contains("### R-alpha"), "每篇一个章节：{block}");
        assert!(block.contains("- 一 先判动作：按动作分三类，命中即停"), "条目取章节名＋首句：{block}");
        assert!(block.contains("- 二 可逆：一条命令能退就算可逆"), "{block}");
        assert!(!block.contains("后面还有细节"), "首句之后不再展开：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn outline_falls_back_to_summary_without_sections() {
        let dir = scratch("outline-flat");
        write_note(
            &dir,
            "R-flat.md",
            "---\nsummary: 平铺篇只有一句\n---\n# 平铺\n\n1. 第一项\n",
        );
        let block = preamble_block_with(&dir, 4000, &RenderOpts::default());
        assert!(block.contains("### R-flat"), "{block}");
        assert!(block.contains("- 平铺篇只有一句"), "无章节退回一行摘要：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scope_filters_by_name_prefix_or_frontmatter() {
        let dir = scratch("scope");
        write_note(&dir, "R-共用.md", "---\nsummary: 谁都给\n---\n");
        write_note(&dir, "R-TUI-派单.md", "---\nsummary: 只给 tui\n---\n");
        write_note(&dir, "R-runner-跑卡.md", "---\npriority: 9\nsummary: 只给 runner\n---\n");
        write_note(&dir, "R-字段.md", "---\nscope: runner\nsummary: 字段指定 runner\n---\n");
        let all = preamble_block_with(&dir, 4000, &RenderOpts::summary());
        assert!(all.contains("R-TUI-派单") && all.contains("R-runner-跑卡"), "{all}");
        let tui = RenderOpts {
            scope: "tui".into(),
            ..RenderOpts::summary()
        };
        let block = preamble_block_with(&dir, 4000, &tui);
        assert!(block.contains("R-共用") && block.contains("R-TUI-派单"), "{block}");
        assert!(!block.contains("R-runner-跑卡"), "限定篇不进别的执行器：{block}");
        assert!(!block.contains("R-字段"), "{block}");
        let runner = RenderOpts {
            scope: "runner".into(),
            ..RenderOpts::summary()
        };
        let block = preamble_block_with(&dir, 4000, &runner);
        assert!(block.contains("R-runner-跑卡") && block.contains("R-字段"), "{block}");
        assert!(!block.contains("R-TUI-派单"), "{block}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn outline_drops_whole_low_priority_note_over_budget() {
        let dir = scratch("outline-budget");
        write_note(
            &dir,
            "R-high.md",
            "---\npriority: 9\n---\n## 一 高\n\n- 高优先级要保住。\n",
        );
        write_note(
            &dir,
            "R-low.md",
            "---\npriority: 1\n---\n## 一 低\n\n- 低优先级先丢。\n",
        );
        let opts = RenderOpts {
            lead_max_chars: 28,
            ..RenderOpts::default()
        };
        let block = preamble_block_with(&dir, 90, &opts);
        assert!(block.contains("高优先级要保住"), "{block}");
        assert!(!block.contains("低优先级先丢"), "预算不够整篇丢：{block}");
        let _ = fs::remove_dir_all(dir);
    }

    /// 拿真实笔记目录量一次开场块：`cargo test --lib measure_real_notes -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn measure_real_notes() {
        let dir = crate::agent::tools::note::notes_dir();
        let cap = crate::agent::local_model::DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS as usize;
        let total = preamble_block_with(&dir, usize::MAX, &RenderOpts::default());
        println!("notes={} 全量outline={} 字", dir.display(), total.chars().count());
        let heads_only = RenderOpts {
            lead_max_chars: 0,
            ..RenderOpts::default()
        };
        let bare = preamble_block_with(&dir, usize::MAX, &heads_only);
        println!("只出章节名={} 字", bare.chars().count());
        for mode in [RenderOpts::default(), RenderOpts::summary()] {
            let block = preamble_block_with(&dir, cap, &mode);
            println!(
                "mode={:?} cap={} 实际={} 字 略过={}",
                mode.mode,
                cap,
                block.chars().count(),
                preamble_omitted(&dir, cap, &mode)
            );
        }
        println!("{total}");
    }
}
