use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::hash::BuildHasher;

use rumi_core::protocol::{Phase, Scope};

use super::{paint, visible, Bubble, Kind, UiState};

pub(super) struct Submission {
    scope: Scope,
    peer: Option<String>,
    local_id: String,
    id: Option<String>,
    active_job: Option<String>,
    settled_jobs: Vec<String>,
    stop_requested: bool,
    stop_sent: bool,
}

pub(super) fn message_id(ui: &UiState) -> String {
    let id = rumi_core::protocol::nid();
    let random = std::collections::hash_map::RandomState::new().hash_one(&id);
    if ui.chat_epoch.is_empty() {
        format!("{id}-{random:x}")
    } else {
        format!("chat-v1-{}-{random:x}", ui.chat_epoch)
    }
}

pub(super) fn sending(ui: &mut UiState, text: &str, id: &str) {
    let scope = Scope::Room;
    let peer = None;
    super::park_above_live(
        ui,
        Bubble {
            job_id: Some(id.into()),
            scope,
            peer: peer.clone(),
            kind: Kind::Human,
            from: ui.name.clone(),
            text: text.into(),
            details: None,
            status: String::new(),
            phase: Phase::Done,
            ts: rumi_core::protocol::now_ms(),
            tag: String::new(),
            task_id: String::new(),
        },
    );
    ui.progress.submission = Some(Submission {
        scope,
        peer,
        local_id: id.into(),
        id: None,
        active_job: None,
        settled_jobs: Vec::new(),
        stop_requested: false,
        stop_sent: false,
    });
}

pub(super) fn acknowledged(ui: &mut UiState, id: &str, scope: Scope, peer: Option<String>) {
    if let Some(submission) = &mut ui.progress.submission {
        if submission.local_id == id {
            submission.scope = scope;
            submission.peer = peer;
            submission.id = Some(id.into());
        }
    }
}

pub(super) fn forget_submission(ui: &mut UiState, id: &str) {
    if ui
        .progress
        .submission
        .as_ref()
        .is_some_and(|s| s.local_id == id)
    {
        ui.progress.submission = None;
    }
}

pub(super) fn sync_submission(ui: &mut UiState) {
    let settled = ui.progress.submission.as_ref().is_some_and(|submission| {
        ui.task_pool.as_ref().is_some_and(|pool| {
            pool.turns.iter().any(|turn| {
                turn.submission_id == submission.local_id
                    && submission.settled_jobs.contains(&turn.job_id)
            })
        })
    });
    let active_terminal = ui.progress.submission.as_ref().and_then(|submission| {
        submission.active_job.as_deref().and_then(|job_id| {
            if !job_matches_submission(ui, submission, job_id) {
                return None;
            }
            ui.bubbles.iter().rev().find(|bubble| {
                bubble.kind != Kind::Human
                    && bubble.scope == submission.scope
                    && bubble.peer == submission.peer
                    && bubble.job_id.as_deref() == Some(job_id)
            })
        })
    });
    if settled
        || active_terminal.is_some_and(|bubble| {
            matches!(
                bubble.phase,
                Phase::Done | Phase::Error | Phase::Accepted | Phase::Blocked
            )
        })
        || submission_bubble(ui).is_some_and(|bubble| {
            matches!(
                bubble.phase,
                Phase::Done | Phase::Error | Phase::Accepted | Phase::Blocked
            )
        })
    {
        ui.progress.submission = None;
    }
}

pub(super) fn settle_submission(
    ui: &mut UiState,
    id: &str,
    scope: Scope,
    peer: Option<&str>,
    phase: Phase,
) {
    if !matches!(
        phase,
        Phase::Thinking
            | Phase::Note
            | Phase::Streaming
            | Phase::Replace
            | Phase::Done
            | Phase::Error
            | Phase::Accepted
            | Phase::Blocked
    ) {
        return;
    }
    let terminal = matches!(
        phase,
        Phase::Done | Phase::Error | Phase::Accepted | Phase::Blocked
    );
    let matches_submission = ui
        .progress
        .submission
        .as_ref()
        .is_some_and(|submission| job_matches_submission(ui, submission, id));
    if let Some(submission) = &mut ui.progress.submission {
        if submission.local_id == id {
            ui.progress.submission = None;
            return;
        }
        let same_thread = submission.scope == scope && submission.peer.as_deref() == peer;
        if same_thread
            && matches_submission
            && submission.active_job.is_none()
            && matches!(
                phase,
                Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace | Phase::Done
            )
        {
            submission.active_job = Some(id.into());
        }
        if terminal
            && same_thread
            && matches_submission
            && submission.active_job.as_deref() == Some(id)
        {
            ui.progress.submission = None;
            return;
        }
        if terminal && !submission.settled_jobs.iter().any(|job| job == id) {
            submission.settled_jobs.push(id.into());
        }
    }
    sync_submission(ui);
}

fn job_matches_submission(ui: &UiState, submission: &Submission, job_id: &str) -> bool {
    ui.task_pool.as_ref().is_none_or(|pool| {
        pool.turns
            .iter()
            .any(|turn| turn.job_id == job_id && turn.submission_id == submission.local_id)
    })
}

pub(super) fn active_submission_job(ui: &UiState) -> Option<&str> {
    let bubble = submission_bubble(ui)?;
    matches!(
        bubble.phase,
        Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
    )
    .then_some(())
    .and(bubble.job_id.as_deref())
}

pub(super) fn submission_job(ui: &UiState) -> Option<&str> {
    let submission = ui.progress.submission.as_ref()?;
    match &ui.task_pool {
        Some(pool) => pool.turns.iter().rev().find_map(|turn| {
            (turn.submission_id == submission.local_id
                && !submission.settled_jobs.contains(&turn.job_id))
            .then_some(turn.job_id.as_str())
        }),
        None => active_submission_job(ui),
    }
}

pub(super) fn pending_stop(ui: &UiState) -> bool {
    ui.progress
        .submission
        .as_ref()
        .is_some_and(|s| s.stop_requested && !s.stop_sent)
}

pub(super) fn request_submission_stop(ui: &mut UiState) {
    if let Some(submission) = &mut ui.progress.submission {
        submission.stop_requested = true;
    }
}

pub(super) fn submission_stop_sent(ui: &mut UiState) {
    if let Some(submission) = &mut ui.progress.submission {
        submission.stop_sent = true;
    }
}

fn submission_bubble(ui: &UiState) -> Option<&Bubble> {
    let submission = ui.progress.submission.as_ref()?;
    if let Some(job_id) = submission
        .active_job
        .as_deref()
        .filter(|id| job_matches_submission(ui, submission, id))
    {
        if let Some(bubble) = ui.bubbles.iter().rev().find(|bubble| {
            bubble.kind != Kind::Human
                && bubble.scope == submission.scope
                && bubble.peer == submission.peer
                && bubble.job_id.as_deref() == Some(job_id)
                && matches!(
                    bubble.phase,
                    Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
                )
        }) {
            return Some(bubble);
        }
    }
    ui.bubbles
        .iter()
        .enumerate()
        .filter(|(_, bubble)| {
            bubble.kind != Kind::Human
                && bubble.scope == submission.scope
                && bubble.peer == submission.peer
                && ui.task_pool.as_ref().is_some_and(|pool| {
                    pool.turns.iter().any(|turn| {
                        bubble.job_id.as_deref() == Some(turn.job_id.as_str())
                            && turn.submission_id == submission.local_id
                    })
                })
        })
        .max_by_key(|(index, bubble)| (bubble.ts, *index))
        .map(|(_, bubble)| bubble)
}

fn submission_status(ui: &UiState) -> Option<&str> {
    ui.progress.submission.as_ref().and_then(|submission| {
        if let Some(bubble) = submission_bubble(ui) {
            if bubble.status.is_empty() {
                Some("处理中")
            } else {
                Some(bubble.status.as_str())
            }
        } else if submission.id.is_some() {
            // 已收件但还没关联到执行气泡：@执行器的语义路由、派单排队都落在这段。
            // 给一个活动态文案，免得转圈旁一直停在「已收件」像卡住。
            Some("正在理解请求")
        } else {
            Some("等待 Hub 收件")
        }
    })
}

pub(super) fn latest_dialogue(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .enumerate()
        .filter(|(_, b)| b.kind == Kind::Human && visible(b))
        .max_by_key(|(i, b)| (b.ts, *i))
        .map(|(_, b)| b)
        .or_else(|| {
            ui.bubbles
                .iter()
                .enumerate()
                .filter(|(_, b)| b.kind == Kind::Llm && visible(b))
                .max_by_key(|(i, b)| (b.ts, *i))
                .map(|(_, b)| b)
        })
}

pub(super) fn show_process(ui: &UiState, bubble: &Bubble, latest: Option<&Bubble>) -> bool {
    if bubble.kind != Kind::Llm || !matches!(bubble.phase, Phase::Thinking | Phase::Streaming) {
        return true;
    }
    let Some(latest) = latest else {
        return false;
    };
    if latest.kind == Kind::Llm {
        return bubble.job_id == latest.job_id;
    }
    let Some(submission_id) = latest.job_id.as_deref() else {
        return bubble.ts >= latest.ts;
    };
    if ui.progress.submission.as_ref().is_some_and(|submission| {
        submission.local_id == submission_id
            && submission.active_job.as_deref() == bubble.job_id.as_deref()
    }) {
        return true;
    }
    // Unknown correlation (including old hubs) must not resurrect historical work.
    ui.task_pool.as_ref().is_some_and(|pool| {
        pool.turns.iter().any(|turn| {
            bubble.job_id.as_deref() == Some(turn.job_id.as_str())
                && turn.submission_id == submission_id
        })
    })
}

pub(super) fn pool_bubble(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .filter(|bubble| {
            bubble.kind == Kind::Llm
                && visible(bubble)
                && matches!(
                    bubble.phase,
                    Phase::Thinking | Phase::Streaming | Phase::Replace | Phase::Note
                )
                && ui.task_pool.as_ref().is_some_and(|pool| {
                    pool_active(pool)
                        && pool
                            .turns
                            .iter()
                            .any(|turn| bubble.job_id.as_deref() == Some(turn.job_id.as_str()))
                })
        })
        .max_by_key(|bubble| bubble.ts)
}

fn pool_active(pool: &rumi_core::protocol::TaskPool) -> bool {
    if pool.devices.is_empty() {
        pool.slots.iter().any(Option::is_some)
    } else {
        pool.devices
            .iter()
            .flat_map(|device| &device.slots)
            .any(|slot| slot.state.is_some())
    }
}

pub(super) fn pool_line(ui: &UiState, width: u16) -> Line<'static> {
    let cols = width as usize;
    let indent = unicode_width::UnicodeWidthStr::width(paint::PROMPT).saturating_sub(1);
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let submission = submission_status(ui);
    let active = ui.task_pool.as_ref().is_some_and(pool_active);
    if submission.is_some() || active {
        let bubble = pool_bubble(ui);
        spans.push(Span::raw(" "));
        spans.extend(spotlight_spans(
            ui,
            &super::transcript::working_line(
                ui,
                submission.unwrap_or_else(|| bubble.map(|b| b.status.as_str()).unwrap_or("")),
            ),
        ));
    }
    Line::from(paint::clip_spans(spans, cols)).left_aligned()
}

/// 加载行扫光：按字分亮度，亮段随真实时间从左往右移，其余字保持暗。只用现有亮度档。
/// 帧位只看时钟，每 80 毫秒走一格；滚动、按键等引起的重绘不会让它变快。
fn spotlight_spans(ui: &UiState, text: &str) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    // 亮心从行首左侧外进入，走到行尾右侧外再从头开始。
    let period = n + 8;
    let step = (rumi_core::protocol::now_ms() / 80) as usize;
    let center = (step % period.max(1)) as isize - 4;
    let p = &ui.palette;
    let mut out: Vec<(ratatui::style::Color, String)> = Vec::new();
    for (i, ch) in chars.iter().enumerate() {
        let color = match (i as isize - center).unsigned_abs() {
            0 | 1 => p.self_corner,
            2 => p.body,
            3 => p.summary,
            4 => p.mist,
            _ => p.dim,
        };
        match out.last_mut() {
            Some((c, s)) if *c == color => s.push(*ch),
            _ => out.push((color, ch.to_string())),
        }
    }
    out.into_iter()
        .map(|(color, s)| Span::styled(s, Style::default().fg(color)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已收件但还没关联到执行气泡（@执行器路由、派单排队）：显示活动态，
    /// 不再停在静止的「已收件」让用户以为卡住。
    #[test]
    fn acknowledged_submission_without_job_shows_active_understanding() {
        let mut ui = super::super::state::bare("smc");
        sending(&mut ui, "@copilot 你好", "chat-v1-x");
        assert_eq!(submission_status(&ui), Some("等待 Hub 收件"));
        acknowledged(&mut ui, "chat-v1-x", Scope::Room, None);
        assert_eq!(submission_status(&ui), Some("正在理解请求"));
    }
}
