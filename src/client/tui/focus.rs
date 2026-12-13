use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, MouseEventKind};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Block, BorderType, Clear, Paragraph},
    Frame,
};
use rumi_core::protocol::{nid, ClientMsg, FocusReflection, Scope};
use tokio::sync::mpsc;

use super::{
    paint::{fit, wrap_spans},
    tasks, UiState,
};

#[derive(Default)]
pub(super) struct State {
    pinned: Option<Pinned>,
    pub(super) open: bool,
    display: Display,
    scroll: u16,
}

struct Pinned {
    task_id: String,
    title: String,
}

#[derive(Default)]
enum Display {
    #[default]
    Empty,
    Pending {
        id: String,
        since: Instant,
    },
    Ready(FocusReflection),
    Error(String),
}

impl State {
    pub(super) fn task_id(&self) -> Option<&str> {
        self.pinned.as_ref().map(|pinned| pinned.task_id.as_str())
    }

    pub(super) fn label(&self) -> Option<String> {
        self.pinned
            .as_ref()
            .map(|pinned| format!("焦点 {}", fit(&pinned.title, 24)))
    }

    pub(super) fn receive(&mut self, id: &str, result: Result<FocusReflection, String>) {
        if matches!(&self.display, Display::Pending { id: pending, .. } if pending == id) {
            self.display = match result {
                Ok(result) => Display::Ready(result),
                Err(error) => Display::Error(error),
            };
            self.scroll = 0;
        }
    }

    pub(super) fn disconnected(&mut self) {
        if matches!(self.display, Display::Pending { .. }) {
            self.display = Display::Error("Hub 已断开；重连后再打开反思器".into());
        }
    }

    pub(super) fn tick(&mut self) -> bool {
        if matches!(&self.display, Display::Pending { since, .. } if since.elapsed() >= Duration::from_secs(125))
        {
            self.display = Display::Error("等待反思回执超时；可稍后重开".into());
            return self.open;
        }
        false
    }

    pub(super) fn toggle(&mut self, net: Option<&mpsc::Sender<ClientMsg>>) {
        self.open = !self.open;
        if !self.open || matches!(self.display, Display::Pending { .. }) {
            return;
        }
        self.scroll = 0;
        let Some(pinned) = &self.pinned else {
            self.display = Display::Empty;
            return;
        };
        let Some(net) = net else {
            self.display = Display::Error("尚未连上 Hub".into());
            return;
        };
        let id = nid();
        let request = ClientMsg::ReflectFocus {
            id: id.clone(),
            task_id: pinned.task_id.clone(),
        };
        self.display = if net.try_send(request).is_ok() {
            Display::Pending {
                id,
                since: Instant::now(),
            }
        } else {
            Display::Error("焦点反思请求未发出".into())
        };
    }

    fn scroll_by(&mut self, delta: i16) {
        self.scroll = self.scroll.saturating_add_signed(delta);
    }
}

pub(super) fn toggle_pin(ui: &mut UiState) {
    let task = tasks::task_focused(ui)
        .then(|| ui.tasks.selected_task())
        .flatten();
    let Some(task) = task.filter(|task| task.scope == Scope::Room) else {
        ui.toast = "在任务页选中一张房间任务，再按 Ctrl+F 钉住焦点".into();
        return;
    };
    let pinned = (ui.focus.task_id() != Some(task.id.as_str())).then(|| Pinned {
        task_id: task.id.clone(),
        title: if task.title.trim().is_empty() {
            task.id.clone()
        } else {
            task.title.clone()
        },
    });
    ui.focus = State {
        pinned,
        ..State::default()
    };
    ui.toast.clear();
}

pub(super) fn key(ui: &mut UiState, code: KeyCode) {
    match code {
        KeyCode::Esc => ui.focus.open = false,
        KeyCode::Up => ui.focus.scroll_by(-1),
        KeyCode::Down => ui.focus.scroll_by(1),
        KeyCode::PageUp => ui.focus.scroll_by(-6),
        KeyCode::PageDown => ui.focus.scroll_by(6),
        KeyCode::Delete if ui.focus.pinned.is_some() => {
            ui.focus = State {
                open: true,
                ..State::default()
            };
        }
        KeyCode::Char('o') => {
            if let Some(id) = ui.focus.task_id().map(str::to_owned) {
                if ui.tasks.records().iter().any(|task| task.id == id) {
                    ui.focus.open = false;
                    tasks::open_task(ui, &id);
                } else {
                    ui.toast = format!("焦点任务 {id} 未在当前列表中");
                    ui.focus.open = false;
                }
            }
        }
        _ => {}
    }
}

pub(super) fn mouse(state: &mut State, kind: MouseEventKind) {
    match kind {
        MouseEventKind::ScrollUp => state.scroll_by(-3),
        MouseEventKind::ScrollDown => state.scroll_by(3),
        _ => {}
    }
}

pub(super) fn draw(frame: &mut Frame, ui: &mut UiState) {
    let state = &mut ui.focus;
    if !state.open {
        return;
    }
    let available = frame.area();
    let width = available.width.saturating_sub(4).min(84);
    let height = available.height.saturating_sub(2).min(23);
    if width < 8 || height < 4 {
        return;
    }
    let area = Rect::new(
        available.x + (available.width - width) / 2,
        available.y + (available.height - height) / 2,
        width,
        height,
    );
    let border = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ui.palette.accent))
        .title(" 反思器 ");
    frame.render_widget(Clear, area);
    let parts =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(border.inner(area));
    frame.render_widget(border, area);
    let mut lines = Vec::new();
    if let Some(pinned) = &state.pinned {
        lines.push(Line::styled(
            format!("焦点：{} ({})", pinned.title, pinned.task_id),
            Style::default()
                .fg(ui.palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::default());
    }
    match &state.display {
        Display::Empty => lines.push(Line::raw(
            "还没有焦点。在任务页选中一张房间任务，按 Ctrl+F 钉住。",
        )),
        Display::Pending { .. } => lines.push(Line::raw("正在按当前反问检查焦点材料…")),
        Display::Error(error) => lines.push(Line::raw(error.clone())),
        Display::Ready(result) => {
            lines.push(Line::raw(format!("反问：{}", result.question)));
            if result.cached {
                lines.push(Line::styled(
                    "证据未变 · 上次结果",
                    Style::default().fg(ui.palette.dim),
                ));
            }
            lines.push(Line::default());
            if let Some(finding) = &result.finding {
                lines.push(Line::raw(format!("观察：{}", finding.observation)));
                lines.push(Line::raw(format!("原文：{}", finding.evidence)));
                lines.push(Line::raw(format!("建议：{}", finding.next_step)));
                if let Some(id) = &finding.revisits_task {
                    lines.push(Line::raw(format!("回看：{id}")));
                }
            } else {
                lines.push(Line::raw("目前材料没有支持新的发现。"));
            }
        }
    }
    let lines: Vec<_> = lines
        .into_iter()
        .flat_map(|line| {
            if line.spans.is_empty() {
                vec![line]
            } else {
                wrap_spans(line.spans, parts[0].width.into())
                    .into_iter()
                    .map(Line::from)
                    .collect()
            }
        })
        .collect();
    state.scroll = state
        .scroll
        .min(lines.len().saturating_sub(parts[0].height.into()) as u16);
    frame.render_widget(Paragraph::new(lines).scroll((state.scroll, 0)), parts[0]);
    let hint = if state.pinned.is_some() {
        "Esc 收起 · o 来源 · Del 清除焦点"
    } else {
        "Esc 收起"
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(ui.palette.dim)),
        parts[1],
    );
}
