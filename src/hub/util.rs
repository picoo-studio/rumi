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
    let what = clip_chars(job.text.trim(), 12);
    if what.is_empty() {
        step
    } else {
        format!("「{what}」{step}")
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
    if crate::protocol::is_rumi(name) {
        return Some(RUMI.to_string());
    }
    valid_name(name).then(|| name.to_string())
}

pub(super) fn shown_runner(job: &Job) -> String {
    if job.rumi {
        RUMI.to_string()
    } else {
        job.runner.clone()
    }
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
        } if *phase == Phase::Done => Some(Line {
            from: format!("{runner}·copilot"),
            text: text.clone(),
        }),
        _ => None,
    }
}
