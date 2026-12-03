//! 把 PARA 规则类笔记（`R-` 前缀）的摘要注入开场提示。
//!
//! 每次生成开场提示时从笔记目录现读。目录不存在、为空或读取失败时静默跳过。
//!
//! 只注入显式写了 `summary:` 的 R- 篇：纯概念词条不写 summary，就不占开场预算；
//! 正文永不进开场，按需 `rumi_note get`。

use std::collections::BTreeMap;
use std::path::Path;

const HEADER: &str = "## 规则笔记\n";
const HINT: &str = "需要全文时用 rumi_note 读。\n";
const SUMMARY_MAX_CHARS: usize = 80;

/// 从当前笔记目录组装规则摘要块；失败或没有可展示条目时返回空串。
pub(crate) fn preamble_block(max_chars: usize) -> String {
    preamble_block_from(&crate::agent::tools::note::notes_dir(), max_chars)
}

pub(crate) fn preamble_block_from(notes: &Path, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let rules = match collect_rules(notes) {
        Some(rules) if !rules.is_empty() => rules,
        _ => return String::new(),
    };
    // 顺序固定：frontmatter 的 `priority:` 越大越靠前，同值按名，保证同输入同输出。
    // 预算不够时 `fit_block` 从末尾丢，所以先丢的正是优先级最低的那些。
    let rules = sorted(rules);
    fit_block(&rules, max_chars)
}

struct RuleNote {
    name: String,
    summary: String,
    priority: i64,
}

fn collect_rules(notes: &Path) -> Option<Vec<RuleNote>> {
    let entries = match std::fs::read_dir(notes) {
        Ok(entries) => entries,
        Err(_) => return None,
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let stem = note_stem(&name);
        if !is_rule_note(stem) || is_archived_name(stem) {
            continue;
        }
        let path = entry.path();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(_) => continue,
        };
        let (fields, _body) = split_frontmatter(&content);
        if is_retired_status(fields.get("status").map(String::as_str)) {
            continue;
        }
        let summary = rule_summary(&fields);
        if summary.is_empty() {
            continue;
        }
        out.push(RuleNote {
            name: stem.to_string(),
            summary,
            priority: priority_of(&fields),
        });
    }
    Some(out)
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

/// 单篇正文是否会进开场：写笔记时用它给出「没写 summary 就不注入」的即时提示。
pub(crate) fn has_summary(content: &str) -> bool {
    let (fields, _) = split_frontmatter(content);
    !rule_summary(&fields).is_empty()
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

fn item_line(note: &RuleNote) -> String {
    format!("- {}：{}\n", note.name, note.summary)
}

fn render(included: &[&RuleNote], omitted: usize) -> String {
    let mut out = String::from(HEADER);
    for note in included {
        out.push_str(&item_line(note));
    }
    out.push_str(HINT);
    if omitted > 0 {
        out.push_str(&format!("另有 {omitted} 条未展示。\n"));
    }
    out
}

fn fit_block(rules: &[RuleNote], max_chars: usize) -> String {
    fit(rules, max_chars).0
}

/// 开场注入被略过的条目数；0 表示全部放得下。写笔记时据此提示预算已溢出。
pub(crate) fn preamble_omitted(notes: &Path, max_chars: usize) -> usize {
    let Some(rules) = collect_rules(notes) else {
        return 0;
    };
    if rules.is_empty() || max_chars == 0 {
        return 0;
    }
    fit(&sorted(rules), max_chars).1
}

fn sorted(mut rules: Vec<RuleNote>) -> Vec<RuleNote> {
    rules.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.name.cmp(&b.name))
    });
    rules
}

fn fit(rules: &[RuleNote], max_chars: usize) -> (String, usize) {
    if char_len(HEADER) + char_len(HINT) > max_chars {
        return (String::new(), rules.len());
    }
    let mut included: Vec<&RuleNote> = Vec::new();
    for note in rules {
        let omitted_if_take = rules.len() - (included.len() + 1);
        let candidate = render(
            &included
                .iter()
                .copied()
                .chain(std::iter::once(note))
                .collect::<Vec<_>>(),
            omitted_if_take,
        );
        if char_len(&candidate) <= max_chars {
            included.push(note);
            continue;
        }
        break;
    }
    if included.is_empty() {
        return (String::new(), rules.len());
    }
    let omitted = rules.len() - included.len();
    (render(&included, omitted), omitted)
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
        assert!(block.contains("需要全文时用 rumi_note 读。"));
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
        assert!(!block.contains("R-alpha"), "预算不够先丢低优先级：{block}");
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
        let omitted = preamble_omitted(&dir, 150);
        assert!(omitted >= 2, "150 字预算装不下三条：omitted={omitted}");
        assert_eq!(preamble_omitted(&dir, 2000), 0, "预算够就不该报略过");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn has_summary_matches_injection_gate() {
        assert!(has_summary("---\nsummary: 有\n---\n正文\n"));
        assert!(!has_summary("---\npriority: 1\n---\n正文\n"));
        assert!(
            !has_summary("# 标题\n\n正文\n"),
            "无 frontmatter 即无 summary"
        );
    }

    /// 拿真实笔记目录量一次开场块：`cargo test --lib measure_real_notes -- --ignored --nocapture`。
    #[test]
    #[ignore]
    fn measure_real_notes() {
        let dir = crate::agent::tools::note::notes_dir();
        let block = preamble_block_from(
            &dir,
            crate::agent::local_model::DEFAULT_RULE_NOTES_PREAMBLE_MAX_CHARS as usize,
        );
        println!(
            "notes={} block_chars={}",
            dir.display(),
            block.chars().count()
        );
        println!("{block}");
    }
}
