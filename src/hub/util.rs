//! Hub util responsibility.

use super::*;

pub(super) fn image_caption(text: &str, images: &[Image]) -> String {
    if images.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n[图片 ×{}]", images.len())
    }
}
pub(super) fn job_matches_clear(job: &Job, scope: Scope, a: &str, b: &str) -> bool {
    if job.scope != scope {
        return false;
    }
    if scope == Scope::Room {
        return true;
    }
    let to = job.to.as_deref().unwrap_or("");
    (job.asker == a && to == b) || (job.asker == b && to == a)
}

pub(super) fn pair(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}\0{b}")
    } else {
        format!("{b}\0{a}")
    }
}

pub(super) fn progress_line(job: &Job) -> String {
    let step = if !job.status.trim().is_empty() {
        clip_chars(job.status.trim(), 24)
    } else if !job.answer.trim().is_empty() {
        clip_chars(job.answer.trim(), 24)
    } else {
        "刚开始".into()
    };
    let what = clip_chars(requirement_line(&job.goal), 12);
    if what.is_empty() {
        step
    } else {
        format!("「{what}」{step}")
    }
}

fn requirement_line(text: &str) -> &str {
    let mut text = text.trim();
    loop {
        let next = ["原任务：", "原始需求：", "任务需求："]
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix));
        match next {
            Some(rest) => text = rest.trim_start(),
            None => return text.lines().next().unwrap_or("").trim(),
        }
    }
}

pub(super) fn clip_chars(s: &str, n: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= n {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub(super) fn room_line(full: &str, fallback: &str) -> String {
    let public = crate::agent::job_loop::public_text(full);
    if public.is_empty() {
        fallback.to_string()
    } else {
        public
    }
}

pub(super) fn terminal_line(job: &Job, full: &str, fallback: &str) -> String {
    if job.review_of.is_empty() {
        room_line(full, fallback)
    } else {
        crate::agent::job_loop::public_text(full)
    }
}

pub(super) fn canon_agent(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if crate::protocol::is_device_agent_target(name) {
        return Some(name.to_string());
    }
    if crate::protocol::is_rumi(name) {
        return Some(RUMI.to_string());
    }
    valid_name(name).then(|| name.to_string())
}

pub(super) fn shown_runner(job: &Job) -> String {
    if job.rumi && !crate::protocol::is_device_agent_target(&job.runner) {
        RUMI.to_string()
    } else {
        job.runner.clone()
    }
}

/// 续跑/resume 钉住原执行设备和 runner，避免按同名 agent 重新选设备。
pub(super) fn pinned_runner(job: &Job) -> String {
    pinned_runner_parts(&job.runner, &job.execution_device, job.rumi)
}

pub(super) fn pinned_runner_parts(runner: &str, execution_device: &str, rumi: bool) -> String {
    if crate::protocol::is_device_agent_target(runner) {
        return runner.to_string();
    }
    let device = execution_device.trim();
    if device.is_empty() {
        return if rumi {
            RUMI.to_string()
        } else {
            runner.trim().to_string()
        };
    }
    let agent = if rumi && (runner.trim().is_empty() || crate::protocol::is_rumi(runner)) {
        RUMI
    } else {
        let name = runner.trim();
        if name.is_empty() {
            return runner.to_string();
        }
        name
    };
    crate::protocol::device_agent_target("*", device, agent)
}

pub(super) fn job_host(job: &Job) -> &str {
    if job.host.is_empty() {
        job.runner.as_str()
    } else {
        job.host.as_str()
    }
}

pub(super) fn settled_hist(h: &Hist) -> bool {
    !matches!(
        h,
        Hist::Prog {
            phase: Phase::Note | Phase::Pulse,
            ..
        }
    )
}

pub(super) fn hist_line(h: &Hist) -> Option<Line> {
    match h {
        Hist::Msg { from, text, .. } => Some(Line {
            from: from.clone(),
            text: text.clone(),
        }),
        Hist::Prog {
            runner,
            text,
            phase,
            ..
        } if *phase == Phase::Done && !text.trim().is_empty() => Some(Line {
            from: format!("{runner}·copilot"),
            text: text.clone(),
        }),
        _ => None,
    }
}

/// Client ids are replay keys. Anything else gets a fresh hub id, same as before.
pub(super) fn accept_line_id(raw: &str) -> String {
    let id = raw.trim();
    if (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        id.to_string()
    } else {
        nid()
    }
}

pub(super) fn stored_msg(item: &Hist) -> Option<ServerMsg> {
    match item {
        Hist::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
        } => Some(ServerMsg::Msg {
            id: id.clone(),
            scope: *scope,
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
            ts: *ts,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_reads_the_requirement_after_nested_template_prefixes() {
        assert_eq!(
            requirement_line("原任务：\n原始需求：\n修复边界\n下一步"),
            "修复边界"
        );
        assert_eq!(requirement_line("任务需求：检查状态\n更多要求"), "检查状态");
    }

    #[test]
    fn summary_keeps_plain_first_lines_and_handles_empty_templates() {
        assert_eq!(requirement_line("  检查队列\n第二行"), "检查队列");
        assert_eq!(requirement_line("原任务：\n"), "");
        assert_eq!(requirement_line(""), "");
    }

    #[test]
    fn hist_line_skips_empty_done_terminal() {
        assert!(hist_line(&Hist::Prog {
            job_id: "j".into(),
            scope: Scope::Room,
            asker: "a".into(),
            runner: "worker".into(),
            to: None,
            phase: Phase::Done,
            text: String::new(),
            ts: 1,
        })
        .is_none());
        assert!(hist_line(&Hist::Prog {
            job_id: "j".into(),
            scope: Scope::Room,
            asker: "a".into(),
            runner: "worker".into(),
            to: None,
            phase: Phase::Done,
            text: "已完成".into(),
            ts: 1,
        })
        .is_some());
    }

    #[test]
    fn pinned_runner_keeps_qualified_target_and_pins_device() {
        assert_eq!(
            pinned_runner_parts("*/fiction-indigo/fiction-worker", "fiction-copper", false),
            "*/fiction-indigo/fiction-worker"
        );
        assert_eq!(
            pinned_runner_parts("fiction-worker", "fiction-indigo", false),
            crate::protocol::device_agent_target("*", "fiction-indigo", "fiction-worker")
        );
        assert_eq!(
            pinned_runner_parts("fiction-worker", "", false),
            "fiction-worker"
        );
    }
}
