//! 把 PARA 规则类笔记（`R-` 前缀）的摘要注入开场提示。
//!
//! 每次生成开场提示时从笔记目录现读。目录不存在、为空或读取失败时静默跳过。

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
    let mut rules = match collect_rules(notes) {
        Some(rules) if !rules.is_empty() => rules,
        _ => return String::new(),
    };
    // 最近修改优先。
    rules.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.name.cmp(&b.name)));
    fit_block(&rules, max_chars)
}

struct RuleNote {
    name: String,
    summary: String,
    mtime: i64,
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
        let (fields, body) = split_frontmatter(&content);
        if is_retired_status(fields.get("status").map(String::as_str)) {
            continue;
        }
        let summary = rule_summary(&fields, body);
        if summary.is_empty() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push(RuleNote {
            name: stem.to_string(),
            summary,
            mtime,
        });
    }
    Some(out)
}

fn note_stem(name: &str) -> &str {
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

fn is_rule_note(stem: &str) -> bool {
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

fn split_frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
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

fn rule_summary(fields: &BTreeMap<String, String>, body: &str) -> String {
    if let Some(summary) = fields
        .get("summary")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return clip(summary, SUMMARY_MAX_CHARS);
    }
    clip(&first_paragraph(body), SUMMARY_MAX_CHARS)
}

fn first_paragraph(body: &str) -> String {
    let mut lines = body.lines().peekable();
    while let Some(line) = lines.peek() {
        if line.trim().is_empty() {
            lines.next();
            continue;
        }
        break;
    }
    if let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            lines.next();
            while let Some(line) = lines.peek() {
                if line.trim().is_empty() {
                    lines.next();
                    continue;
                }
                break;
            }
        }
    }
    let mut parts = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            break;
        }
        parts.push(trimmed);
    }
    parts.join(" ")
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
    if char_len(HEADER) + char_len(HINT) > max_chars {
        return String::new();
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
        return String::new();
    }
    render(&included, rules.len() - included.len())
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rumi-rule-notes-{name}-{}",
            rumi_core::protocol::nid()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_note(dir: &Path, name: &str, body: &str, older_secs: u64) {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + older_secs);
        let _ = filetime_set(&path, mtime);
    }

    fn filetime_set(path: &Path, mtime: SystemTime) {
        // std has no official set_mtime; use filetime via libc utimes if needed.
        // Tests only; ignore failure and fall back to write order when unset.
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTimesExt;
            let _ = fs::File::options()
                .write(true)
                .open(path)
                .and_then(|f| f.set_times(fs::FileTimes::new().set_modified(mtime)));
        }
        let _ = mtime;
        let _ = path;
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
            20,
        );
        write_note(&dir, "Archive-old.md", "# 旧\n\n不该出现。\n", 30);
        write_note(
            &dir,
            "R-retired.md",
            "---\nstatus: 已作废\nsummary: 作废了\n---\n",
            40,
        );
        write_note(&dir, "P-project.md", "# 项目\n\n不是规则。\n", 50);
        let block = preamble_block_from(&dir, 2000);
        assert!(block.contains("R-keep：留下这条"));
        assert!(!block.contains("Archive-old"));
        assert!(!block.contains("R-retired"));
        assert!(!block.contains("P-project"));
        assert!(block.contains("需要全文时用 rumi_note 读。"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn falls_back_to_first_paragraph_and_caps() {
        let dir = scratch("clip");
        write_note(
            &dir,
            "R-alpha.md",
            "# 标题\n\n这是一段超过八十个字的摘要用于确认截断行为，后面再跟很多字把长度撑过去，确保会加上省略号。\n",
            10,
        );
        write_note(&dir, "R-beta.md", "# 另一篇\n\n较短的一句。\n", 5);
        let block = preamble_block_from(&dir, 120);
        assert!(block.contains("另有"));
        assert!(block.contains("未展示"));
        let _ = fs::remove_dir_all(dir);
    }
}
