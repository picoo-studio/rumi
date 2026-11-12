//! Shared, idempotent step summaries for persisted tasks, CLI and TUI.

use super::task::{StepStatus, TaskStep};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone)]
struct Action {
    name: String,
    result: String,
    seconds: u64,
}

fn timer(text: &str) -> Option<(&str, u64)> {
    let (tool, time) = text.rsplit_once(' ')?;
    let seconds = time.strip_suffix('s')?.parse().ok()?;
    let verb = match tool {
        "bash" => "执行",
        "rg" | "grep" | "glob" => "检索",
        "view" | "read_file" => "读取",
        "apply_patch" | "edit_file" => "修改",
        _ => return None,
    };
    Some((verb, seconds))
}

fn transient(text: &str) -> bool {
    matches!(
        text,
        "正在等模型（inflight）"
            | "正在发送 AIDE 消息"
            | "正在授权中"
            | "正在整理结果中"
            | "调用 rumi_plan"
            | "调用工具 rumi_plan"
    )
}

fn action_name(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let verb = match parts.next()? {
        "读取文件" | "读文" | "读取" => "读取",
        "修改文件" | "改文" | "修改" => "修改",
        "执行命令" | "命令" | "执行" => "执行",
        "检查/测试" | "检测测试" | "测试" => "测试",
        "检索" | "搜索" => "检索",
        "调用工具" | "调用" => "调用",
        _ => return None,
    };
    let mut rest = parts.collect::<Vec<_>>();
    if rest
        .first()
        .is_some_and(|word| matches!(*word, "文件" | "命令" | "关键词" | "工具") || *word == verb)
    {
        rest.remove(0);
    }
    // Narrative progress is not a tool action; preserve it byte for byte.
    if rest
        .iter()
        .any(|word| word.contains(['，', '。', '；', '：', '\n']))
        || (matches!(verb, "读取" | "修改")
            && (rest.len() > 1
                || rest
                    .first()
                    .is_some_and(|word| !word.is_ascii() && !word.contains(['.', '/', '\\']))))
    {
        return None;
    }
    let object = match verb {
        "读取" | "修改" => rest
            .first()
            .map(|path| {
                path.trim_matches(['`', '"', '\''])
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("")
            })
            .filter(|name| !name.is_empty())
            .unwrap_or("文件")
            .to_string(),
        "检索" => {
            if let [count, "个关键词"] = rest.as_slice() {
                if count.parse::<usize>().is_ok() {
                    return Some(format!("检索 {count} 个关键词"));
                }
            }
            let count = rest
                .iter()
                .flat_map(|word| word.split('|'))
                .filter(|word| !word.is_empty())
                .count();
            format!("{} 个关键词", count.max(1))
        }
        "执行" | "测试" => {
            if rest.is_empty() {
                "命令".into()
            } else {
                rest.join(" ")
            }
        }
        _ => {
            if rest.is_empty() {
                "工具".into()
            } else {
                rest.join(" ")
            }
        }
    };
    Some(format!("{verb} {object}"))
}

fn parse(text: &str) -> Option<Action> {
    let text = text.strip_prefix("当前：").unwrap_or(text).trim();
    let text = text
        .split_once(" · ")
        .filter(|(prefix, _)| {
            prefix
                .strip_prefix('#')
                .is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .map_or(text, |(_, rest)| rest);
    let mut fields = text.split(" · ");
    let head = fields.next()?;
    let explicit_result = fields.next();
    let result = explicit_result.unwrap_or("进行中").to_string();
    if !matches!(result.as_str(), "过" | "失败" | "未确认" | "进行中") {
        return None;
    }
    let name = action_name(head).or_else(|| explicit_result.map(|_| head.to_string()))?;
    let seconds = fields
        .next()
        .and_then(|time| time.strip_suffix('s'))
        .and_then(|time| time.trim().parse().ok())
        .unwrap_or(0);
    Some(Action {
        name,
        result,
        seconds,
    })
}

pub fn is_action(text: &str) -> bool {
    parse(text.trim()).is_some()
}

/// Only recognized tool actions are normalized. Model prose remains unchanged.
pub fn progress_text(text: &str) -> String {
    let trimmed = text.trim();
    let body = trimmed.strip_prefix("当前：").unwrap_or(trimmed).trim();
    if transient(body) {
        return String::new();
    }
    action_name(body).unwrap_or_else(|| text.to_string())
}

pub fn normalize(summary: &str, status: StepStatus) -> String {
    let terminal = matches!(
        status,
        StepStatus::Done | StepStatus::Failed | StepStatus::Skipped
    );
    let mut rows: Vec<Result<Action, String>> = Vec::new();
    for line in summary.lines() {
        let text = line.trim();
        let body = text.strip_prefix("当前：").unwrap_or(text).trim();
        let unnumbered = body
            .split_once(" · ")
            .filter(|(prefix, _)| {
                prefix
                    .strip_prefix('#')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            })
            .map_or(body, |(_, rest)| rest);
        if text.is_empty() || transient(body) || unnumbered.starts_with("调用 rumi_plan · ") {
            continue;
        }
        if let Some((verb, seconds)) = timer(body) {
            if let Some(action) = rows
                .iter_mut()
                .rev()
                .filter_map(|row| row.as_mut().ok())
                .find(|action| {
                    action.result == "进行中" && action.name.starts_with(&format!("{verb} "))
                })
            {
                action.seconds = action.seconds.max(seconds);
            } else {
                rows.push(Ok(Action {
                    name: format!(
                        "{verb} {}",
                        if verb == "检索" {
                            "1 个关键词"
                        } else if verb == "执行" {
                            "命令"
                        } else {
                            "文件"
                        }
                    ),
                    result: "进行中".into(),
                    seconds,
                }));
            }
            continue;
        }
        if let Some(mut action) = parse(text) {
            let verb = action.name.split_whitespace().next().unwrap_or("");
            let generic = format!(
                "{} {}",
                verb,
                match verb {
                    "执行" | "测试" => "命令",
                    "检索" => "1 个关键词",
                    "调用" => "工具",
                    _ => "文件",
                }
            );
            if let Some(previous) = rows
                .iter_mut()
                .rev()
                .filter_map(|row| row.as_mut().ok())
                .find(|previous| {
                    previous.name == action.name
                        || (previous.name == generic && previous.result == "进行中")
                })
            {
                action.seconds = action.seconds.max(previous.seconds);
                if action.result == "进行中" && previous.result != "进行中" {
                    action.result.clone_from(&previous.result);
                }
                *previous = action;
            } else {
                rows.push(Ok(action));
            }
        } else {
            rows.push(Err(line.to_string()));
        }
    }
    rows.into_iter()
        .filter_map(|row| match row {
            Ok(action) if terminal && action.result == "进行中" => None,
            Ok(action) => Some(format!(
                "{} · {}{}",
                action.name,
                action.result,
                if action.seconds >= 1 {
                    format!(" · {}s", action.seconds)
                } else {
                    String::new()
                }
            )),
            Err(text) => Some(text),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn normalize_steps(steps: &mut [TaskStep]) {
    for step in steps {
        step.summary = normalize(&step.summary, step.status);
    }
}

pub fn with_progress(summary: &str, current: Option<&str>, status: StepStatus) -> String {
    let mut summary = summary.to_string();
    if let Some(current) = current {
        for line in current.lines() {
            if !summary.lines().any(|saved| saved == line) {
                if !summary.is_empty() {
                    summary.push('\n');
                }
                summary.push_str(line);
            }
        }
    }
    normalize(&summary, status)
}

pub fn outcome(status: StepStatus) -> &'static str {
    match status {
        StepStatus::Done => " · 过",
        StepStatus::Failed => " · 失败",
        StepStatus::Skipped => " · 已跳过",
        _ => "",
    }
}

/// ASCII identifiers and filenames are indivisible; CJK characters are boundaries.
pub fn elide(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    // Keep result/duration visible even when the object does not fit.
    if let Some((head, tail)) = text.split_once(" · ") {
        let suffix = format!(" · {tail}");
        if suffix.width() < width {
            return format!("{}{}", elide(head, width - suffix.width()), suffix);
        }
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        if text[..index + ch.len_utf8()].width() + "…".width() > width {
            break;
        }
        if ch.is_whitespace() || (!ch.is_ascii() && ch.width().unwrap_or(0) > 1) {
            end = index + ch.len_utf8();
        }
    }
    format!("{}…", text[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fictional_actions_merge_timers_and_remove_terminal_process() {
        let raw = "正在等模型（inflight）\n#1 · 调用 rumi_plan · 过\n调用 rumi_plan\nview 0s\n读取 src/fiction.rs\n正在授权中\n#1 · 读取文件 fiction.rs · 过\nbash 0s\n执行 命令\nbash 1s\nbash 9s\n#1 · 执行命令 cargo test fiction · 过\nrg 0s\n检索 alpha|beta|gamma\n#1 · 检索 alpha|beta|gamma · 失败\n正在整理结果中";
        let normalized = normalize(raw, StepStatus::Done);
        assert_eq!(
            normalized,
            "读取 fiction.rs · 过\n执行 cargo test fiction · 过 · 9s\n检索 3 个关键词 · 失败"
        );
        assert_eq!(normalize(&normalized, StepStatus::Done), normalized);
    }

    #[test]
    fn fictional_model_summary_is_not_rewritten() {
        let prose = "当前：读取 fiction.rs 后确认：无需改动。\n  已定位问题，保留原始总结。";
        assert_eq!(normalize(prose, StepStatus::Done), prose);
        assert_eq!(progress_text(prose), prose);
        assert!(!is_action(prose));
    }

    #[test]
    fn fictional_incremental_updates_match_batch_normalization() {
        let updates = [
            "view 0s",
            "读取 src/fiction.rs",
            "#1 · 读取文件 fiction.rs · 过",
            "bash 0s",
            "执行 命令",
            "bash 1s",
            "bash 4s",
            "#1 · 执行 cargo test fixture · 失败",
            "#1 · 网络取证 fixture.test · 过",
            "当前：已定位差异；保留原始总结。",
        ];
        let mut summary = String::new();
        for update in updates {
            summary = normalize(&format!("{summary}\n{update}"), StepStatus::Running);
        }
        assert_eq!(
            normalize(&summary, StepStatus::Done),
            normalize(&updates.join("\n"), StepStatus::Done)
        );
        assert!(summary.contains("网络取证 fixture.test · 过"));
        assert!(!summary.contains("#1"));
    }

    #[test]
    fn fictional_elision_keeps_identifiers_whole_and_respects_cell_width() {
        let text = "修改 fictional_very_long_module.rs · 过";
        assert_eq!(elide(text, 14), "修改… · 过");
        for width in 0..text.width() {
            let clipped = elide(text, width);
            assert!(clipped.width() <= width);
            assert!(!clipped.contains("fictional_"));
        }
        assert_eq!(elide("核对虚构模块完成", 9), "核对虚构…");
        assert_eq!(
            normalize(
                "修改 fictional_modu\n#1 · 修改文件 fictional_module.rs · 过",
                StepStatus::Done
            ),
            "修改 fictional_module.rs · 过"
        );
    }
}
