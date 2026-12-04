//! 在线行和底栏提示。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use rumi_core::protocol::{Scope, TaskAction};

use super::paint::{align_right, fit};
use super::{hits, online_label, UiState};

pub(super) fn visible_in_view(ui: &UiState, scope: Scope, peer: Option<&str>) -> bool {
    match &ui.view {
        super::View::Room => scope == Scope::Room,
        super::View::Dm(name) => scope == Scope::Dm && peer == Some(name.as_str()),
    }
}

pub(super) fn pending_tasks(ui: &UiState) -> impl Iterator<Item = &rumi_core::protocol::Task> {
    ui.tasks.records().iter().filter(|task| {
        visible_in_view(ui, task.scope, task.peer.as_deref())
            && (task.status == "blocked"
                || (task.status != "cancelled"
                    && task
                        .confirmation
                        .as_ref()
                        .is_some_and(|confirmation| confirmation.answer.is_none())))
    })
}

fn selected_toggle_label(ui: &UiState) -> &'static str {
    let Some(selected) = ui.tasks.selected_id() else {
        return "不可用";
    };
    if super::cron::is_booking(selected) {
        return "预约只读";
    }
    let Some(task) = ui.tasks.records().iter().find(|task| task.id == selected) else {
        return "不可用";
    };
    if task.status != "cancelled"
        && task
            .confirmation
            .as_ref()
            .is_some_and(|confirmation| confirmation.answer.is_none())
    {
        return "先答待决策";
    }
    match super::task_view::toggle_action(&task.status) {
        Ok(TaskAction::Pause) => "暂停",
        Ok(TaskAction::Resume) => "继续",
        Ok(TaskAction::Start) if task.status == "cancelled" => "重启",
        Ok(TaskAction::Start) => "启动",
        _ => "不可用",
    }
}

#[allow(dead_code)] // 在线人数还没做，先不画。
pub(super) fn online(ui: &UiState, cols: usize) -> Line<'static> {
    align_right(
        vec![
            Span::styled("● ", Style::default().fg(ui.palette.online)),
            Span::styled(online_label(ui), Style::default().fg(ui.palette.dim)),
        ],
        cols,
    )
}

pub(super) fn hint(ui: &UiState, cols: usize) -> Line<'static> {
    let tasks = ui.tasks.page == super::tasks::Page::Tasks;
    let pending_count = pending_tasks(ui).count();
    let pending = format!("待决 {pending_count}");
    let pending_shortcut = ui.input.is_empty() && ui.images.is_empty();
    let delete_confirm = tasks
        && ui
            .tasks
            .selected_id()
            .is_some_and(|id| ui.tasks.delete_confirm_for(id));
    if !ui.toast.is_empty() && !delete_confirm {
        if ui.tasks.page == super::tasks::Page::Current && !ui.name.is_empty() && !ui.busy {
            let actions: Vec<(&str, &str)> = if pending_count > 0 && pending_shortcut {
                vec![("g", &pending)]
            } else {
                Vec::new()
            };
            let labels: Vec<&str> = if pending_count > 0 && !pending_shortcut {
                vec![&pending]
            } else {
                Vec::new()
            };
            let mut line = shortcuts(ui, cols, &labels, &actions);
            let remaining = cols.saturating_sub(line.width() + 3);
            if remaining > 0 {
                line.spans.push(Span::styled(
                    format!(" · {}", fit(&ui.toast, remaining)),
                    Style::default().fg(ui.palette.dim),
                ));
            }
            return line;
        }
        return Line::from(Span::styled(
            format!(" {}", fit(&ui.toast, cols.saturating_sub(1))),
            Style::default().fg(ui.palette.dim),
        ));
    }
    let completing = !tasks && !hits(ui).is_empty();
    let holding = !tasks && !ui.images.is_empty();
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
    let dm = match &ui.view {
        super::View::Dm(peer) if link.is_none() && !ui.name.is_empty() => {
            Some(format!("私信 · {peer}"))
        }
        _ => None,
    };
    let toggle = selected_toggle_label(ui);
    let mut labels = Vec::new();
    let note_hint = "笔记只读";
    for q in &queued {
        labels.push(q.as_str());
    }
    if let Some(l) = link {
        labels.push(l);
    }
    if let Some(l) = offline {
        labels.push(l);
    }
    if let Some(d) = dm.as_deref() {
        labels.push(d);
    }
    let mut actions = Vec::new();
    if ui.tasks.page == super::tasks::Page::Current && !ui.name.is_empty() && link.is_none() {
        if pending_count > 0 {
            if pending_shortcut {
                actions.push(("g", pending.as_str()));
            } else {
                labels.insert(0, pending.as_str());
            }
        }
    }
    if tasks && super::tasks::note_focused(ui) {
        actions.extend([("↑↓", "选择"), ("tab", "切页"), ("pgup/dn", "滚详情")]);
        labels.insert(0, note_hint);
    } else if tasks && super::tasks::cron_focused(ui) {
        actions.extend([
            ("↑↓", "选择"),
            ("tab", "切页"),
            ("␣", "停用/继续"),
            ("enter", "看任务"),
            ("/cron", "对话管理"),
        ]);
    } else if tasks {
        // 顺序即使用频率：先导航，再切页，再状态控制，最后是低频的删除/改派。
        let events = if super::tasks::events_open(ui) {
            "回详情"
        } else {
            "事件"
        };
        actions.extend([
            ("↑↓", "选择"),
            ("tab", "切页"),
            ("␣", toggle),
            ("c", "追问"),
            ("v", events),
            ("dd", "删除"),
            ("r", "改派"),
        ]);
        if let Some(label) = super::tasks::thinking_toggle_label(ui) {
            actions.push(("t", label));
        }
    } else if completing {
        actions.extend([("tab", "补全"), ("↑↓", "选择"), ("enter", "发送")]);
    } else if holding {
        actions.extend([("enter", "发送图片"), ("backspace", "移除")]);
    } else if ui.name.is_empty() && !ui.busy {
        actions.extend([("/name", "起名"), ("tab", "本机名")]);
    } else if link.is_none() {
        actions.extend([("tab", "切页"), ("/", "命令")]);
        if !ui.notice_open.is_empty() {
            actions.push(("^o", "折回记录"));
        } else if ui
            .bubbles
            .iter()
            .any(|bubble| super::transcript::is_notice(ui, bubble))
        {
            actions.push(("^o", "展开记录"));
        }
        if ui.notice_focus.is_some() {
            actions.push(("t", "看卡"));
        }
    }
    shortcuts(ui, cols, &labels, &actions)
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
        if *key == "dd"
            && ui.tasks.page == super::tasks::Page::Tasks
            && ui
                .tasks
                .selected_id()
                .is_some_and(|id| ui.tasks.delete_confirm_for(id))
        {
            spans.push(Span::styled(
                "d".to_string(),
                Style::default().fg(ui.palette.dim),
            ));
            spans.push(Span::styled(
                "d".to_string(),
                Style::default().fg(ui.palette.accent),
            ));
        } else {
            spans.push(Span::styled(
                (*key).to_string(),
                Style::default().fg(ui.palette.accent),
            ));
        }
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

    fn hint_text(ui: &UiState) -> String {
        hint(ui, 200)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn queued_interactive_items_are_listed_one_by_one() {
        let mut ui = crate::client::tui::tests::sample();
        ui.queued = 2;
        ui.queued_items = vec!["改第二段".into(), "看昨日日志".into()];
        let line = hint_text(&ui);
        assert!(line.contains("排队 改第二段"), "{line}");
        assert!(line.contains("排队 看昨日日志"), "{line}");
        assert!(
            !line.contains("排队 2"),
            "排队要逐条列出，不再只给计数：{line}"
        );
    }

    #[test]
    fn queued_count_remains_as_fallback_without_items() {
        let mut ui = crate::client::tui::tests::sample();
        ui.queued = 2;
        assert!(hint_text(&ui).contains("排队 2"));
    }
}
