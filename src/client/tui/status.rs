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

/// 待拍板标识样式：与「异常」同一套徽标渲染路径，颜色用黄色并加粗。
pub(super) fn decision_style(ui: &UiState) -> Style {
    Style::default()
        .fg(ui.palette.gold)
        .add_modifier(Modifier::BOLD)
}

/// 分类单个后台任务：供底栏计数与右侧「在途任务清单」共用同一口径。
pub(super) fn classify_background_task(
    task: &rumi_core::protocol::Task,
) -> Option<StatusBadgeKind> {
    if task.source == "chat" {
        return None;
    }
    if matches!(task.status.as_str(), "done" | "accepted" | "cleared") {
        return None;
    }
    let is_anomaly = task.status == "error"
        || task.status == "failed"
        || task.result.contains("执行端失联")
        || task.result.contains("进程已不在")
        || task.result.contains("客户端断线")
        || task.result.contains("未自动排队");
    let unfinished = task.steps.iter().any(|step| {
        matches!(
            step.status,
            rumi_core::protocol::StepStatus::Failed | rumi_core::protocol::StepStatus::Skipped
        )
    });
    if is_anomaly {
        Some(StatusBadgeKind::Anomaly)
    } else if task.await_owner || task.blocked || unfinished {
        Some(StatusBadgeKind::Decision)
    } else if crate::ledger::task::TaskStatus::from_name(&task.status)
        == Some(crate::ledger::task::TaskStatus::Doing)
    {
        Some(StatusBadgeKind::Doing)
    } else {
        None
    }
}

/// 统计后台任务：返回 (在做 N, 待拍板 M, 异常 K)。
/// 在做只按账本状态 doing 计数；todo（含已停止回到待办的卡）与待回执不算在做。
pub(super) fn background_task_counts(ui: &UiState) -> (usize, usize, usize) {
    let mut doing = 0usize;
    let mut decision = 0usize;
    let mut anomaly = 0usize;
    for task in &ui.task_records {
        match classify_background_task(task) {
            Some(StatusBadgeKind::Doing) => doing += 1,
            Some(StatusBadgeKind::Decision) => decision += 1,
            Some(StatusBadgeKind::Anomaly) => anomaly += 1,
            None => {}
        }
    }
    (doing, decision, anomaly)
}

fn append_task_counts(
    ui: &UiState,
    cols: usize,
    line: &mut Line<'static>,
) -> Vec<(u16, u16, StatusBadgeKind)> {
    let (doing, decision, anomaly) = background_task_counts(ui);
    if doing == 0 && decision == 0 && anomaly == 0 {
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
    if doing > 0 {
        push_badge(
            format!("在做 {doing}"),
            Style::default().fg(ui.palette.summary),
            StatusBadgeKind::Doing,
        );
    }
    if decision > 0 {
        push_badge(
            format!("待拍板 {decision}"),
            decision_style(ui),
            StatusBadgeKind::Decision,
        );
    }
    if anomaly > 0 {
        push_badge(
            format!("异常 {anomaly}"),
            Style::default()
                .fg(ui.palette.err)
                .add_modifier(Modifier::BOLD),
            StatusBadgeKind::Anomaly,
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

    #[test]
    fn room_hint_shows_lightweight_doing_and_anomaly_counts() {
        let mut ui = super::super::state::bare("mac");
        let make = |id: &str, source: &str, status: &str, await_owner: bool, result: &str| {
            rumi_core::protocol::Task {
                id: id.into(),
                job_id: id.into(),
                jobs: Vec::new(),
                scope: rumi_core::protocol::Scope::Room,
                from: "mac".into(),
                runner: rumi_core::protocol::RUMI.into(),
                execution_device: String::new(),
                context_bytes: None,
                title: id.into(),
                status: status.into(),
                await_owner,
                blocked: false,
                result: result.into(),
                delivery_result: String::new(),
                conclusion: String::new(),
                created_ms: 0,
                updated_ms: 0,
                priority: 0,
                resources: Vec::new(),
                depends_on: Vec::new(),
                queue_order: 0,
                todos: Vec::new(),
                kind: "simple".into(),
                source: source.into(),
                cursor: 0,
                steps: Vec::new(),
                goal: String::new(),
                scope_note: String::new(),
                no_go: Vec::new(),
                cron: String::new(),
                external_links: Vec::new(),
            }
        };
        ui.task_records = vec![
            make("t-chat", "chat", "doing", false, ""),
            make("t-done", "slash", "done", false, "ok"),
            make("t-stop", "slash", "todo", false, "已停止"),
            make("t-run1", "slash", "inflight", false, ""),
            make("t-run2", "slash", "queued", false, ""),
            make("t-err1", "slash", "todo", true, "执行端失联；未自动排队"),
        ];
        // t-run1 是执行中的卡，算在做；t-run2（queued→todo）、t-stop（todo 已停止）都不算在做。
        assert_eq!(background_task_counts(&ui), (1, 0, 1));
        let (line, hits) = hint_with_hits(&ui, 80);
        let rendered = line.to_string();
        assert!(rendered.contains("在做 1"), "{rendered}");
        assert!(rendered.contains("异常 1"), "{rendered}");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].2, StatusBadgeKind::Doing);
        assert_eq!(hits[1].2, StatusBadgeKind::Anomaly);
        assert!(hits[0].1 >= 4 && hits[1].1 >= 4);
    }


    #[test]
    fn blocked_background_task_counts_as_waiting_for_decision() {
        let blocked: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
            "id": "t-blocked",
            "job_id": "t-blocked",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "等待生产凭据",
            "status": "doing",
            "blocked": true,
            "result": "受阻",
            "conclusion": "受阻：缺少生产接口凭据",
            "source": "slash",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
        }))
        .expect("卡");
        assert_eq!(classify_background_task(&blocked), Some(StatusBadgeKind::Decision));
    }

    #[test]
    fn unfinished_failed_step_card_counts_as_waiting_for_decision() {
        let task: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
            "id": "t-failed-step",
            "job_id": "t-failed-step",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "测试未通过",
            "status": "doing",
            "result": "仍有失败步骤",
            "source": "slash",
            "steps": [{"n": 1, "title": "补测试", "status": "failed", "summary": "依赖失败"}],
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
        }))
        .expect("卡");
        assert_eq!(classify_background_task(&task), Some(StatusBadgeKind::Decision));
    }

    #[test]
    fn awaiting_decision_badge_is_gold_and_clickable() {
        let mut ui = super::super::state::bare("mac");
        let pending: rumi_core::protocol::Task = serde_json::from_value(serde_json::json!({
            "id": "t-wait1",
            "job_id": "t-wait1",
            "scope": "room",
            "from": "mac",
            "runner": "rumi",
            "title": "等你定方案",
            "status": "todo",
            "await_owner": true,
            "result": "需要你确认两个方案",
            "source": "slash",
            "created_ms": 1_796_562_000_000u64,
            "updated_ms": 1_796_562_012_000u64,
        }))
        .expect("卡");
        ui.task_records = vec![pending];
        assert_eq!(classify_background_task(&ui.task_records[0]), Some(StatusBadgeKind::Decision));
        assert_eq!(background_task_counts(&ui), (0, 1, 0));
        let (line, hits) = hint_with_hits(&ui, 80);
        let rendered = line.to_string();
        assert!(rendered.contains("待拍板 1"), "{rendered}");
        assert!(!rendered.contains("异常"), "{rendered}");
        let span = line
            .spans
            .iter()
            .find(|span| span.content.contains("待拍板"))
            .expect("待拍板徽标");
        assert_eq!(span.style.fg, Some(ui.palette.gold));
        assert!(span.style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2, StatusBadgeKind::Decision);
    }

    #[test]
    fn stopped_card_falls_out_of_doing_count() {
        let mut ui = super::super::state::bare("mac");
        let task = |id: &str, status: &str, result: &str| rumi_core::protocol::Task {
            id: id.into(),
            job_id: id.into(),
            jobs: Vec::new(),
            scope: rumi_core::protocol::Scope::Room,
            from: "mac".into(),
            runner: rumi_core::protocol::RUMI.into(),
            execution_device: String::new(),
            context_bytes: None,
            title: id.into(),
            status: status.into(),
            await_owner: false,
            blocked: false,
            result: result.into(),
            delivery_result: String::new(),
            conclusion: String::new(),
            created_ms: 0,
            updated_ms: 0,
            priority: 0,
            resources: Vec::new(),
            depends_on: Vec::new(),
            queue_order: 0,
            todos: Vec::new(),
            kind: "simple".into(),
            source: "slash".into(),
            cursor: 0,
            steps: Vec::new(),
            goal: String::new(),
            scope_note: String::new(),
            no_go: Vec::new(),
            cron: String::new(),
            external_links: Vec::new(),
        };
        ui.task_records = vec![
            task("stopped", "todo", rumi_core::protocol::STOPPED),
            task("queued", "queued", "排队：等待调度派发"),
            task("running", "doing", ""),
        ];
        assert_eq!(background_task_counts(&ui), (1, 0, 0));
    }
}
