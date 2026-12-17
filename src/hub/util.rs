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
        crate::clip_prefix_with_ellipsis(job.status.trim(), 24)
    } else if !job.answer.trim().is_empty() {
        crate::clip_prefix_with_ellipsis(job.answer.trim(), 24)
    } else {
        "刚开始".into()
    };
    let what = crate::clip_prefix_with_ellipsis(requirement_line(&job.goal), 12);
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

pub(super) fn room_line(full: &str, fallback: &str) -> String {
    if full.is_empty() {
        fallback.to_string()
    } else {
        full.to_string()
    }
}

/// 对外投影的执行者名字：0.3 起用户只看到一个 rumi，机器/席位/执行器沉入后台。
/// 内部匹配（让位、隐私、路由）仍用 shown_runner/runner 原值。
pub(super) fn public_runner(_job: &Job) -> String {
    RUMI.to_string()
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
    Some(hist_line_ref(h)?.project(str::to_owned))
}

pub(super) struct HistoryLine<'a> {
    from: &'a str,
    pub(super) text: &'a str,
    assistant: bool,
}

impl HistoryLine<'_> {
    pub(super) fn project(self, project: impl FnOnce(&str) -> String) -> Line {
        Line {
            from: if self.assistant {
                format!("{}·assistant", self.from)
            } else {
                self.from.to_owned()
            },
            text: project(self.text),
        }
    }
}

pub(super) fn hist_line_ref(h: &Hist) -> Option<HistoryLine<'_>> {
    match h {
        Hist::Msg {
            from, text, tag, ..
        } if !rumi_core::protocol::is_session_update_tag(tag) => Some(HistoryLine {
            from,
            text,
            assistant: false,
        }),
        Hist::Prog {
            runner,
            text,
            phase,
            turn,
            ..
        } if matches!(phase, Phase::Done | Phase::Error) && !text.trim().is_empty() => {
            let text = turn.map_or(text.as_str(), |stats| stats.without_legacy_suffix(text));
            Some(HistoryLine {
                from: runner,
                text,
                assistant: true,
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
