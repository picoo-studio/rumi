use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Span,
    widgets::{Block, BorderType, Clear, Paragraph, Wrap},
    Frame,
};
use rumi_core::protocol::{ClientMsg, LoopIntent};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use super::{Palette, UiState};

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    pending: Vec<LoopIntent>,
    selected: usize,
    details: bool,
    scroll: u16,
    review: Option<(String, bool)>,
    status: String,
    terms: Vec<(Rect, usize)>,
}

impl State {
    pub(super) fn disconnected(&mut self) {
        self.pending.clear();
        self.terms.clear();
        self.selected = 0;
        self.details = false;
        self.review = None;
        self.status = "Hub 未连接".into();
    }

    pub(super) fn sync(&mut self, result: Result<Vec<LoopIntent>, String>) {
        match result {
            Ok(pending) => {
                self.terms.clear();
                let selected = self.pending.get(self.selected).map(|item| &item.id);
                let retained =
                    selected.and_then(|id| pending.iter().position(|item| &item.id == id));
                self.selected = retained.unwrap_or(0);
                if retained.is_none() {
                    self.details = false;
                    self.scroll = 0;
                }
                self.pending = pending;
                if self.review.is_none() {
                    self.status.clear();
                }
            }
            Err(error) => self.status = error,
        }
    }

    pub(super) fn reviewed(&mut self, id: &str, result: Result<Vec<LoopIntent>, String>) {
        let Some((_, approve)) = self.review.take_if(|(pending, _)| pending == id) else {
            return;
        };
        let saved = result.is_ok();
        self.sync(result);
        if saved {
            self.status = if approve {
                "Loop 已启用"
            } else {
                "提案已拒绝"
            }
            .into();
        }
    }
}

pub(super) fn toggle(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    ui.rumination.open = !ui.rumination.open;
    request(&mut ui.rumination, net);
}

pub(super) fn request(state: &mut State, net: Option<&mpsc::Sender<ClientMsg>>) {
    if state.open {
        state.status = if net.is_some_and(|net| net.try_send(ClientMsg::LoopIntents).is_ok()) {
            "正在读取 Loop 待审批项…"
        } else {
            "未能读取 Loop 待审批项，按 r 重试"
        }
        .into();
    }
}

fn review(state: &mut State, approve: bool, net: Option<&mpsc::Sender<ClientMsg>>) {
    if state.review.is_some() {
        return;
    }
    let Some(item) = state.pending.get(state.selected) else {
        return;
    };
    let id = item.id.clone();
    if net.is_some_and(|net| {
        net.try_send(ClientMsg::ReviewLoopIntent {
            id: id.clone(),
            approve,
        })
        .is_ok()
    }) {
        state.review = Some((id, approve));
        state.status = "正在保存审批…".into();
    } else {
        state.status = "审批未发送，请检查 Hub 连接".into();
    }
}

pub(super) fn key(state: &mut State, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) {
    if key.kind != KeyEventKind::Press {
        return;
    }
    match (state.details, key.code) {
        (true, KeyCode::Esc) => state.details = false,
        (false, KeyCode::Esc) => state.open = false,
        (_, KeyCode::Char('r')) => request(state, net),
        (false, KeyCode::Left | KeyCode::Up | KeyCode::BackTab) => {
            state.selected = state.selected.saturating_sub(1);
        }
        (false, KeyCode::Right | KeyCode::Down | KeyCode::Tab) => {
            state.selected = (state.selected + 1).min(state.pending.len().saturating_sub(1));
        }
        (false, KeyCode::Enter) if !state.pending.is_empty() => {
            state.details = true;
            state.scroll = 0;
        }
        (true, KeyCode::Down) => state.scroll = state.scroll.saturating_add(1),
        (true, KeyCode::Up) => state.scroll = state.scroll.saturating_sub(1),
        (true, KeyCode::Char('a')) => review(state, true, net),
        (true, KeyCode::Char('x')) => review(state, false, net),
        _ => {}
    }
}

pub(super) fn mouse(state: &mut State, mouse: MouseEvent) {
    if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
        return;
    }
    let position = Position::new(mouse.column, mouse.row);
    if let Some((_, index)) = state.terms.iter().find(|(area, _)| area.contains(position)) {
        state.selected = *index;
        state.details = true;
        state.scroll = 0;
    }
}

pub(super) fn draw(frame: &mut Frame, state: &mut State, palette: Palette) {
    state.terms.clear();
    if !state.open {
        return;
    }
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(if screen.width >= 76 { 6 } else { 0 })
        .min(116);
    let height = screen
        .height
        .saturating_sub(if screen.height >= 20 { 4 } else { 0 })
        .min(34);
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.rule))
        .title(format!(" 思考云 · {} 条 Loop 待审批 ", state.pending.len()));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if inner.width < 5 || inner.height < 3 {
        return;
    }
    let body = Rect::new(inner.x, inner.y, inner.width, inner.height - 2);
    let help = if state.details {
        "a 批准 · x 拒绝 · ↑↓ 滚动 · Esc 返回"
    } else {
        "方向键选词 · Enter 查看 · r 刷新 · Esc 返回"
    };
    frame.render_widget(
        Paragraph::new(help).style(Style::default().fg(palette.dim)),
        Rect::new(inner.x, body.bottom(), inner.width, 1),
    );
    frame.render_widget(
        Paragraph::new(state.status.as_str()).style(Style::default().fg(palette.summary)),
        Rect::new(inner.x, body.bottom() + 1, inner.width, 1),
    );
    if let Some(item) = state.pending.get(state.selected).filter(|_| state.details) {
        let content = format!(
            "{}\n\n触发：{}\n任务目标：{}\n允许动作：仅创建待开始任务卡，不自动执行。\n停止：每轮至多建一张；任务结果不再触发。\n\n来源：{}\n{}",
            item.title, item.trigger, item.goal, item.source_id, item.evidence,
        );
        frame.render_widget(
            Paragraph::new(content)
                .wrap(Wrap { trim: false })
                .scroll((state.scroll, 0)),
            body,
        );
    } else if state.pending.is_empty() {
        frame.render_widget(Paragraph::new("暂无待审批意图"), body);
    } else {
        draw_terms(frame, state, body, palette);
    }
}

fn draw_terms(frame: &mut Frame, state: &mut State, body: Rect, palette: Palette) {
    let mut row = 0_u16;
    let mut x = 0;
    let mut words = Vec::new();
    for (index, item) in state.pending.iter().enumerate() {
        let label = format!(" {} ", item.title);
        let width = label.width().min(body.width as usize) as u16;
        if x + width > body.width {
            row += 1;
            x = 0;
        }

        words.push((row, x, width, index, label));
        x = x.saturating_add(width + 1);
    }
    let top = words[state.selected].0.saturating_sub(body.height - 1);
    for (row, x, width, index, label) in words {
        if row < top || row - top >= body.height {
            continue;
        }
        let area = Rect::new(body.x + x, body.y + row - top, width, 1);
        let style = if index == state.selected {
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::REVERSED)
        } else {
            Style::default().fg(palette.summary)
        };
        frame.render_widget(Paragraph::new(Span::styled(label, style)), area);
        state.terms.push((area, index));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn review_requires_details_and_removes_a_word_only_after_hub_confirmation() {
        let mut state = State::default();
        let item = LoopIntent {
            id: "proposal".into(),
            title: "回归测试".into(),
            trigger: "收到可复现缺陷".into(),
            goal: "建立回归".into(),
            source_id: "source".into(),
            evidence: "来源对话".into(),
        };
        state.sync(Ok(vec![item]));
        let (tx, mut rx) = mpsc::channel(2);
        let press = |state: &mut State, code| {
            key(state, KeyEvent::new(code, KeyModifiers::NONE), Some(&tx))
        };
        press(&mut state, KeyCode::Char('a'));
        assert!(rx.try_recv().is_err());
        press(&mut state, KeyCode::Enter);
        press(&mut state, KeyCode::Char('a'));
        assert!(
            matches!(rx.try_recv(), Ok(ClientMsg::ReviewLoopIntent { id, approve: true }) if id == "proposal")
        );
        state.reviewed("other", Ok(vec![]));
        assert_eq!(state.pending.len(), 1);
        state.reviewed("proposal", Err("写入失败".into()));
        assert_eq!(state.pending.len(), 1);
        press(&mut state, KeyCode::Char('a'));
        state.reviewed("proposal", Ok(vec![]));
        assert!(state.pending.is_empty());
        assert_eq!(state.status, "Loop 已启用");
    }
}
