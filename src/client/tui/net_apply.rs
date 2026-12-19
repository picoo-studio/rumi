//! net apply responsibility extracted from the event loop.

use super::*;

pub(super) fn tasks_request(ui: &UiState) -> ClientMsg {
    if ui.packed_tasks {
        ClientMsg::TasksPacked
    } else {
        ClientMsg::Tasks
    }
}

pub(super) fn apply_cleared(ui: &mut UiState, scope: Scope, a: &str, b: &str) {
    let other = dm_other(&ui.name, a, b);
    ui.bubbles
        .retain(|bubble| !bubble_in_clear(bubble, scope, other.as_deref()));
    if scope == Scope::Room {
        ui.follow = true;
        ui.scroll = 0;
        ui.toast = "已清空".into();
    }
}

pub(super) fn bubble_in_clear(bubble: &Bubble, scope: Scope, other: Option<&str>) -> bool {
    match scope {
        Scope::Room => bubble.scope == Scope::Room,
        Scope::Dm => {
            bubble.scope == Scope::Dm
                && other.is_some_and(|peer| bubble.peer.as_deref() == Some(peer))
        }
    }
}

/// 旧记录没有 `tag` 时按文本前缀回退归类，读起来与新版一致。
fn soft_tag(tag: &str, task_id: &str, text: &str) -> (String, String) {
    if !tag.is_empty() {
        return (tag.to_string(), task_id.to_string());
    }
    let legacy = rumi_core::protocol::legacy_tag(text);
    if legacy.is_empty() {
        return (String::new(), String::new());
    }
    let card = if task_id.is_empty() {
        rumi_core::protocol::legacy_task_id(text)
    } else {
        task_id.to_string()
    };
    (legacy.to_string(), card)
}

pub(super) fn seen_hist(ui: &UiState, item: &Hist) -> bool {
    match item {
        Hist::Msg { id, from, .. } => {
            !(from == &ui.name && ui.pending_send.iter().any(|pending| pending.id == *id))
                && ui.bubbles.iter().any(|b| b.job_id.as_deref() == Some(id))
        }
        Hist::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => {
            let peer = dm_peer(&ui.name, *scope, asker, to.as_deref());
            ui.bubbles.iter().any(|b| {
                b.kind == Kind::Sys
                    && b.scope == *scope
                    && b.peer == peer
                    && b.ts == *ts
                    && b.text == *text
            })
        }
        Hist::Sys { text, ts, .. } => ui
            .bubbles
            .iter()
            .any(|b| b.kind == Kind::Sys && b.ts == *ts && b.text == *text),
        Hist::Prog {
            job_id,
            phase,
            text,
            ts,
            turn,
            tool_actions,
            ..
        } => ui.bubbles.iter().any(|b| {
            b.job_id.as_deref() == Some(job_id.as_str())
                && b.phase == *phase
                && b.ts == *ts
                && b.text == turn.map_or(text.as_str(), |stats| stats.without_legacy_suffix(text))
                && (turn.is_none() && tool_actions.is_empty()
                    || b.details.as_ref().is_some_and(|details| {
                        details.stats == *turn && details.tool_actions == *tool_actions
                    }))
        }),
    }
}

pub(super) fn apply_server(ui: &mut UiState, msg: ServerMsg) {
    match msg {
        // 琢磨已退役：旧 Hub 若仍推这些帧，直接忽略。
        ServerMsg::MullResult { .. }
        | ServerMsg::LoopIntents { .. }
        | ServerMsg::LoopIntentReviewed { .. } => {}
        ServerMsg::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => {
            let peer = dm_peer(&ui.name, scope, &asker, to.as_deref());
            park_above_live(
                ui,
                Bubble {
                    job_id: None,
                    scope,
                    peer,
                    kind: Kind::Sys,
                    from: RUMI.into(),
                    text,
                    details: None,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                    tag: String::new(),
                    task_id: String::new(),
                },
            );
        }

        ServerMsg::DeviceUpdate { .. }
        | ServerMsg::DevicePing { .. }
        | ServerMsg::DeviceReply { .. }
        | ServerMsg::RunnerDrainAck { .. } => {}
        // 计划回执只进执行端上下文；TUI 主循环已把它投进收件箱，这里不再重复提示。
        ServerMsg::PlanRejected { .. } => {}
        ServerMsg::Tasks {
            tasks: records,
            pool,
        } => {
            ui.task_pool = pool;
            ui.task_records = records;
            super::activity::sync_submission(ui);
        }
        ServerMsg::TasksPacked { payload } => match rumi_core::protocol::unpack_tasks(&payload) {
            Ok(message) => apply_server(ui, message),
            Err(error) => ui.toast = format!("任务快照解压失败：{error}"),
        },
        ServerMsg::DeletedTasks { .. } => {}
        ServerMsg::TaskDetail { task } => ui.detail.apply_task_detail(&task),
        ServerMsg::Crons { crons } => ui.cron_items = crons,
        ServerMsg::Plan { .. } => {}
        ServerMsg::Cancel { .. } => {}
        ServerMsg::Followup { .. } => {}
        ServerMsg::Ok {
            name,
            chat_epoch,
            peers,
            agents,
            room,
            dm,
            devices,
            backends,
            packed_tasks,
            ..
        } => {
            ui.task_pool = None;
            ui.packed_tasks = packed_tasks;
            // 登录（含重连、切链）：笔记清单与正文改向这个 hub 重新要。
            ui.hub_notes.on_login();
            ui.detail.drop_note();
            ui.name = name;
            ui.chat_epoch = chat_epoch;
            crate::agent::tools::task::set_owner(&ui.name);
            ui.peers = peers;
            ui.devices = devices;
            ui.agents = agents;
            ui.backends = backends;
            for item in room {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
            for item in dm {
                if !seen_hist(ui, &item) {
                    apply_hist(ui, item);
                }
            }
        }
        ServerMsg::Err { message } => {
            ui.toast = message;
            if ui.chat_epoch.is_empty() {
                if let Some(id) = ui.pending_send.front().map(|pending| pending.id.clone()) {
                    restore_pending_send(ui, &id);
                }
            }
        }
        ServerMsg::ChatRejected { id, message } => {
            ui.toast = message;
            restore_pending_send(ui, &id);
        }
        ServerMsg::Presence {
            peers,
            agents,
            devices,
            backends,
        } => {
            ui.peers = peers;
            ui.agents = agents;
            ui.devices = devices;
            ui.backends = backends;
        }
        ServerMsg::Name { name } => {
            crate::agent::tools::task::set_owner(&name);
            let old = std::mem::replace(&mut ui.name, name.clone());
            if !old.is_empty() {
                for b in &mut ui.bubbles {
                    if b.from == old {
                        b.from = name.clone();
                    }
                }
            }
            ui.login = name.clone();
            save_name(&name);
            ui.toast = format!("已改名为 {name}");
        }
        ServerMsg::Sys {
            text,
            ts,
            tag,
            task_id,
        } => {
            let (tag, task_id) = soft_tag(&tag, &task_id, &text);
            // 同一个 job 的停止回执只留一条：重发/旧 hub 重复回执不再叠行。
            if transcript::stop_record(&text)
                && ui
                    .bubbles
                    .iter()
                    .any(|b| b.kind == Kind::Sys && b.text == text)
            {
                return;
            }
            park_above_live(
                ui,
                Bubble {
                    job_id: None,
                    scope: Scope::Room,
                    peer: None,
                    kind: Kind::Sys,
                    from: RUMI.into(),
                    text,
                    details: None,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                    tag,
                    task_id,
                },
            )
        }
        ServerMsg::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
            tag,
            task_id,
        } => {
            let peer = dm_peer(&ui.name, scope, &from, to.as_deref());
            if from == ui.name {
                if let Some(i) = ui
                    .pending_send
                    .iter()
                    .position(|pending| pending.id == id && pending.owner == from)
                {
                    ui.pending_send.remove(i);
                    super::activity::acknowledged(ui, &id, scope, peer.clone());
                    super::activity::sync_submission(ui);
                }
            }
            // 同一条 id 再投一次（建卡后补 tag/task_id、历史重放）：只改那颗气泡，不换行。
            // 别人的设备也要认：卡号与折叠行对所有席位一致。
            if let Some(bubble) = ui.bubbles.iter_mut().find(|bubble| {
                bubble.kind == Kind::Human && bubble.job_id.as_deref() == Some(id.as_str())
            }) {
                bubble.text = text;
                bubble.ts = ts;
                bubble.scope = scope;
                bubble.peer = peer;
                if !tag.is_empty() {
                    bubble.tag = tag;
                }
                bubble.task_id = task_id;
                return;
            }
            // 人说的话不按正文前缀归类；旧记录里来源不是人名的，才算 执行器通知。
            let tag = if tag.is_empty() && !rumi_core::protocol::valid_name(&from) {
                rumi_core::protocol::TAG_EXECUTOR.to_string()
            } else {
                tag
            };
            park_above_live(
                ui,
                Bubble {
                    job_id: Some(id),
                    scope,
                    peer,
                    kind: Kind::Human,
                    from,
                    text,
                    details: None,
                    status: String::new(),
                    phase: Phase::Done,
                    ts,
                    tag,
                    task_id,
                },
            );
        }
        ServerMsg::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
            gateway_diag: _,
            details,
            tag,
            task_id,
        } => {
            let peer = match scope {
                Scope::Room => None,
                Scope::Dm => Some(if ui.name == runner {
                    asker.clone()
                } else {
                    runner.clone()
                }),
            };
            let _ = to;
            super::activity::settle_submission(ui, &job_id, scope, peer.as_deref(), phase);
            // 停止确认已回给用户：终态「已停止」不再画。进行中的气泡照旧按停止收掉：
            // 有半截正文的留下，空的撤掉。
            if tag == rumi_core::protocol::TAG_STOP_ACKED {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Llm
                        && b.job_id.as_deref() == Some(job_id.as_str())
                        && !matches!(b.phase, Phase::Done | Phase::Error)
                }) {
                    let mut bubble = ui.bubbles.remove(i);
                    if !bubble.text.is_empty() {
                        bubble.phase = Phase::Done;
                        bubble.status.clear();
                        bubble.ts = ts;
                        park_above_live(ui, bubble);
                    }
                }
                return;
            }
            // 卡收尾的系统结论行已由唤醒轮接手汇报：不画进对话。
            // 若这张 job 还挂着进行中的气泡，一并撤掉，别留在那里。
            if tag == rumi_core::protocol::TAG_RESULT_WAKE {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Llm
                        && b.job_id.as_deref() == Some(job_id.as_str())
                        && !matches!(b.phase, Phase::Done | Phase::Error)
                }) {
                    ui.bubbles.remove(i);
                }
                return;
            }
            if matches!(
                phase,
                Phase::Other
                    | Phase::Pulse
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue
            ) {
                return;
            }
            if details.is_none() && phase == Phase::Error && text.starts_with("断线取消") {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Llm && b.job_id.as_deref() == Some(job_id.as_str())
                }) {
                    let mut bubble = ui.bubbles.remove(i);
                    if !bubble.text.is_empty() {
                        bubble.phase = Phase::Done;
                        bubble.status.clear();
                        bubble.ts = ts;
                        park_above_live(ui, bubble);
                    }
                }
                return;
            }
            if details.is_none()
                && phase == Phase::Error
                && text.starts_with(rumi_core::protocol::STOPPED)
            {
                if let Some(i) = ui.bubbles.iter().rposition(|b| {
                    b.kind == Kind::Llm && b.job_id.as_deref() == Some(job_id.as_str())
                }) {
                    let mut bubble = ui.bubbles.remove(i);
                    if !bubble.text.is_empty() {
                        bubble.phase = Phase::Done;
                        bubble.status.clear();
                        bubble.ts = ts;
                        park_above_live(ui, bubble);
                    }
                }
                return;
            }
            if let Some(i) = ui
                .bubbles
                .iter()
                .rposition(|b| b.kind == Kind::Llm && b.job_id.as_deref() == Some(job_id.as_str()))
            {
                let mut settled = false;
                let b = &mut ui.bubbles[i];
                match phase {
                    Phase::Thinking | Phase::Note
                        if matches!(b.phase, Phase::Thinking | Phase::Streaming) =>
                    {
                        b.phase = Phase::Thinking;
                        b.status = work_status(&b.status, &text);
                    }
                    Phase::Streaming => {
                        b.phase = Phase::Streaming;
                        b.text.push_str(&text);
                    }
                    Phase::Replace => {
                        b.phase = Phase::Streaming;
                        b.text = text;
                    }
                    Phase::Done => {
                        b.phase = Phase::Done;
                        if !text.is_empty() {
                            b.text = text;
                        }
                        ui.detail.mark_note_stale();
                        b.status.clear();
                        b.ts = ts;
                        b.tag = tag;
                        b.task_id = task_id;
                        b.details = details;
                        settled = true;
                    }
                    Phase::Error => {
                        b.phase = Phase::Error;
                        b.text = text;
                        b.status.clear();
                        b.ts = ts;
                        b.tag = tag;
                        b.task_id = task_id;
                        b.details = details;
                        settled = true;
                    }
                    Phase::Thinking
                    | Phase::Note
                    | Phase::Pulse
                    | Phase::Other
                    | Phase::Accepted
                    | Phase::Blocked
                    | Phase::Handoff
                    | Phase::Continue => {}
                }
                if settled {
                    let bubble = ui.bubbles.remove(i);
                    park_above_live(ui, bubble);
                }
            } else {
                let bubble = Bubble {
                    job_id: Some(job_id),
                    scope,
                    peer,
                    kind: Kind::Llm,
                    from: runner,
                    details,
                    text: if matches!(phase, Phase::Thinking | Phase::Note) {
                        String::new()
                    } else {
                        text.clone()
                    },
                    status: if matches!(phase, Phase::Thinking | Phase::Note) {
                        work_status("", &text)
                    } else {
                        String::new()
                    },
                    phase: if phase == Phase::Note {
                        Phase::Thinking
                    } else {
                        phase
                    },
                    ts,
                    tag,
                    task_id,
                };
                if phase == Phase::Done {
                    park_above_live(ui, bubble);
                    ui.detail.mark_note_stale();
                } else {
                    ui.bubbles.push(bubble);
                }
            }
        }
        ServerMsg::NoteResult { id, result, error } => {
            // 详情面板的笔记正文与清单回执：按请求 id 对齐，不是本模块发的就忽略。
            super::notes::apply_result(ui, &id, result, error);
        }
        ServerMsg::Job { .. }
        | ServerMsg::Compact { .. }
        | ServerMsg::RoomResult { .. }
        | ServerMsg::TaskReadResult { .. }
        | ServerMsg::TaskToolReadResult { .. }
        | ServerMsg::CronReadResult { .. }
        | ServerMsg::CronPatchResult { .. } => {}
        ServerMsg::Compacted { .. } => {}
        ServerMsg::Cleared { scope, a, b } => apply_cleared(ui, scope, &a, &b),
    }
}

pub(super) fn work_status(previous: &str, text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return previous.to_string();
    }
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    let incoming = lines.next().unwrap_or("");
    let incoming = if incoming.starts_with("接下来：") {
        previous
            .lines()
            .map(str::trim)
            .find(|line| {
                !line.is_empty() && !line.starts_with("接下来：") && !is_step_result_line(line)
            })
            .unwrap_or("准备执行")
    } else {
        incoming
    };
    let incoming = incoming.strip_prefix("当前：").unwrap_or(incoming);
    let normalized_incoming = normalize_step_progress_text(incoming);
    let incoming = if normalized_incoming.is_empty() {
        incoming.to_string()
    } else {
        normalized_incoming
    };

    let mut trail: Vec<String> = previous
        .lines()
        .map(str::trim)
        .filter(|line| is_step_result_line(line))
        .map(|line| line.trim_start_matches("当前：").trim().to_string())
        .collect();
    if is_step_result_line(&incoming) {
        if !trail.last().is_some_and(|last| last == &incoming) {
            trail.push(incoming.clone());
        }
        if trail.len() > 6 {
            trail = trail[trail.len() - 6..].to_vec();
        }
    }

    let current = if is_step_result_line(&incoming) {
        previous
            .lines()
            .map(str::trim)
            .find(|line| {
                !line.is_empty() && !line.starts_with("接下来：") && !is_step_result_line(line)
            })
            .map(|line| line.trim_start_matches("当前：").trim().to_string())
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| incoming.clone())
    } else {
        incoming
    };
    let mut result = format!("当前：{current}");
    for step in &trail {
        result.push('\n');
        result.push_str(step);
    }
    let next: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| s.starts_with("接下来："))
        .collect();
    let next = if next.is_empty() {
        previous
            .lines()
            .filter(|s| s.trim().starts_with("接下来："))
            .map(str::trim)
            .collect::<Vec<_>>()
    } else {
        next
    };
    for step in next.into_iter().take(3) {
        if !step.trim_start_matches("接下来：").trim().is_empty() {
            result.push('\n');
            result.push_str(&crate::clip_head(step, 96));
        }
    }
    result
}

pub(super) fn is_step_result_line(text: &str) -> bool {
    let line = text.trim().trim_start_matches("当前：").trim();
    let Some((name, rest)) = line.split_once(" · ") else {
        return false;
    };
    !name.is_empty()
        && (rest.starts_with("完成")
            || rest.starts_with("失败")
            || rest.starts_with("过")
            || rest == "未确认"
            || rest.starts_with("未确认"))
}

pub(super) fn normalize_step_progress_text(text: &str) -> String {
    if text.trim().trim_start_matches("当前：").trim().is_empty() {
        String::new()
    } else {
        crate::ledger::step_summary::progress_text(text)
    }
}

pub(super) fn park_above_live(ui: &mut UiState, bubble: Bubble) {
    if let Some(i) = transcript::insert_at_before_live(&ui.bubbles, bubble.scope) {
        ui.bubbles.insert(i, bubble);
    } else {
        ui.bubbles.push(bubble);
    }
}

pub(super) fn apply_hist(ui: &mut UiState, item: Hist) {
    match item {
        Hist::TaskMerged {
            scope,
            asker,
            to,
            text,
            ts,
        } => apply_server(
            ui,
            ServerMsg::TaskMerged {
                scope,
                asker,
                to,
                text,
                ts,
            },
        ),
        Hist::Sys {
            text,
            ts,
            tag,
            task_id,
        } => apply_server(
            ui,
            ServerMsg::Sys {
                text,
                ts,
                tag,
                task_id,
            },
        ),
        Hist::Msg {
            id,
            scope,
            from,
            to,
            text,
            ts,
            tag,
            task_id,
        } => apply_server(
            ui,
            ServerMsg::Msg {
                id,
                scope,
                from,
                to,
                text,
                ts,
                tag,
                task_id,
            },
        ),
        Hist::Prog {
            job_id,
            scope,
            asker,
            runner,
            to,
            phase,
            text,
            ts,
            gateway_diag,
            tag,
            task_id,
            turn,
            tool_actions,
            ..
        } => {
            let text = if let Some(stats) = turn {
                stats.without_legacy_suffix(&text).to_string()
            } else {
                text
            };
            apply_server(
                ui,
                ServerMsg::Prog {
                    job_id,
                    scope,
                    asker,
                    runner,
                    to,
                    phase,
                    text,
                    ts,
                    gateway_diag,
                    details: rumi_core::protocol::TurnDetails::new(turn, tool_actions),
                    tag,
                    task_id,
                },
            );
        }
    }
}

pub(super) fn dm_peer(me: &str, scope: Scope, from: &str, to: Option<&str>) -> Option<String> {
    if scope != Scope::Dm {
        return None;
    }
    Some(if from == me {
        to.unwrap_or("").to_string()
    } else {
        from.to_string()
    })
}

pub(super) fn visible(b: &Bubble) -> bool {
    b.scope == Scope::Room
        || (b.scope == Scope::Dm && b.tag == rumi_core::protocol::TAG_EXECUTOR_SESSION)
}
