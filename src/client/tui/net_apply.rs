//! net apply responsibility extracted from the event loop.

use super::*;

pub(super) fn apply_cleared(ui: &mut UiState, scope: Scope, a: &str, b: &str) {
    let other = dm_other(&ui.name, a, b);
    ui.bubbles
        .retain(|bubble| !bubble_in_clear(bubble, scope, other.as_deref()));
    if let Some(peer) = other.as_deref() {
        ui.unread.remove(peer);
    }
    let viewing = match scope {
        Scope::Room => matches!(ui.view, View::Room),
        Scope::Dm => other
            .as_deref()
            .is_some_and(|peer| matches!(&ui.view, View::Dm(p) if p == peer)),
    };
    if viewing {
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
        Hist::Msg { id, .. } => ui.bubbles.iter().any(|b| b.job_id.as_deref() == Some(id)),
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
            ..
        } => ui.bubbles.iter().any(|b| {
            b.job_id.as_deref() == Some(job_id.as_str())
                && b.phase == *phase
                && b.ts == *ts
                && b.text == *text
        }),
    }
}

pub(super) fn apply_server(ui: &mut UiState, msg: ServerMsg) {
    match msg {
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
        ServerMsg::TaskAnswerWithdrawReceipt {
            answer,
            accepted,
            error,
        } => {
            if ui.tasks.withdraw_receipt(&answer, accepted) {
                ui.toast = if accepted {
                    "上一次回复已撤回，旧链接已失效".into()
                } else {
                    error.unwrap_or_else(|| "撤回被拒绝，请刷新任务".into())
                };
            }
        }
        ServerMsg::TaskAnswerReceipt {
            task_id,
            question_id,
            submission_id,
            accepted,
            error,
            ..
        } => {
            ui.tasks
                .answer_receipt(task_id, question_id, submission_id, accepted, error);
        }
        ServerMsg::Tasks {
            tasks: records,
            pool,
        } => {
            ui.task_pool = pool;
            ui.tasks.sync(records);
            super::activity::sync_submission(ui);
        }
        ServerMsg::DeletedTasks { tasks } => ui.tasks.set_deleted(tasks),
        ServerMsg::Crons { crons } => {
            ui.tasks.sync_crons(crons);
        }
        ServerMsg::Plan {
            job_id,
            scope,
            asker,
            runner,
            to,
            items,
        } => {
            let peer = dm_peer(&ui.name, scope, &asker, to.as_deref());
            ui.tasks.plan(job_id, scope, peer, runner, items);
        }
        ServerMsg::Cancel { .. } => {}
        ServerMsg::Followup { .. } => {}
        ServerMsg::Ok {
            name,
            peers,
            agents,
            room,
            dm,
            devices,
            backends,
            ..
        } => {
            ui.task_pool = None;
            ui.name = name;
            crate::agent::tools::devices::set_owner(&ui.name);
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
            // 本地 try_send 已清空输入；hub 拒收时必须回填，否则表现为「吃消息」。
            restore_pending_send(ui);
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
            crate::agent::tools::devices::set_owner(&name);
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
            park_above_live(
                ui,
                Bubble {
                    job_id: None,
                    scope: Scope::Room,
                    peer: None,
                    kind: Kind::Sys,
                    from: RUMI.into(),
                    text,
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
            if from == ui.name {
                if let Some(i) = ui.pending_send.iter().position(|pending| pending.id == id) {
                    ui.pending_send.remove(i);
                    super::activity::acknowledged(ui, &id, scope);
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
                bubble.peer = dm_peer(&ui.name, scope, &from, to.as_deref());
                if !tag.is_empty() {
                    bubble.tag = tag;
                }
                bubble.task_id = task_id;
                return;
            }
            let peer = dm_peer(&ui.name, scope, &from, to.as_deref());
            note_unread(ui, scope, peer.as_deref());
            // 人说的话不按正文前缀归类；旧记录里来源不是人名的，才算 bot 间通知。
            let tag = if tag.is_empty() && !rumi_core::protocol::valid_name(&from) {
                rumi_core::protocol::TAG_BOT.to_string()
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
            if phase == Phase::Error && text.starts_with("断线取消") {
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
            if phase == Phase::Error && text.starts_with(rumi_core::protocol::STOPPED) {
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
            if !super::progress::managed_job(ui, &job_id)
                || !matches!(
                    phase,
                    Phase::Thinking | Phase::Note | Phase::Streaming | Phase::Replace
                )
            {
                note_unread(ui, scope, peer.as_deref());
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
                        b.status.clear();
                        b.ts = ts;
                        settled = true;
                    }
                    Phase::Error => {
                        b.phase = Phase::Error;
                        b.text = text;
                        b.status.clear();
                        b.ts = ts;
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
                    tag: String::new(),
                    task_id: String::new(),
                };
                if phase == Phase::Done {
                    park_above_live(ui, bubble);
                } else {
                    ui.bubbles.push(bubble);
                }
            }
        }
        ServerMsg::Job { .. } | ServerMsg::Compact { .. } | ServerMsg::McpConfig { .. } => {}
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
        crate::dispatch_log::step_summary::progress_text(text)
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
            turn: _,
        } => apply_server(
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
            },
        ),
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

pub(super) fn note_unread(ui: &mut UiState, scope: Scope, peer: Option<&str>) {
    if scope != Scope::Dm {
        return;
    }
    let Some(peer) = peer else { return };
    if peer.is_empty() {
        return;
    }
    let viewing = matches!(&ui.view, View::Dm(p) if p == peer);
    if !viewing {
        ui.unread.insert(peer.to_string());
    }
}

pub(super) fn visible(b: &Bubble, ui: &UiState) -> bool {
    match &ui.view {
        View::Room => b.scope == Scope::Room,
        View::Dm(peer) => b.scope == Scope::Dm && b.peer.as_deref() == Some(peer.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_status_keeps_completed_tool_steps() {
        let mid = work_status("当前：正在查询设备状态", "查询设备状态 · 完成（12ms）");
        assert!(mid.contains("当前：正在查询设备状态"), "{mid}");
        assert!(mid.contains("查询设备状态 · 完成（12ms）"), "{mid}");
        let later = work_status(&mid, "正在整理结果中");
        assert!(later.starts_with("当前：正在整理结果中"), "{later}");
        assert!(later.contains("查询设备状态 · 完成（12ms）"), "{later}");
    }

    /// 同一 id 再投一次（建卡后补 tag/task_id）：那颗人类气泡就地改成折叠通知，不新增一行。
    #[test]
    fn same_id_redelivery_retags_human_bubble() {
        let mut ui = crate::client::tui::tests::sample();
        let msg = |tag: &str, task_id: &str| ServerMsg::Msg {
            id: "msg-9".into(),
            scope: Scope::Room,
            from: "bob".into(),
            to: None,
            text: "登录态用什么存".into(),
            ts: 7,
            tag: tag.into(),
            task_id: task_id.into(),
        };
        let before = ui.bubbles.len();
        apply_server(&mut ui, msg("", ""));
        assert_eq!(ui.bubbles.len(), before + 1);
        let plain = ui
            .bubbles
            .iter()
            .find(|b| b.job_id.as_deref() == Some("msg-9"))
            .expect("人类气泡");
        assert!(matches!(plain.kind, Kind::Human));
        assert!(
            !super::transcript::is_notice(&ui, plain),
            "没建卡时照旧整段可见"
        );
        apply_server(
            &mut ui,
            msg(rumi_core::protocol::TAG_ASSIGN, "1a23fb0b680-357"),
        );
        assert_eq!(ui.bubbles.len(), before + 1, "同 id 不新增气泡");
        let tagged = ui
            .bubbles
            .iter()
            .find(|b| b.job_id.as_deref() == Some("msg-9"))
            .expect("人类气泡");
        assert!(matches!(tagged.kind, Kind::Human), "不改 kind");
        assert_eq!(tagged.tag, rumi_core::protocol::TAG_ASSIGN);
        assert_eq!(tagged.task_id, "1a23fb0b680-357");
        assert!(super::transcript::is_notice(&ui, tagged), "收成一行通知");
    }

    #[test]
    fn stopped_progress_without_output_does_not_create_llm_bubble() {
        let mut ui = crate::client::tui::tests::sample();
        let before = ui.bubbles.len();
        apply_server(
            &mut ui,
            ServerMsg::Prog {
                job_id: "job-stop".into(),
                scope: Scope::Room,
                asker: "alice".into(),
                runner: "test".into(),
                to: None,
                phase: Phase::Error,
                text: rumi_core::protocol::STOPPED.into(),
                ts: 1,
                gateway_diag: None,
            },
        );
        assert_eq!(ui.bubbles.len(), before);
    }
}
