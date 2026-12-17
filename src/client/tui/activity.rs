use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::{BTreeMap, HashMap};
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
    // 对话页的设备情况已挪到版本号下方竖排；笔记详情＋对话没有版本号行，仍留在原位。
    // 两边都只在有任务在跑时显示设备。
    if ui.tasks.page != super::tasks::Page::Current && active {
        spans.extend(pool_spans(ui));
    }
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

/// 设备池一格：显示名、是否在线、每格是否占用。
///
/// 分组键是设备身份 `owner/device`：同机两个 agent 机名相同，只按名字分组会把第 n 条
/// 同名条目贴给第 n 个 owner，快照顺序一翻就变成闪烁。
fn pool_device_cells<'a>(
    pool_devices: &[rumi_core::protocol::TaskPoolDevice],
    seats: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, bool, Vec<bool>)> {
    fn base_device_name(label: &str) -> &str {
        label.split_once(" 超额").map_or(label, |(base, _)| base)
    }

    // 同一台机器上每个 agent 各是一条 seat：node 不同、机名相同。
    let mut owner_by_node: HashMap<String, String> = HashMap::new();
    // 旧 hub 不下发 node，按机名回退，保持单 agent 机器的显示不变。
    let mut owner_by_machine: HashMap<String, String> = HashMap::new();
    for (name, device) in seats {
        if name.is_empty() || device.is_empty() {
            continue;
        }
        owner_by_node
            .entry(rumi_core::protocol::device_agent_target(name, device, ""))
            .or_insert_with(|| name.to_string());
        owner_by_machine
            .entry(device.to_string())
            .or_insert_with(|| name.to_string());
    }

    let mut grouped: BTreeMap<(String, String), (bool, Vec<bool>)> = BTreeMap::new();
    for device in pool_devices {
        let node = device.node.trim();
        let identity = if node.is_empty() {
            base_device_name(&device.name).to_string()
        } else {
            node.to_string()
        };
        let owner = if node.is_empty() {
            owner_by_machine.get(&identity)
        } else {
            owner_by_node.get(&identity)
        };
        let label = owner.cloned().unwrap_or_else(|| device.name.clone());
        let entry = grouped
            .entry((label, identity))
            .or_insert_with(|| (false, Vec::new()));
        entry.0 |= device.online;
        entry
            .1
            .extend(device.slots.iter().map(|slot| slot.state.is_some()));
    }
    grouped
        .into_iter()
        .map(|((label, _), (online, occupied))| (label, online, occupied))
        .collect()
}

fn device_cell_spans(
    ui: &UiState,
    name: String,
    online: bool,
    occupied: Vec<bool>,
) -> Vec<Span<'static>> {
    let name_color = if online {
        ui.palette.self_corner
    } else {
        ui.palette.dim
    };
    let mut spans = vec![
        Span::styled(name, Style::default().fg(name_color)),
        Span::raw(" "),
    ];
    for occupied_slot in occupied {
        let (symbol, color) = if occupied_slot {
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
    spans
}

fn device_pool_spans(ui: &UiState) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let Some(pool) = &ui.task_pool else {
        return legacy_pool_spans(ui);
    };

    let cells = pool_device_cells(
        &pool.devices,
        ui.devices
            .iter()
            .map(|seat| (seat.name.as_str(), seat.device.as_str())),
    );
    if cells.iter().all(|(_, _, occupied)| occupied.is_empty()) {
        return legacy_pool_spans(ui);
    }

    for (name, online, occupied) in cells {
        if name.is_empty() && occupied.is_empty() {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.extend(device_cell_spans(ui, name, online, occupied));
    }
    if spans.is_empty() {
        legacy_pool_spans(ui)
    } else {
        spans
    }
}

/// 设备运行情况竖排：一台设备一行（名字 + 执行池），右对齐挂在版本号下方。
/// 只在有任务在跑时出现，空闲时整块不画，把行还给对话正文。
/// 没有设备快照的旧 hub 退回单行槽位，位置不变。
pub(super) fn pool_device_lines(ui: &UiState, width: u16) -> Vec<Line<'static>> {
    let cols = width as usize;
    if cols == 0 {
        return Vec::new();
    }
    let Some(pool) = &ui.task_pool else {
        return Vec::new();
    };
    if !pool_active(pool) {
        return Vec::new();
    }
    let cells = pool_device_cells(
        &pool.devices,
        ui.devices
            .iter()
            .map(|seat| (seat.name.as_str(), seat.device.as_str())),
    );
    let mut lines = Vec::new();
    if cells.iter().all(|(_, _, occupied)| occupied.is_empty()) {
        let spans = legacy_pool_spans(ui);
        if spans.is_empty() {
            return Vec::new();
        }
        return vec![Line::from(paint::clip_spans(spans, cols)).right_aligned()];
    }
    for (name, online, occupied) in cells {
        if name.is_empty() && occupied.is_empty() {
            continue;
        }
        let spans = device_cell_spans(ui, name, online, occupied);
        lines.push(Line::from(paint::clip_spans(spans, cols)).right_aligned());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumi_core::protocol::{ExecutionState, TaskPoolDevice, TaskPoolSlot};

    const SEATS: [(&str, &str); 3] = [
        ("archive-agent", "briefguodeMac-Studio"),
        ("mac", "briefguodeMac-Studio"),
        ("smc", "SMC20502"),
    ];

    fn device(name: &str, node: &str, online: bool, occupied: &[bool]) -> TaskPoolDevice {
        TaskPoolDevice {
            name: name.to_string(),
            node: node.to_string(),
            online,
            capacity: occupied.len(),
            slots: occupied
                .iter()
                .map(|occupied| TaskPoolSlot {
                    state: occupied.then_some(ExecutionState::Running),
                    task_id: occupied.then(|| "job".to_string()),
                })
                .collect(),
        }
    }

    fn cells(devices: &[TaskPoolDevice]) -> Vec<(String, bool, Vec<bool>)> {
        pool_device_cells(devices, SEATS.into_iter())
    }

    /// 同机双 agent：名字各归各位，槽位占用跟着身份走。
    #[test]
    fn same_machine_agents_keep_their_own_name_and_slots() {
        let archive_agent = device(
            "briefguodeMac-Studio",
            "archive-agent/briefguodeMac-Studio",
            true,
            &[true, false],
        );
        let mac = device(
            "briefguodeMac-Studio",
            "mac/briefguodeMac-Studio",
            true,
            &[false, false],
        );
        assert_eq!(
            cells(&[archive_agent, mac]),
            vec![
                ("archive-agent".to_string(), true, vec![true, false]),
                ("mac".to_string(), true, vec![false, false]),
            ]
        );
    }

    /// 打乱输入顺序 N 次，渲染出的（名字, 槽位占用）配对恒定：不再随快照顺序翻。
    #[test]
    fn shuffled_device_order_keeps_name_slot_pairs() {
        let base = vec![
            device(
                "briefguodeMac-Studio",
                "archive-agent/briefguodeMac-Studio",
                true,
                &[true, false],
            ),
            device(
                "briefguodeMac-Studio",
                "mac/briefguodeMac-Studio",
                true,
                &[false, true],
            ),
            device("SMC20502", "smc/SMC20502", true, &[false]),
        ];
        let expected = vec![
            ("archive-agent".to_string(), true, vec![true, false]),
            ("mac".to_string(), true, vec![false, true]),
            ("smc".to_string(), true, vec![false]),
        ];
        assert_eq!(cells(&base), expected);
        for round in 0..24usize {
            let mut shuffled = base.clone();
            // 固定公式的伪随机排列：每轮给一个不同的输入顺序。
            let mut seed = (round as u64 + 1).wrapping_mul(6364136223846793005);
            for i in (1..shuffled.len()).rev() {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let j = (seed >> 33) as usize % (i + 1);
                shuffled.swap(i, j);
            }
            assert_eq!(cells(&shuffled), expected, "round {round}");
        }
    }

    /// 旧 hub 不带 node：退回按机名归属，单 agent 机器的显示不变。
    #[test]
    fn legacy_hub_without_node_falls_back_to_machine_name() {
        let legacy = device("briefguodeMac-Studio", "", true, &[true]);
        assert_eq!(
            pool_device_cells(&[legacy], SEATS.into_iter()),
            vec![("archive-agent".to_string(), true, vec![true])]
        );
    }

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

    /// 设备运行情况竖排在版本号下方：一台设备一行、右对齐，不再压在输入框上方。
    #[test]
    fn device_pool_stacks_under_the_version_right_aligned() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ui = pool_ui(true);
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..20)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let version = rows
            .iter()
            .position(|row| row.contains("Rumi v"))
            .expect("版本号行");
        let first = rows[version + 1].trim_end();
        let second = rows[version + 2].trim_end();
        assert!(first.contains("mac") && first.ends_with("●○○"), "{first:?}");
        assert!(second.contains("smc") && second.ends_with('○'), "{second:?}");
        assert_eq!(
            first.chars().count(),
            second.chars().count(),
            "两行应右对齐到同一列"
        );
        assert_eq!(
            ui.transcript_origin.1,
            (version + 3) as u16,
            "对话正文应让出设备行"
        );
        let composer = rows
            .iter()
            .position(|row| row.contains(paint::PROMPT.trim()))
            .expect("输入框行");
        assert!(
            !rows[composer - 1].contains("mac") && !rows[composer - 1].contains("smc"),
            "输入框上方不应再出现设备名：{:?}",
            rows[composer - 1]
        );
    }

    fn pool_ui(running: bool) -> UiState {
        use rumi_core::protocol::{Device, TaskPool};

        let mut ui = super::super::state::bare("tester");
        ui.devices = SEATS
            .iter()
            .map(|(name, machine)| Device {
                name: (*name).to_string(),
                device: (*machine).to_string(),
                ..Default::default()
            })
            .collect();
        ui.task_pool = Some(TaskPool {
            slots: vec![None, None, None],
            devices: vec![
                device(
                    "briefguodeMac-Studio",
                    "mac/briefguodeMac-Studio",
                    true,
                    &[running, false, false],
                ),
                device("SMC20502", "smc/SMC20502", true, &[false]),
            ],
            queued: 0,
            turns: Vec::new(),
        });
        ui
    }

    /// 没有任务在跑时整块不画：版本号下方不留设备行，正文回到原位。
    #[test]
    fn idle_pool_hides_the_device_block() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut ui = pool_ui(false);
        assert!(pool_device_lines(&ui, 80).is_empty());
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| super::super::frame::draw(frame, &mut ui))
            .unwrap();
        let buf = terminal.backend().buffer();
        let rows: Vec<String> = (0..20)
            .map(|y| (0..80).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let version = rows
            .iter()
            .position(|row| row.contains("Rumi v"))
            .expect("版本号行");
        assert!(
            !rows.iter().any(|row| row.contains("smc")),
            "空闲时不应出现设备名：{rows:?}"
        );
        assert_eq!(
            ui.transcript_origin.1,
            (version + 2) as u16,
            "空闲时正文应回到原位"
        );
    }
}
