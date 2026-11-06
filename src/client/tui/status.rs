//! 在线行和底栏提示。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::paint::{align_right, fit};
use super::{hits, online_label, UiState};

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
    let pending = format!("待决 {}", ui.term_links.pending_count());
    let delete_confirm = tasks
        && ui
            .tasks
            .selected_id()
            .is_some_and(|id| ui.tasks.delete_confirm_for(id));
    if !ui.toast.is_empty() && !delete_confirm {
        if ui.tasks.page == super::tasks::Page::Current && !ui.name.is_empty() && !ui.busy {
            let mut line = shortcuts(ui, cols, &[], &[("g", &pending), ("p", "进展")]);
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
    let queued = (ui.queued > 0).then(|| format!("排队 {}", ui.queued));
    let link = (ui.busy && !completing && !holding).then(|| {
        if ui.name.is_empty() {
            "连接中"
        } else {
            "重连中"
        }
    });
    let dm = match &ui.view {
        super::View::Dm(peer) if link.is_none() && !ui.name.is_empty() => {
            Some(format!("私信 · {peer}"))
        }
        _ => None,
    };
    let parts: &[(&str, &str)] = if tasks {
        &[
            ("n", "新任务"),
            ("↑↓", "选择"),
            ("␣", "暂停/继续"),
            ("dd", "删除"),
            ("tab", "切页"),
        ]
    } else if ui.tasks.page == super::tasks::Page::Cron {
        &[
            ("␣", "停用/继续"),
            ("↑↓", "选择"),
            (
                "enter",
                if ui.input.trim().is_empty() {
                    "看任务"
                } else {
                    "发送"
                },
            ),
            ("tab", "切页"),
            ("/cron", "对话管理"),
        ]
    } else if completing {
        &[("tab", "补全"), ("↑↓", "选择"), ("enter", "发送")]
    } else if holding {
        &[("enter", "发送图片"), ("backspace", "移除")]
    } else if ui.name.is_empty() && !ui.busy {
        &[("/name", "起名"), ("tab", "本机名")]
    } else if link.is_some() {
        &[]
    } else {
        &[("tab", "切页"), ("/", "命令")]
    };
    let mut labels = Vec::new();
    if let Some(q) = queued.as_deref() {
        labels.push(q);
    }
    if let Some(l) = link {
        labels.push(l);
    }
    if let Some(d) = dm.as_deref() {
        labels.push(d);
    }
    let mut actions = Vec::new();
    if ui.tasks.page == super::tasks::Page::Current && !ui.name.is_empty() && link.is_none() {
        actions.extend([("g", pending.as_str()), ("p", "进展")]);
    }
    actions.extend_from_slice(parts);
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
