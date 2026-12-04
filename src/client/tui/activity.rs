use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasher;

use rumi_core::protocol::{Phase, Scope, TaskPoolSlot};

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

pub(super) fn message_id() -> String {
    let id = rumi_core::protocol::nid();
    let random = std::collections::hash_map::RandomState::new().hash_one(&id);
    format!("{id}-{random:x}")
}

pub(super) fn sending(ui: &mut UiState, text: &str, room: bool, id: &str) {
    let peer = if room {
        None
    } else {
        match &ui.view {
            super::View::Room => None,
            super::View::Dm(peer) => Some(peer.clone()),
        }
    };
    let scope = if peer.is_some() {
        Scope::Dm
    } else {
        Scope::Room
    };
    super::park_above_live(
        ui,
        Bubble {
            job_id: Some(id.into()),
            scope,
            peer: peer.clone(),
            kind: Kind::Human,
            from: ui.name.clone(),
            text: text.into(),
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

pub(super) fn acknowledged(ui: &mut UiState, id: &str, scope: Scope) {
    if let Some(submission) = &mut ui.progress.submission {
        if submission.local_id == id && submission.scope == scope {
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
        let visible = match &ui.view {
            super::View::Room => submission.scope == Scope::Room,
            super::View::Dm(peer) => submission.peer.as_ref() == Some(peer),
        };
        if !visible {
            return None;
        }
        if let Some(bubble) = submission_bubble(ui) {
            if bubble.status.is_empty() {
                Some("处理中")
            } else {
                Some(bubble.status.as_str())
            }
        } else if submission.id.is_some() {
            Some("处理中")
        } else {
            Some("发送中")
        }
    })
}

pub(super) fn latest_dialogue(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .enumerate()
        .filter(|(_, b)| b.kind == Kind::Human && visible(b, ui))
        .max_by_key(|(i, b)| (b.ts, *i))
        .map(|(_, b)| b)
        .or_else(|| {
            ui.bubbles
                .iter()
                .enumerate()
                .filter(|(_, b)| b.kind == Kind::Llm && visible(b, ui))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dm_ack_keeps_submission_visible_until_terminal() {
        let mut ui = crate::client::tui::tests::sample();
        ui.view = crate::client::tui::View::Dm("bob".into());
        sending(&mut ui, "fictional ask", false, "local-1");
        acknowledged(&mut ui, "local-1", Scope::Dm);
        assert!(ui.progress.submission.is_some());
        settle_submission(&mut ui, "job-1", Scope::Dm, Some("bob"), Phase::Thinking);
        assert_eq!(
            ui.progress
                .submission
                .as_ref()
                .and_then(|submission| submission.active_job.as_deref()),
            Some("job-1")
        );
        settle_submission(&mut ui, "job-1", Scope::Dm, Some("bob"), Phase::Done);
        assert!(ui.progress.submission.is_none());
    }

    #[test]
    fn room_submission_keeps_visible_until_terminal() {
        let mut ui = crate::client::tui::tests::sample();
        sending(&mut ui, "fictional ask", true, "local-2");
        acknowledged(&mut ui, "local-2", Scope::Room);
        settle_submission(&mut ui, "job-2", Scope::Room, None, Phase::Thinking);
        assert_eq!(
            ui.progress
                .submission
                .as_ref()
                .and_then(|submission| submission.active_job.as_deref()),
            Some("job-2")
        );
        settle_submission(&mut ui, "job-2", Scope::Room, None, Phase::Done);
        assert!(ui.progress.submission.is_none());
    }

    #[test]
    fn in_progress_line_omits_person_name_and_separator_dot() {
        let mut ui = crate::client::tui::tests::sample();
        ui.task_pool = Some(rumi_core::protocol::TaskPool {
            slots: vec![Some(rumi_core::protocol::ExecutionState::Running)],
            devices: Vec::new(),
            queued: 0,
            turns: vec![rumi_core::protocol::LiveTurn {
                job_id: "j".into(),
                submission_id: "submission-1".into(),
            }],
        });

        let line = pool_line(&ui, 80)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();

        assert_eq!(line, " ● ◓ 正在思考中");
        assert!(!line.contains("bob"));
    }
}

pub(super) fn pool_bubble(ui: &UiState) -> Option<&Bubble> {
    ui.bubbles
        .iter()
        .filter(|bubble| {
            bubble.kind == Kind::Llm
                && visible(bubble, ui)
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
    let reserve = if submission.is_some() || active {
        14
    } else {
        0
    };
    spans.extend(pool_spans_for_width(
        ui,
        cols.saturating_sub(indent + reserve),
    ));
    if submission.is_some() || active {
        let bubble = pool_bubble(ui);
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            super::transcript::working_line(
                ui,
                submission.unwrap_or_else(|| bubble.map(|b| b.status.as_str()).unwrap_or("")),
            ),
            Style::default().fg(ui.palette.self_corner),
        ));
    }
    Line::from(paint::clip_spans(spans, cols)).left_aligned()
}

pub(super) fn pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    if ui
        .task_pool
        .as_ref()
        .is_some_and(|pool| !pool.devices.is_empty())
    {
        return device_pool_spans(ui);
    }
    legacy_pool_spans(ui)
}

fn pool_spans_for_width(ui: &UiState, _max_width: usize) -> Vec<Span<'static>> {
    pool_spans(ui)
}

fn legacy_pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    let Some(pool) = ui.task_pool.as_ref() else {
        return Vec::new();
    };
    if pool.slots.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let slots = pool.slots.as_slice();
    for (i, slot) in slots.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("/", Style::default().fg(ui.palette.dim)));
        }
        let (symbol, color) = if slot.is_some() {
            ("●", ui.palette.accent)
        } else {
            ("○", ui.palette.dim)
        };
        spans.push(Span::styled(symbol, Style::default().fg(color)));
    }
    spans
}

fn device_pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    fn base_device_name(label: &str) -> &str {
        label.split_once(" 超额").map_or(label, |(base, _)| base)
    }

    let mut spans = Vec::new();
    let Some(pool) = &ui.task_pool else {
        return legacy_pool_spans(ui);
    };

    let mut owners_by_device: HashMap<&str, Vec<&str>> = HashMap::new();
    for seat in &ui.devices {
        if seat.name.is_empty() || seat.device.is_empty() {
            continue;
        }
        let owners = owners_by_device.entry(seat.device.as_str()).or_default();
        if !owners.iter().any(|owner| *owner == seat.name.as_str()) {
            owners.push(seat.name.as_str());
        }
    }
    let mut owner_pick: HashMap<&str, usize> = HashMap::new();
    let mut grouped: BTreeMap<String, (bool, Vec<TaskPoolSlot>)> = BTreeMap::new();
    for device in &pool.devices {
        let label = base_device_name(&device.name);
        let name = owners_by_device.get(label).and_then(|owners| {
            if owners.is_empty() {
                return None;
            }
            let index = owner_pick.entry(label).or_insert(0);
            let picked = owners[*index % owners.len()];
            *index += 1;
            Some(picked.to_string())
        });
        let key = name.unwrap_or_else(|| device.name.clone());
        let entry = grouped.entry(key).or_insert_with(|| (false, Vec::new()));
        entry.0 |= device.online;
        entry.1.extend(device.slots.iter().cloned());
    }
    if grouped.values().all(|(_, slots)| slots.is_empty()) {
        return legacy_pool_spans(ui);
    }

    let mut rendered = 0usize;
    for (name, (online, slots)) in grouped {
        if name.is_empty() && slots.is_empty() {
            continue;
        }
        if rendered > 0 {
            spans.push(Span::raw("  "));
        }
        let name_color = if online {
            ui.palette.self_corner
        } else {
            ui.palette.dim
        };
        spans.push(Span::styled(name, Style::default().fg(name_color)));
        spans.push(Span::raw(" "));
        for slot in slots {
            let (symbol, color) = if slot.state.is_some() {
                (
                    "●",
                    if online {
                        ui.palette.accent
                    } else {
                        ui.palette.dim
                    },
                )
            } else {
                ("○", ui.palette.dim)
            };
            spans.push(Span::styled(symbol, Style::default().fg(color)));
        }
        rendered += 1;
    }
    if spans.is_empty() {
        legacy_pool_spans(ui)
    } else {
        spans
    }
}
