//! 仅保留通用文本工具；不再维护 AI 上下文注入体系。

pub(crate) const DEFAULT_AGENT: &str = include_str!("../../agents/rumi.md");
pub(crate) const TASK_FROM: &str = "[rumi task state]";
pub(crate) const PRIOR_BODY_CHARS: usize = 1_600;

pub(crate) fn init_agent(dir: &std::path::Path) -> std::io::Result<()> {
    let target = dir.join("agents").join("rumi.md");
    match std::fs::symlink_metadata(&target) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("agents")
        .join("rumi.md");
    let source = std::fs::canonicalize(&source).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("无法找到 rumi agent 权威源 {}: {e}", source.display()),
        )
    })?;
    std::fs::create_dir_all(dir.join("agents"))?;
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&source, &target);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&source, &target);
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

pub(crate) fn section_from(body: &str, name: &str) -> Result<String, String> {
    let heading = format!("## {name}");
    let mut lines = body.lines().skip_while(|line| *line != heading);
    lines.next();
    let text = lines
        .take_while(|line| !line.starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("agents/rumi.md 缺少非空的 {name} 描述"));
    }
    Ok(format!("{text}\n"))
}

/// Keep preface separate from message body in logs.
pub(crate) fn split_turn(prompt: &str) -> (&str, &str) {
    if !prompt.starts_with("身份:\n")
        && !prompt.starts_with("你的名字是 ")
        && !prompt.starts_with("角色:\n")
    {
        return ("", prompt);
    }
    let boundary = [
        "最近消息:\n",
        "当前消息（来自 ",
        "前一段:\n",
        "上一轮:\n",
        crate::prefs::INJECTION_HEADER,
    ]
    .iter()
    .filter_map(|marker| prompt.find(marker))
    .min();
    boundary.map_or(("", prompt), |at| prompt.split_at(at))
}

pub(crate) fn prior_section(summary: Option<&str>, asked: bool, excerpt: Option<&str>) -> String {
    if summary.is_none() && !asked {
        return String::new();
    }
    let mut s = String::from("上一轮:\n");
    match summary {
        Some(line) => push_block(&mut s, line),
        None => s.push_str("还没有上一轮。\n"),
    }
    if !asked {
        return s;
    }
    s.push_str("上一轮摘录:\n");
    match excerpt.map(str::trim).filter(|b| !b.is_empty()) {
        Some(body) => push_block(&mut s, body),
        None => s.push_str("（没有可附的摘录。）\n"),
    }
    s
}

pub(crate) fn prior_progress(prior: &str, stopped: bool, log: &str) -> String {
    let log = log.trim();
    if log.is_empty() {
        if prior.is_empty() {
            return String::new();
        }
        let state = if stopped {
            "前一段已停"
        } else {
            "前一段还在进行"
        };
        return format!("前一段:\n{state}。进度：{prior}\n");
    }
    let state = if stopped {
        "前一段已停。\n"
    } else {
        "前一段还在进行。\n"
    };
    format!("前一段:\n{state}运行日志:\n{log}\n")
}

pub(crate) fn clip_head(s: &str, max: usize) -> String {
    if max == 0 || s.is_empty() {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let keep = max - 1;
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

pub(crate) fn clip_ends(s: &str, max: usize) -> String {
    if max == 0 || s.is_empty() {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let keep = max - 1;
    let head_n = keep / 2;
    let tail_n = keep - head_n;
    let mut out: String = s.chars().take(head_n).collect();
    out.push('…');
    if tail_n > 0 {
        out.extend(s.chars().skip(count - tail_n));
    }
    out
}

fn push_block(out: &mut String, block: &str) {
    out.push_str(block);
    if !block.ends_with('\n') {
        out.push('\n');
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn init_restores_missing_entry_and_preserves_existing_entries() {
        let data = crate::test_util::scratch();
        let target = data.join("agents/rumi.md");
        init_agent(&data).unwrap();
        assert!(std::fs::symlink_metadata(&target).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), DEFAULT_AGENT);
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "custom duty").unwrap();
        init_agent(&data).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "custom duty");
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(data.join("missing"), &target).unwrap();
        init_agent(&data).unwrap();
        assert_eq!(std::fs::read_link(&target).unwrap(), data.join("missing"));
        std::fs::remove_dir_all(data).unwrap();
    }
}
