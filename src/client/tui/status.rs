//! 在线行和底栏提示。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::paint::fit;
use super::{hits, StatusBadgeKind, UiState};

pub(super) fn hint_with_hits(
    ui: &UiState,
    cols: usize,
) -> (Line<'static>, Vec<(u16, u16, StatusBadgeKind)>) {
    if !ui.toast.is_empty() {
        if !ui.name.is_empty() && !ui.busy {
            let mut line = shortcuts(ui, cols, &[], &[]);
            let remaining = cols.saturating_sub(line.width() + 3);
            if remaining > 0 {
                line.spans.push(Span::styled(
                    format!(" · {}", fit(&ui.toast, remaining)),
                    Style::default().fg(ui.palette.dim),
                ));
            }
            return (line, Vec::new());
        }
        return (
            Line::from(Span::styled(
                format!(" {}", fit(&ui.toast, cols.saturating_sub(1))),
                Style::default().fg(ui.palette.dim),
            )),
            Vec::new(),
        );
    }
    let completing = !hits(ui).is_empty();
    let holding = !ui.images.is_empty();
    // 交互 lane 排队：逐条列出条目；拿不到原文时才退回计数。
    let queued: Vec<String> = if ui.queued_items.is_empty() {
        (ui.queued > 0)
            .then(|| format!("排队 {}", ui.queued))
            .into_iter()
            .collect()
    } else {
        ui.queued_items
            .iter()
            .map(|text| format!("排队 {}", fit(text, 24)))
            .collect()
    };
    let link = (ui.busy && !completing && !holding).then(|| {
        if ui.name.is_empty() {
            "连接中"
        } else {
            "重连中"
        }
    });
    // 放弃重连后底栏要一直挂着原因；只靠 toast 过几秒就没人知道为什么空了。
    let offline = (link.is_none() && ui.conn_error.is_some()).then_some("未连上 hub");
    let mut labels = Vec::new();
    for q in &queued {
        labels.push(q.as_str());
    }
    if let Some(l) = link {
        labels.push(l);
    }
    if let Some(l) = offline {
        labels.push(l);
    }
    let mut actions = Vec::new();
    if completing {
        actions.extend([("tab", "补全"), ("↑↓", "选择"), ("enter", "发送")]);
    } else if holding {
        actions.extend([("enter", "发送图片"), ("backspace", "移除")]);
    } else if ui.name.is_empty() && !ui.busy {
        actions.extend([("/name", "起名"), ("tab", "本机名")]);
    } else if link.is_none() {
        actions.extend([("/", "命令"), ("ctrl+v", "贴图")]);
    }
    // 详情面板的复制走面板内快捷键与鼠标拖选，底栏不再挂「复制详情」提示。
    let mut line = shortcuts(ui, cols, &labels, &actions);
    let badges = append_task_counts(ui, cols, &mut line);
    (line, badges)
}

/// 等你决定的标识样式：金色加粗。
pub(super) fn decision_style(ui: &UiState) -> Style {
    Style::default()
        .fg(ui.palette.gold)
        .add_modifier(Modifier::BOLD)
}

/// 「需要看看」的三类具体原因，只给右侧清单分组用；底栏统一叫「需要看看」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttentionReason {
    /// 执行器声明受阻：缺信息、权限或环境。
    Blocked,
    /// 有失败或跳过的步骤。
    Incomplete,
    /// 链路/工具异常，或账本还停在 doing 但已经没有活跃执行。
    Interrupted,
}

pub(super) fn has_failed_or_skipped_step(task: &rumi_core::protocol::Task) -> bool {
    task.steps.iter().any(|step| {
        matches!(
            step.status,
            rumi_core::protocol::StepStatus::Failed | rumi_core::protocol::StepStatus::Skipped
        )
    })
}

/// 真正有活跃执行：Hub 快照把在跑任务标成 inflight/running，不能只看账本 doing。
pub(super) fn is_active_execution(task: &rumi_core::protocol::Task) -> bool {
    matches!(task.status.as_str(), "inflight" | "running")
}

fn is_doing(task: &rumi_core::protocol::Task) -> bool {
    crate::ledger::task::TaskStatus::from_name(&task.status)
        == Some(crate::ledger::task::TaskStatus::Doing)
}

/// 链路与工具出错字面：失联／进程已不在／客户端断线／未自动排队／rig 失败。
const ANOMALY_RESULT_HINTS: [&str; 6] = [
    "执行端失联",
    "进程已不在",
    "客户端断线",
    "未自动排队",
    "Rig loop 失败",
    "ProviderResponseError",
];

pub(super) fn is_anomaly_signal(task: &rumi_core::protocol::Task) -> bool {
    task.status == "error"
        || task.status == "failed"
        || task.result.contains(crate::ledger::task::ORPHAN_NOTE)
        || ANOMALY_RESULT_HINTS
            .iter()
            .any(|hint| task.result.contains(hint))
}

/// 挂着自动复查（deferred）的 doing 卡、当前没有活跃执行：在等 Hub 到点续跑，不是中断。
pub(super) fn is_waiting_auto_review(task: &rumi_core::protocol::Task) -> bool {
    task.deferred.is_some() && is_doing(task) && !is_active_execution(task)
}

/// 上次中断：异常信号，或账本 doing 但已无活跃执行。
/// 正常等待自动复查不算中断；旧快照仍可能给这类卡盖着 ORPHAN_NOTE，同样让位于 deferred。
/// 用户手动暂停不算中断：那是人决定的停，不是出事。
pub(super) fn is_interrupted(task: &rumi_core::protocol::Task) -> bool {
    if is_waiting_auto_review(task) || task.paused {
        return false;
    }
    is_anomaly_signal(task) || (is_doing(task) && !is_active_execution(task))
}

/// 「需要看看」的具体原因；等你决定与已结束不算；不在需要看看的返回 None。
pub(super) fn attention_reason(
    task: &rumi_core::protocol::Task,
) -> Option<AttentionReason> {
    let status = crate::ledger::task::TaskStatus::from_name(&task.status);
    if matches!(status, Some(crate::ledger::task::TaskStatus::Done))
        || task.await_owner
        || task.paused
    {
        return None;
    }
    if task.blocked {
        return Some(AttentionReason::Blocked);
    }
    if is_interrupted(task) {
        return Some(AttentionReason::Interrupted);
    }
    if !is_waiting_auto_review(task) && has_failed_or_skipped_step(task) {
        return Some(AttentionReason::Incomplete);
    }
    None
}

/// 分类单个后台任务：供底栏计数与右侧清单共用同一口径。
/// 1) 排除 chat 来源与 done/accepted/cleared；
/// 2) await_owner → 等你决定；
/// 3) 受阻/有一步没做成/上次中断 → 需要看看；
/// 4) 其余未结束 → 在办（具体是排队、正在做还是会自动复查由第二行说明）。
pub(super) fn classify_background_task(
    task: &rumi_core::protocol::Task,
) -> Option<StatusBadgeKind> {
    if task.source == "chat" {
        return None;
    }
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared")
        || task.result.trim() == rumi_core::protocol::STOPPED
        || task.paused
    {
        return None;
    }
    if task.await_owner {
        return Some(StatusBadgeKind::Decision);
    }
    if attention_reason(task).is_some() {
        return Some(StatusBadgeKind::Attention);
    }
    Some(StatusBadgeKind::Active)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct BackgroundTaskCounts {
    pub(super) decision: usize,
    pub(super) attention: usize,
    pub(super) active: usize,
}

/// 统计后台任务：只按三枚徽标的口径计数。
pub(super) fn background_task_counts(ui: &UiState) -> BackgroundTaskCounts {
    let mut counts = BackgroundTaskCounts::default();
    for task in &ui.task_records {
        match classify_background_task(task) {
            Some(StatusBadgeKind::Decision) => counts.decision += 1,
            Some(StatusBadgeKind::Attention) => counts.attention += 1,
            Some(StatusBadgeKind::Active) => counts.active += 1,
            None => {}
        }
    }
    counts
}

fn append_task_counts(
    ui: &UiState,
    cols: usize,
    line: &mut Line<'static>,
) -> Vec<(u16, u16, StatusBadgeKind)> {
    let counts = background_task_counts(ui);
    if counts.decision == 0 && counts.attention == 0 && counts.active == 0 {
        return Vec::new();
    }
    let mut badges = Vec::new();
    let mut used = line.width();
    let mut need_dot = used > 1;
    let mut push_badge = |text: String, style: Style, kind: StatusBadgeKind| {
        let w = UnicodeWidthStr::width(text.as_str());
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            return;
        }
        if need_dot {
            line.spans
                .push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        }
        let col = used + dot;
        line.spans.push(Span::styled(text, style));
        badges.push((
            col.min(u16::MAX as usize) as u16,
            w.min(u16::MAX as usize) as u16,
            kind,
        ));
        used += dot + w;
        need_dot = true;
    };
    if counts.decision > 0 {
        push_badge(
            format!("等你决定 {}", counts.decision),
            decision_style(ui),
            StatusBadgeKind::Decision,
        );
    }
    if counts.attention > 0 {
        push_badge(
            format!("需要看看 {}", counts.attention),
            Style::default()
                .fg(ui.palette.err)
                .add_modifier(Modifier::BOLD),
            StatusBadgeKind::Attention,
        );
    }
    if counts.active > 0 {
        push_badge(
            format!("在办 {}", counts.active),
            Style::default().fg(ui.palette.summary),
            StatusBadgeKind::Active,
        );
    }
    badges
}

pub(super) fn shortcuts(
    ui: &UiState,
    cols: usize,
    labels: &[&str],
    parts: &[(&str, &str)],
) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;
    let mut need_dot = false;
    for &text in labels {
        let w = UnicodeWidthStr::width(text);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + w > cols {
            break;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        }
        spans.push(Span::styled(
            text.to_string(),
            Style::default().fg(ui.palette.dim),
        ));
        used += dot + w;
        need_dot = true;
    }
    for (key, desc) in parts {
        let piece = UnicodeWidthStr::width(*key) + 1 + UnicodeWidthStr::width(*desc);
        let dot = if need_dot { 3 } else { 0 };
        if used + dot + piece > cols {
            break;
        }
        if need_dot {
            spans.push(Span::styled(" · ", Style::default().fg(ui.palette.dim)));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default().fg(ui.palette.accent),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            (*desc).to_string(),
            Style::default().fg(ui.palette.dim),
        ));
        used += dot + piece;
        need_dot = true;
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(json: serde_json::Value) -> rumi_core::protocol::Task {
        serde_json::from_value(json).expect("卡")
    }

    fn task_json(id: &str, status: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "job_id": id,
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": id,
            "status": status,
            "result": "",
            "conclusion": "",
            "source": "slash",
            "created_ms": 1,
            "updated_ms": 2,
        })
    }

    #[test]
    fn room_hint_omits_notice_shortcuts() {
        let mut ui = super::super::state::bare("mac");
        ui.notice_open.insert(1);
        ui.notice_focus = Some(1);

        assert_eq!(hint_with_hits(&ui, 80).0.to_string(), " / 命令 · ctrl+v 贴图");
    }

    #[test]
    fn room_hint_has_no_copy_detail_action_with_panel_open() {
        let mut ui = super::super::state::bare("mac");
        super::super::detail::open_note(&mut ui, "P-决策板");
        assert!(ui.detail.is_open());
        let rendered = hint_with_hits(&ui, 120).0.to_string();
        assert!(!rendered.contains("复制详情"), "{rendered}");
        assert!(!rendered.contains("^y"), "{rendered}");
    }

    /// 三枚徽标：中文词 + 数量，固定顺序 等你决定 → 需要看看 → 在办，只出数量大于 0 的。
    #[test]
    fn footer_shows_three_badges_in_fixed_order() {
        let mut ui = super::super::state::bare("mac");
        let mut waiting = task_json("t-wait", "todo");
        waiting["await_owner"] = serde_json::json!(true);
        let mut lost = task_json("t-lost", "todo");
        lost["result"] = serde_json::json!("执行端失联；未自动排队");
        ui.task_records = vec![
            card(task_json("t-run", "inflight")),
            card(lost),
            card(waiting),
        ];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                decision: 1,
                attention: 1,
                active: 1,
            }
        );
        let (line, hits) = hint_with_hits(&ui, 120);
        let rendered = line.to_string();
        assert!(
            rendered.contains("等你决定 1 · 需要看看 1 · 在办 1"),
            "{rendered}"
        );
        for legacy in ["warning", "error", "doing", "待拍板", "自动跟进中"] {
            assert!(!rendered.contains(legacy), "{legacy} 不应出现在底栏: {rendered}");
        }
        assert_eq!(
            hits.iter().map(|(_, _, kind)| *kind).collect::<Vec<_>>(),
            vec![
                StatusBadgeKind::Decision,
                StatusBadgeKind::Attention,
                StatusBadgeKind::Active
            ]
        );
        // 样式：等你决定金色加粗、需要看看红色加粗、在办用 summary 色。
        let span = |needle: &str| {
            line.spans
                .iter()
                .find(|span| span.content.contains(needle))
                .unwrap_or_else(|| panic!("缺徽标 {needle}"))
                .style
        };
        assert_eq!(span("等你决定").fg, Some(ui.palette.gold));
        assert!(span("等你决定").add_modifier.contains(Modifier::BOLD));
        assert_eq!(span("需要看看").fg, Some(ui.palette.err));
        assert!(span("需要看看").add_modifier.contains(Modifier::BOLD));
        assert_eq!(span("在办").fg, Some(ui.palette.summary));
    }

    /// 数量为 0 的徽标不出现在底栏。
    #[test]
    fn zero_count_badges_are_omitted() {
        let mut ui = super::super::state::bare("mac");
        ui.task_records = vec![card(task_json("t-run", "inflight"))];
        let (line, hits) = hint_with_hits(&ui, 120);
        let rendered = line.to_string();
        assert!(rendered.contains("在办 1"), "{rendered}");
        assert!(!rendered.contains("等你决定"), "{rendered}");
        assert!(!rendered.contains("需要看看"), "{rendered}");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2, StatusBadgeKind::Active);
    }

    /// 活跃执行中即使步骤里有失败步骤，也要进「需要看看」而不是只算在办。
    #[test]
    fn running_card_with_failed_step_needs_attention() {
        let mut task = task_json("t-run-failed-step", "inflight");
        task["steps"] = serde_json::json!([
            {"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}
        ]);
        let task = card(task);
        assert_eq!(
            classify_background_task(&task),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(
            attention_reason(&task),
            Some(AttentionReason::Incomplete)
        );
        let mut ui = super::super::state::bare("mac");
        ui.task_records = vec![task];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                attention: 1,
                ..Default::default()
            }
        );
    }

    /// 停在非 doing 且步骤里有失败/跳过 → 需要看看（有一步没做成）。
    #[test]
    fn stalled_card_with_failed_step_needs_attention() {
        let mut task = task_json("t-stalled", "todo");
        task["steps"] = serde_json::json!([
            {"n": 1, "title": "补测试", "status": "skipped", "summary": "跳过"}
        ]);
        let task = card(task);
        assert_eq!(
            classify_background_task(&task),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(attention_reason(&task), Some(AttentionReason::Incomplete));
    }

    #[test]
    fn awaiting_owner_is_decision_and_blocked_needs_attention() {
        let mut waiting = task_json("t-wait", "todo");
        waiting["await_owner"] = serde_json::json!(true);
        let waiting = card(waiting);
        assert_eq!(
            classify_background_task(&waiting),
            Some(StatusBadgeKind::Decision)
        );
        assert_eq!(attention_reason(&waiting), None);

        let mut blocked = task_json("t-blocked", "inflight");
        blocked["blocked"] = serde_json::json!(true);
        blocked["result"] = serde_json::json!("受阻");
        let blocked = card(blocked);
        assert_eq!(
            classify_background_task(&blocked),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(attention_reason(&blocked), Some(AttentionReason::Blocked));
    }

    /// 等你决定优先于受阻与异常信号。
    #[test]
    fn decision_wins_over_attention_signals() {
        let mut task = task_json("t-lost-wait", "todo");
        task["await_owner"] = serde_json::json!(true);
        task["blocked"] = serde_json::json!(true);
        task["result"] = serde_json::json!("执行端失联；未自动排队");
        let task = card(task);
        assert_eq!(
            classify_background_task(&task),
            Some(StatusBadgeKind::Decision)
        );
    }

    #[test]
    fn anomaly_and_disconnected_doing_are_interrupted() {
        let mut lost = task_json("t-lost", "todo");
        lost["result"] = serde_json::json!("执行端失联；未自动排队");
        let lost = card(lost);
        assert_eq!(
            classify_background_task(&lost),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(attention_reason(&lost), Some(AttentionReason::Interrupted));

        let failed = card(task_json("t-failed", "failed"));
        assert_eq!(
            classify_background_task(&failed),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(attention_reason(&failed), Some(AttentionReason::Interrupted));

        // 账本还写 doing 但没有活跃执行：不能算在办，要进需要看看（上次中断）。
        let stale = card(task_json("t-doing-no-job", "doing"));
        assert_eq!(
            classify_background_task(&stale),
            Some(StatusBadgeKind::Attention)
        );
        assert_eq!(attention_reason(&stale), Some(AttentionReason::Interrupted));
    }

    /// 人工按了暂停的 doing 卡不算上次中断、不进需要看看、也不占任何徽标。
    #[test]
    fn paused_card_is_not_interrupted_and_not_counted() {
        let mut paused = task_json("t-paused", "doing");
        paused["paused"] = serde_json::json!(true);
        let paused = card(paused);
        assert!(!is_interrupted(&paused), "人工暂停不是出事");
        assert_eq!(attention_reason(&paused), None);
        assert_eq!(classify_background_task(&paused), None);

        // 同一张卡不暂停时仍照旧进「需要看看 · 上次中断」。
        let doing = card(task_json("t-doing", "doing"));
        assert!(is_interrupted(&doing));
        assert_eq!(
            classify_background_task(&doing),
            Some(StatusBadgeKind::Attention)
        );
    }

    /// 等自动复查的 doing 卡即使带着旧 ORPHAN_NOTE 或失败步骤，也不算上次中断、不进需要看看。
    #[test]
    fn waiting_auto_review_is_not_interrupted() {
        let mut waiting = task_json("t-review-orphan", "doing");
        waiting["deferred"] = serde_json::json!({
            "next_check_at_ms": 10,
            "interval_ms": 1000,
            "attempts": 1
        });
        waiting["result"] = serde_json::json!(crate::ledger::task::ORPHAN_NOTE);
        waiting["steps"] = serde_json::json!([{"n": 1, "title": "一步", "status": "failed"}]);
        let waiting = card(waiting);
        assert!(!is_interrupted(&waiting));
        assert_eq!(
            classify_background_task(&waiting),
            Some(StatusBadgeKind::Active)
        );

        // 没挂 deferred 的孤儿卡维持进「需要看看 · 上次中断」。
        let mut orphan = task_json("t-orphan", "doing");
        orphan["result"] = serde_json::json!(crate::ledger::task::ORPHAN_NOTE);
        let orphan = card(orphan);
        assert!(is_interrupted(&orphan));
        assert_eq!(attention_reason(&orphan), Some(AttentionReason::Interrupted));
        assert_eq!(
            classify_background_task(&orphan),
            Some(StatusBadgeKind::Attention)
        );
    }

    #[test]
    fn waiting_auto_review_and_queued_are_active() {
        let mut waiting_review = task_json("t-review", "doing");
        waiting_review["deferred"] = serde_json::json!({
            "next_check_at_ms": 10,
            "interval_ms": 1000,
            "attempts": 1
        });
        let waiting_review = card(waiting_review);
        assert_eq!(
            classify_background_task(&waiting_review),
            Some(StatusBadgeKind::Active)
        );

        let queued = card(task_json("t-queued", "queued"));
        assert_eq!(
            classify_background_task(&queued),
            Some(StatusBadgeKind::Active)
        );
    }

    #[test]
    fn chat_and_settled_cards_are_excluded() {
        let mut chat = task_json("t-chat", "inflight");
        chat["source"] = serde_json::json!("chat");
        assert_eq!(classify_background_task(&card(chat)), None);
        for status in ["done", "accepted", "cleared"] {
            assert_eq!(classify_background_task(&card(task_json("t", status))), None);
        }
    }

    #[test]
    fn stopped_card_falls_out_of_active_count() {
        let mut ui = super::super::state::bare("mac");
        let mut stopped = task_json("stopped", "todo");
        stopped["result"] = serde_json::json!(rumi_core::protocol::STOPPED);
        ui.task_records = vec![
            card(stopped),
            card(task_json("queued", "queued")),
            card(task_json("running", "inflight")),
        ];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                active: 2,
                ..Default::default()
            }
        );
    }
}
