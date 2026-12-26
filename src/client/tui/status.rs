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
        actions.extend([("/", "命令")]);
    }
    // 详情面板的复制走面板内快捷键与鼠标拖选，底栏不再挂「复制详情」提示。
    let mut line = shortcuts(ui, cols, &labels, &actions);
    let badges = append_task_counts(ui, cols, &mut line);
    (line, badges)
}

/// 待处理类标识样式：warning 用金色加粗。
pub(super) fn decision_style(ui: &UiState) -> Style {
    Style::default()
        .fg(ui.palette.gold)
        .add_modifier(Modifier::BOLD)
}

/// warning 徽标内部的两类来源，只给右侧清单分组用；底栏不区分。
/// warning 只表示「需要你」：来源就是这两类，清单也一一对应「待拍板」「受阻」两组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WarningReason {
    /// 卡上有结构化 owner_decision（投影为 await_owner），真正等提出人拍板。
    Decision,
    /// 执行器声明受阻：缺信息、权限或环境。
    Blocked,
}

fn has_failed_or_skipped_step(task: &rumi_core::protocol::Task) -> bool {
    task.steps.iter().any(|step| {
        matches!(
            step.status,
            rumi_core::protocol::StepStatus::Failed | rumi_core::protocol::StepStatus::Skipped
        )
    })
}

fn is_doing(task: &rumi_core::protocol::Task) -> bool {
    crate::ledger::task::TaskStatus::from_name(&task.status)
        == Some(crate::ledger::task::TaskStatus::Doing)
}

/// warning 内部来源；非 warning 的卡返回 None。
pub(super) fn warning_reason(task: &rumi_core::protocol::Task) -> Option<WarningReason> {
    if task.await_owner {
        Some(WarningReason::Decision)
    } else if task.blocked {
        Some(WarningReason::Blocked)
    } else {
        None
    }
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

/// 分类单个后台任务：供底栏计数与右侧清单共用同一口径，判定顺序固定。
/// warning 只表示「需要你」，来源只有 await_owner 与 blocked 两类，和右侧清单的
/// 「待拍板」「受阻」两组一一对应；链路与工具出错一律归 error。
/// 1) 排除 chat 来源与 done/accepted/cleared；
/// 2) await_owner → warning；3) blocked → warning；4) 异常信号 → error；
/// 5) status == doing → doing（在跑优先于「有失败/跳过步骤」）；
/// 6) 停在非 doing 且步骤里有 Failed/Skipped → error；7) 其余不出徽标。
pub(super) fn classify_background_task(
    task: &rumi_core::protocol::Task,
) -> Option<StatusBadgeKind> {
    if task.source == "chat" {
        return None;
    }
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return None;
    }
    if task.await_owner || task.blocked {
        return Some(StatusBadgeKind::Warning);
    }
    let is_anomaly = task.status == "error"
        || task.status == "failed"
        || ANOMALY_RESULT_HINTS
            .iter()
            .any(|hint| task.result.contains(hint));
    if is_anomaly {
        return Some(StatusBadgeKind::Error);
    }
    if is_doing(task) {
        return Some(StatusBadgeKind::Doing);
    }
    if has_failed_or_skipped_step(task) {
        return Some(StatusBadgeKind::Error);
    }
    None
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct BackgroundTaskCounts {
    pub(super) warning: usize,
    pub(super) error: usize,
    pub(super) doing: usize,
}

/// 统计后台任务：只按三枚徽标的口径计数。
pub(super) fn background_task_counts(ui: &UiState) -> BackgroundTaskCounts {
    let mut counts = BackgroundTaskCounts::default();
    for task in &ui.task_records {
        match classify_background_task(task) {
            Some(StatusBadgeKind::Warning) => counts.warning += 1,
            Some(StatusBadgeKind::Error) => counts.error += 1,
            Some(StatusBadgeKind::Doing) => counts.doing += 1,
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
    if counts.warning == 0 && counts.error == 0 && counts.doing == 0 {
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
    if counts.warning > 0 {
        push_badge(
            format!("warning {}", counts.warning),
            decision_style(ui),
            StatusBadgeKind::Warning,
        );
    }
    if counts.error > 0 {
        push_badge(
            format!("error {}", counts.error),
            Style::default()
                .fg(ui.palette.err)
                .add_modifier(Modifier::BOLD),
            StatusBadgeKind::Error,
        );
    }
    if counts.doing > 0 {
        push_badge(
            format!("doing {}", counts.doing),
            Style::default().fg(ui.palette.summary),
            StatusBadgeKind::Doing,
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

        assert_eq!(hint_with_hits(&ui, 80).0.to_string(), " / 命令");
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

    /// 三枚徽标：文案小写英文 + 数字，固定顺序 warning → error → doing，只出数量大于 0 的。
    #[test]
    fn footer_shows_three_badges_in_fixed_order() {
        let mut ui = super::super::state::bare("mac");
        let mut waiting = task_json("t-wait", "todo");
        waiting["await_owner"] = serde_json::json!(true);
        let mut lost = task_json("t-lost", "todo");
        lost["result"] = serde_json::json!("执行端失联；未自动排队");
        ui.task_records = vec![
            card(task_json("t-run", "doing")),
            card(lost),
            card(waiting),
        ];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                warning: 1,
                error: 1,
                doing: 1,
            }
        );
        let (line, hits) = hint_with_hits(&ui, 120);
        let rendered = line.to_string();
        assert!(rendered.contains("warning 1 · error 1 · doing 1"), "{rendered}");
        assert!(!rendered.contains("未办完"), "{rendered}");
        assert!(!rendered.contains("待拍板"), "{rendered}");
        assert_eq!(
            hits.iter().map(|(_, _, kind)| *kind).collect::<Vec<_>>(),
            vec![
                StatusBadgeKind::Warning,
                StatusBadgeKind::Error,
                StatusBadgeKind::Doing
            ]
        );
        // 样式：warning 金色加粗、error 红色加粗、doing 用在做那套颜色。
        let span = |needle: &str| {
            line.spans
                .iter()
                .find(|span| span.content.contains(needle))
                .unwrap_or_else(|| panic!("缺徽标 {needle}"))
                .style
        };
        assert_eq!(span("warning").fg, Some(ui.palette.gold));
        assert!(span("warning").add_modifier.contains(Modifier::BOLD));
        assert_eq!(span("error").fg, Some(ui.palette.err));
        assert!(span("error").add_modifier.contains(Modifier::BOLD));
        assert_eq!(span("doing").fg, Some(ui.palette.summary));
    }

    /// 数量为 0 的徽标不出现在底栏。
    #[test]
    fn zero_count_badges_are_omitted() {
        let mut ui = super::super::state::bare("mac");
        ui.task_records = vec![card(task_json("t-run", "doing"))];
        let (line, hits) = hint_with_hits(&ui, 120);
        let rendered = line.to_string();
        assert!(rendered.contains("doing 1"), "{rendered}");
        assert!(!rendered.contains("warning"), "{rendered}");
        assert!(!rendered.contains("error"), "{rendered}");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2, StatusBadgeKind::Doing);
    }

    /// 回归：在跑的卡即使步骤里有失败步骤，也计 doing，不再算 warning。
    #[test]
    fn running_card_with_failed_step_counts_as_doing() {
        let mut task = task_json("t-run-failed-step", "doing");
        task["steps"] = serde_json::json!([
            {"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}
        ]);
        let task = card(task);
        assert_eq!(classify_background_task(&task), Some(StatusBadgeKind::Doing));
        let mut ui = super::super::state::bare("mac");
        ui.task_records = vec![task];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                doing: 1,
                ..Default::default()
            }
        );
    }

    /// 停在非 doing 且步骤里有失败/跳过 → error（warning 只表示需要你，不含这一类）。
    #[test]
    fn stalled_card_with_failed_step_is_error() {
        let mut task = task_json("t-stalled", "todo");
        task["steps"] = serde_json::json!([
            {"n": 1, "title": "补测试", "status": "skipped", "summary": "跳过"}
        ]);
        let task = card(task);
        assert_eq!(classify_background_task(&task), Some(StatusBadgeKind::Error));
        assert_eq!(warning_reason(&task), None);
    }

    #[test]
    fn awaiting_owner_and_blocked_both_fold_into_warning() {
        let mut waiting = task_json("t-wait", "todo");
        waiting["await_owner"] = serde_json::json!(true);
        let waiting = card(waiting);
        assert_eq!(classify_background_task(&waiting), Some(StatusBadgeKind::Warning));
        assert_eq!(warning_reason(&waiting), Some(WarningReason::Decision));

        let mut blocked = task_json("t-blocked", "doing");
        blocked["blocked"] = serde_json::json!(true);
        blocked["result"] = serde_json::json!("受阻");
        let blocked = card(blocked);
        assert_eq!(classify_background_task(&blocked), Some(StatusBadgeKind::Warning));
        assert_eq!(warning_reason(&blocked), Some(WarningReason::Blocked));
    }

    /// 待拍板与受阻优先于异常关键词。
    #[test]
    fn warning_wins_over_error_signals() {
        let mut task = task_json("t-lost-wait", "todo");
        task["await_owner"] = serde_json::json!(true);
        task["blocked"] = serde_json::json!(true);
        task["result"] = serde_json::json!("执行端失联；未自动排队");
        let task = card(task);
        assert_eq!(classify_background_task(&task), Some(StatusBadgeKind::Warning));
    }

    #[test]
    fn anomaly_signals_are_error() {
        let mut lost = task_json("t-lost", "todo");
        lost["result"] = serde_json::json!("执行端失联；未自动排队");
        assert_eq!(
            classify_background_task(&card(lost)),
            Some(StatusBadgeKind::Error)
        );
        assert_eq!(
            classify_background_task(&card(task_json("t-failed", "failed"))),
            Some(StatusBadgeKind::Error)
        );
        // rig 失败字样同样算异常信号。
        for reason in [
            "Rig loop 失败：ProviderResponseError 502",
            "ProviderResponseError 502",
        ] {
            let mut rig_failed = task_json("t-rig", "todo");
            rig_failed["result"] = serde_json::json!(reason);
            assert_eq!(
                classify_background_task(&card(rig_failed)),
                Some(StatusBadgeKind::Error),
                "{reason}"
            );
        }
    }

    #[test]
    fn chat_and_settled_cards_are_excluded() {
        let mut chat = task_json("t-chat", "doing");
        chat["source"] = serde_json::json!("chat");
        assert_eq!(classify_background_task(&card(chat)), None);
        for status in ["done", "accepted", "cleared"] {
            assert_eq!(classify_background_task(&card(task_json("t", status))), None);
        }
    }

    #[test]
    fn stopped_card_falls_out_of_doing_count() {
        let mut ui = super::super::state::bare("mac");
        let mut stopped = task_json("stopped", "todo");
        stopped["result"] = serde_json::json!(rumi_core::protocol::STOPPED);
        ui.task_records = vec![
            card(stopped),
            card(task_json("queued", "queued")),
            card(task_json("running", "doing")),
        ];
        assert_eq!(
            background_task_counts(&ui),
            BackgroundTaskCounts {
                doing: 1,
                ..Default::default()
            }
        );
    }
}
