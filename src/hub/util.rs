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

pub(super) fn shown_runner(job: &Job) -> String {
    if job.rumi && !rumi_core::protocol::is_device_agent_target(&job.runner) {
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
    if rumi_core::protocol::is_device_agent_target(runner) {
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
    let agent = if rumi && (runner.trim().is_empty() || rumi_core::protocol::is_rumi(runner)) {
        RUMI
    } else {
        let name = runner.trim();
        if name.is_empty() {
            return runner.to_string();
        }
        name
    };
    rumi_core::protocol::device_agent_target("*", device, agent)
}

pub(super) fn job_host(job: &Job) -> &str {
    if job.host.is_empty() {
        job.runner.as_str()
    } else {
        job.host.as_str()
    }
}

pub(super) fn person_hint(raw: &str) -> &str {
    let name = raw.trim();
    if !name.starts_with('/') {
        return name;
    }
    let mut parts = name.split('/');
    let _ = parts.next();
    let person = parts.next().unwrap_or_default();
    let device = parts.next().unwrap_or_default();
    if !person.is_empty() && !device.is_empty() && valid_name(person) {
        return person;
    }
    name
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
            tool_actions,
            ..
        } if (*phase == Phase::Done && !text.trim().is_empty())
            || (matches!(phase, Phase::Done | Phase::Error) && !tool_actions.is_empty()) =>
        {
            let body = if *phase == Phase::Done {
                text.as_str()
            } else {
                "本轮未完成。"
            };
            let text = if tool_actions.is_empty() {
                body.to_string()
            } else {
                let recent = &tool_actions[tool_actions.len().saturating_sub(2)..];
                format!("本轮工具回执：{}。\n{body}", recent.join("；"))
            };
            Some(Line {
                from: format!("{runner}·copilot"),
                text,
            })
        }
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
            tag,
            task_id,
        } => Some(ServerMsg::Msg {
            id: id.clone(),
            scope: *scope,
            from: from.clone(),
            to: to.clone(),
            text: text.clone(),
            ts: *ts,
            tag: tag.clone(),
            task_id: task_id.clone(),
        }),
        _ => None,
    }
}
