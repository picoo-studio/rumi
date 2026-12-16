mod starfield;

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::{Margin, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph},
    Frame,
};
use rumi_core::protocol::{
    ClientMsg, LoopIntent, MullEvidenceKind, MullKind, MullLink, MullTerm,
};
use tokio::sync::mpsc;

use super::{Palette, UiState};
use crate::mulling::{LABEL_MAX, REFLECTION};

const PADDING: u16 = 2;
const INSTRUCTION: &str =
    "用「{{词A}}」审视会话中的「{{词B}}」。根据该意图的触发条件和任务目标，给出一条具体、可验证的改进建议。";

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    pending: Vec<LoopIntent>,
    selected: usize,
    details: bool,
    scroll: u16,
    review: Option<(String, bool)>,
    run: Option<Run>,
    result: Option<MullLink>,
    status: String,
    hits: Vec<(usize, Rect)>,
}

struct Run {
    request: String,
    intent: String,
    started: Instant,
}

impl State {
    fn selected(&self) -> Option<&LoopIntent> {
        self.pending.get(self.selected)
    }

    fn select(&mut self, index: usize) {
        if self.selected != index {
            self.selected = index;
            self.scroll = 0;
            self.result = None;
            self.details = false;
            self.status.clear();
        }
    }

    pub(super) fn animating(&self) -> bool {
        self.open && !self.details && self.selected_run().is_some()
    }

    fn selected_run(&self) -> Option<&Run> {
        let intent = self.selected()?;
        self.run.as_ref().filter(|run| run.intent == intent.id)
    }

    pub(super) fn disconnected(&mut self) {
        *self = Self {
            open: self.open,
            status: "Hub 未连接".into(),
            ..Self::default()
        };
    }

    pub(super) fn sync(&mut self, result: Result<Vec<LoopIntent>, String>) {
        match result {
            Ok(pending) => {
                self.hits.clear();
                let retained = self
                    .selected()
                    .and_then(|item| pending.iter().position(|p| p.id == item.id));
                self.selected = retained.unwrap_or(0);
                if retained.is_none() {
                    self.details = false;
                    self.scroll = 0;
                    self.result = None;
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

    pub(super) fn finished(&mut self, id: &str, result: Result<MullLink, String>) {
        let Some(run) = self.run.take_if(|run| run.request == id) else {
            return;
        };
        if !self.selected().is_some_and(|item| item.id == run.intent) {
            return;
        }
        match result {
            Ok(link) => {
                self.status = if link.evidence.is_empty() {
                    "已形成联结 · 推断，未挂可回读依据"
                } else {
                    "已形成联结 · 已挂可回读依据"
                }
                .into();
                self.result = Some(link);
                self.scroll = 0;
            }
            Err(error) => self.status = error,
        }
    }
}

fn mull(state: &mut State, net: Option<&mpsc::Sender<ClientMsg>>) {
    if state.run.is_some() || state.review.is_some() {
        return;
    }
    let Some(item) = state.selected() else {
        return;
    };
    let pair = Box::new([
        MullTerm {
            label: REFLECTION.into(),
            source: "常驻词".into(),
            excerpt: String::new(),
            kind: MullKind::Reflection,
        },
        MullTerm {
            label: crate::clip_head(&format!("意图：{}", item.title), LABEL_MAX),
            source: "对话提取的 Loop 意图".into(),
            excerpt: format!(
                "触发：{}；目标：{}",
                crate::clip_head(&item.trigger, 100),
                crate::clip_head(&item.goal, 200),
            ),
            kind: MullKind::Conversation,
        },
    ]);
    let intent = item.id.clone();
    let request = rumi_core::protocol::nid();
    let sent = net.is_some_and(|net| {
        net.try_send(ClientMsg::Mull {
            id: request.clone(),
            prompt_template: INSTRUCTION.into(),
            pair,
        })
        .is_ok()
    });
    if sent {
        state.run = Some(Run {
            request,
            intent,
            started: Instant::now(),
        });
        state.result = None;
        state.details = false;
        state.scroll = 0;
        state.status.clear();
    } else {
        state.status = "琢磨请求未发送，请检查 Hub 连接".into();
    }
}

pub(super) fn toggle(ui: &mut UiState, net: Option<&mpsc::Sender<ClientMsg>>) {
    ui.mull.open = !ui.mull.open;
    request(&mut ui.mull, net);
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
    if state.review.is_some() || state.run.is_some() {
        return;
    }
    let Some(item) = state.selected() else {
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
        (true, KeyCode::Esc) => {
            state.details = false;
            state.scroll = 0;
        }
        (false, KeyCode::Esc) => state.open = false,
        (_, KeyCode::Char('r')) => request(state, net),
        (_, KeyCode::Enter | KeyCode::Char(' ')) => mull(state, net),
        (_, KeyCode::Char('i')) if state.selected().is_some() => {
            state.details = !state.details;
            state.scroll = 0;
        }
        (true, KeyCode::Down) => state.scroll = state.scroll.saturating_add(1),
        (true, KeyCode::Up) => state.scroll = state.scroll.saturating_sub(1),
        (true, KeyCode::Char('a')) => review(state, true, net),
        (true, KeyCode::Char('x')) => review(state, false, net),
        (false, code) if state.run.is_none() && state.review.is_none() => match code {
            KeyCode::Left | KeyCode::Char('h') => starfield::navigate(state, -1, 0),
            KeyCode::Right | KeyCode::Char('l') => starfield::navigate(state, 1, 0),
            KeyCode::Up | KeyCode::Char('k') => starfield::navigate(state, 0, -1),
            KeyCode::Down | KeyCode::Char('j') => starfield::navigate(state, 0, 1),
            KeyCode::BackTab => starfield::move_focus(state, -1),
            KeyCode::Tab => starfield::move_focus(state, 1),
            _ => {}
        },
        _ => {}
    }
}

pub(super) fn mouse(state: &mut State, mouse: MouseEvent, net: Option<&mpsc::Sender<ClientMsg>>) {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left)
            if state.run.is_none() && state.review.is_none() =>
        {
            let point = Position::new(mouse.column, mouse.row);
            if let Some((index, _)) = state.hits.iter().find(|(_, area)| area.contains(point)) {
                state.select(*index);
                mull(state, net);
            }
        }
        MouseEventKind::ScrollUp => state.scroll = state.scroll.saturating_sub(3),
        MouseEventKind::ScrollDown => state.scroll = state.scroll.saturating_add(3),
        _ => {}
    }
}

pub(super) fn draw(frame: &mut Frame, state: &mut State, palette: Palette) {
    state.hits.clear();
    if !state.open {
        return;
    }
    let screen = frame.area();
    let width = screen
        .width
        .saturating_sub(if screen.width >= 76 { 6 } else { 0 })
        .min(140);
    let height = screen
        .height
        .saturating_sub(if screen.height >= 20 { 4 } else { 0 })
        .min(44);
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.rule));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    if inside.height < 6 || inside.width < 5 {
        frame.render_widget(Paragraph::new("放大窗口 · Esc 返回"), inside);
        return;
    }
    let inner = inside.inner(Margin::new(
        if inside.width >= 9 { PADDING } else { 0 },
        if inside.height >= 11 { PADDING } else { 0 },
    ));
    let heading_height = if inner.height >= 12 { 2 } else { 1 };
    let heading = Rect::new(inner.x, inner.y, inner.width, heading_height);
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(
                "◈ 词云",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::styled(
                format!("{} 条 Loop 待审批", state.pending.len()),
                Style::default().fg(palette.summary),
            ),
        ]),
        heading,
    );
    let dock_height = if inner.height >= 9 { 4 } else { 3 };
    let stage = Rect::new(
        inner.x,
        heading.bottom(),
        inner.width,
        inner.height - heading_height - dock_height,
    );
    let dock = Rect::new(inner.x, stage.bottom(), inner.width, dock_height);
    if stage.width >= 78 {
        let side = (stage.width / 3).clamp(28, 42);
        let map = Rect::new(stage.x, stage.y, stage.width - side - PADDING, stage.height);
        starfield::draw(frame, state, map, palette);
        draw_details(
            frame,
            state,
            Rect::new(map.right() + PADDING, stage.y, side, stage.height),
            palette,
        );
    } else if state.details {
        draw_details(frame, state, stage, palette);
    } else {
        starfield::draw(frame, state, stage, palette);
    }
    draw_dock(frame, state, dock, palette);
}

fn draw_details(frame: &mut Frame, state: &mut State, area: Rect, palette: Palette) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette.dim))
        .padding(Padding::new(
            PADDING,
            PADDING,
            if area.height >= 10 { PADDING } else { 0 },
            if area.height >= 10 { PADDING } else { 0 },
        ));
    let body = if area.height >= 5 && area.width >= 10 {
        block.inner(area)
    } else {
        area
    };
    if body != area {
        frame.render_widget(block, area);
    }
    if body.is_empty() {
        return;
    }
    let heading = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let hint = Style::default().fg(palette.dim);
    let lines = if let Some(item) = state.selected() {
        let mut lines = Vec::new();
        if let Some(link) = &state.result {
            lines.push(Line::styled(link.label.as_str(), heading));
            if link.evidence.is_empty() {
                lines.push(Line::styled("新联结 · 推断，未找到可回读依据", hint));
            } else {
                lines.push(Line::styled("新联结 · 已挂可回读依据", hint));
                for item in &link.evidence {
                    let kind = match item.kind {
                        MullEvidenceKind::Task => "账本卡",
                        MullEvidenceKind::Note => "笔记",
                        MullEvidenceKind::Git => "git",
                    };
                    lines.push(Line::styled(format!("依据[{kind}] {}", item.reference), hint));
                }
            }
            lines.push(Line::default());
            lines.push(Line::raw(link.insight.as_str()));
        }
        if state.details || state.result.is_none() {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.extend([
                Line::styled(item.title.as_str(), heading),
                Line::default(),
                Line::raw(format!("触发：{}", item.trigger)),
                Line::raw(format!("任务目标：{}", item.goal)),
                Line::raw("允许动作：仅创建待开始任务卡，不自动执行。"),
                Line::raw("停止：每轮至多建一张；任务结果不再触发。"),
                Line::default(),
                Line::styled(format!("来源：{}", item.source_id), hint),
                Line::raw(item.evidence.as_str()),
            ]);
        }
        lines
    } else {
        vec![Line::raw("暂无待审批意图")]
    };
    let lines: Vec<_> = lines
        .into_iter()
        .flat_map(|line| {
            if line.spans.is_empty() {
                return vec![Line::default()];
            }
            line.spans
                .into_iter()
                .flat_map(|span| {
                    span.content
                        .split('\n')
                        .flat_map(|text| {
                            super::paint::wrap_spans(
                                vec![Span::styled(text.to_owned(), span.style)],
                                usize::from(body.width),
                            )
                            .into_iter()
                            .map(Line::from)
                        })
                        .collect::<Vec<_>>()
                })
                .collect()
        })
        .collect();
    state.scroll = state
        .scroll
        .min(lines.len().saturating_sub(usize::from(body.height)) as u16);
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().fg(palette.body))
            .scroll((state.scroll, 0)),
        body,
    );
}

fn draw_dock(frame: &mut Frame, state: &State, area: Rect, palette: Palette) {
    let mut y = area.y;
    if area.height == 4 {
        draw_line(
            frame,
            Rect::new(area.x, y, area.width, 1),
            "─".repeat(usize::from(area.width)),
            palette.dim,
        );
        y += 1;
    }
    let label = state.selected().map_or("—", |item| item.title.as_str());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " 意图 ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::REVERSED | Modifier::BOLD),
            ),
            Span::styled(format!("  {label}"), Style::default().fg(palette.body)),
        ])),
        Rect::new(area.x, y, area.width, 1),
    );
    let status = if state.run.is_some() {
        "琢磨中…"
    } else if state.status.is_empty() && state.pending.is_empty() {
        "暂无待审批意图"
    } else if state.status.is_empty() {
        "点击词条或按空格／回车，与「反思」连线"
    } else {
        &state.status
    };
    draw_line(
        frame,
        Rect::new(area.x, y + 1, area.width, 1),
        status,
        palette.summary,
    );
    let help = if state.details {
        "a 批准 · x 拒绝 · ↑↓ 滚动 · Esc 返回星图"
    } else if state.result.is_some() {
        "i 查看联结和来源 · 方向键选意图 · Esc 返回"
    } else {
        "方向键选意图 · i 查看详情 · r 刷新 · Esc 返回"
    };
    draw_line(
        frame,
        Rect::new(area.x, y + 2, area.width, 1),
        help,
        palette.dim,
    );
}

fn draw_line<'a>(
    frame: &mut Frame,
    area: Rect,
    text: impl Into<Line<'a>>,
    color: ratatui::style::Color,
) {
    frame.render_widget(
        Paragraph::new(text.into()).style(Style::default().fg(color)),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{backend::TestBackend, Terminal};
    use rumi_core::protocol::ServerMsg;

    fn intent(id: &str, title: &str) -> LoopIntent {
        LoopIntent {
            id: id.into(),
            title: title.into(),
            trigger: "收到可复现缺陷".into(),
            goal: "建立回归".into(),
            source_id: "source".into(),
            evidence: "来源对话".into(),
        }
    }

    fn press(state: &mut State, code: KeyCode, tx: &mpsc::Sender<ClientMsg>) {
        key(state, KeyEvent::new(code, KeyModifiers::NONE), Some(tx));
    }

    fn mull_request(rx: &mut mpsc::Receiver<ClientMsg>, title: &str) -> String {
        let ClientMsg::Mull {
            id,
            prompt_template,
            pair,
        } = rx.try_recv().unwrap()
        else {
            panic!("expected a mull request");
        };
        assert_eq!(pair[0].kind, MullKind::Reflection);
        assert_eq!(pair[0].label, REFLECTION);
        assert!(pair[1].label.contains(title));
        assert!(pair[1].excerpt.contains("建立回归"));
        assert!(!pair[1].excerpt.contains("来源对话"));
        assert!(crate::mulling::prompt(&prompt_template, *pair).is_ok());
        id
    }

    #[test]
    fn enter_and_space_send_one_reflection_for_the_selected_intent() {
        let mut ui = super::super::state::bare("tester");
        ui.mull.open = true;
        ui.mull.sync(Ok(vec![
            intent("first", "回归测试"),
            intent("second", "派单校验"),
        ]));
        let (tx, mut rx) = mpsc::channel(4);
        press(&mut ui.mull, KeyCode::Right, &tx);
        press(&mut ui.mull, KeyCode::Enter, &tx);
        let request = mull_request(&mut rx, "派单校验");
        press(&mut ui.mull, KeyCode::Char(' '), &tx);
        assert!(rx.try_recv().is_err());
        assert!(ui.mull.animating());
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::MullResult {
                id: "another-request".into(),
                result: Err("out of order".into()),
            },
        );
        assert!(ui.mull.animating());
        super::super::net_apply::apply_server(
            &mut ui,
            ServerMsg::MullResult {
                id: request,
                result: Ok(MullLink {
                    label: "联结".into(),
                    insight: "核对".into(),
                    evidence: Vec::new(),
                }),
            },
        );
        assert!(!ui.mull.animating());
        assert_eq!(ui.mull.result.as_ref().unwrap().insight, "核对");
        press(&mut ui.mull, KeyCode::Left, &tx);
        assert!(ui.mull.result.is_none());
        press(&mut ui.mull, KeyCode::Char(' '), &tx);
        mull_request(&mut rx, "回归测试");
    }

    #[test]
    fn restored_starfield_clicks_only_intents_and_keeps_its_layout() {
        let palette = super::super::state::bare("tester").palette;
        let mut terminal = Terminal::new(TestBackend::new(160, 54)).unwrap();
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.sync(Ok(vec![
            intent("first", "回归测试"),
            intent("second", "派单校验"),
        ]));
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        let initial_hits = state.hits.clone();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(10, 5)].symbol(), "╭");
        assert_eq!(buffer[(13, 8)].symbol(), "◈");
        assert_eq!(buffer[(13, 42)].symbol(), "─");
        let anchor = buffer
            .content()
            .iter()
            .position(|cell| cell.symbol() == "反")
            .unwrap();
        assert!(buffer.content().iter().any(|cell| cell
            .symbol()
            .chars()
            .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))));
        assert_eq!(initial_hits.len(), 2);

        let (_, target) = initial_hits.iter().find(|(i, _)| *i == 1).unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        mouse(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: (anchor % 160) as u16,
                row: (anchor / 160) as u16,
                modifiers: KeyModifiers::NONE,
            },
            Some(&tx),
        );
        assert!(rx.try_recv().is_err());
        mouse(
            &mut state,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: target.x,
                row: target.y,
                modifiers: KeyModifiers::NONE,
            },
            Some(&tx),
        );
        mull_request(&mut rx, "派单校验");
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        assert_eq!(state.hits, initial_hits);
        assert!(terminal.backend().buffer().content().iter().any(|cell| {
            cell.fg == palette.peer
                && cell
                    .symbol()
                    .chars()
                    .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
        }));
    }

    #[test]
    fn narrow_starfield_does_not_move_when_the_result_arrives() {
        let palette = super::super::state::bare("tester").palette;
        let mut terminal = Terminal::new(TestBackend::new(54, 30)).unwrap();
        let mut state = State {
            open: true,
            ..State::default()
        };
        state.sync(Ok(vec![intent("first", "回归测试")]));
        let (tx, mut rx) = mpsc::channel(2);
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        let initial_hits = state.hits.clone();
        press(&mut state, KeyCode::Enter, &tx);
        let request = mull_request(&mut rx, "回归测试");
        state.finished(
            &request,
            Ok(MullLink {
                label: "联结".into(),
                insight: "核对\n\n执行".into(),
                evidence: Vec::new(),
            }),
        );
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        assert_eq!(state.hits, initial_hits);
        assert!(terminal.backend().buffer().content().iter().any(|cell| {
            cell.fg == palette.peer
                && cell
                    .symbol()
                    .chars()
                    .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
        }));
        press(&mut state, KeyCode::Char('i'), &tx);
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let insight = buffer
            .content()
            .windows(3)
            .position(|cells| cells[0].symbol() == "核" && cells[2].symbol() == "对")
            .unwrap();
        assert_eq!(buffer.content()[insight + 54].symbol(), " ");
        assert_eq!(buffer.content()[insight + 2 * 54].symbol(), "执");
    }

    #[test]
    fn approval_still_requires_opening_details_and_waits_for_confirmation() {
        let mut state = State::default();
        state.sync(Ok(vec![intent("proposal", "回归测试")]));
        let (tx, mut rx) = mpsc::channel(2);
        press(&mut state, KeyCode::Char('a'), &tx);
        assert!(rx.try_recv().is_err());
        press(&mut state, KeyCode::Char('i'), &tx);
        press(&mut state, KeyCode::Char('a'), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(ClientMsg::ReviewLoopIntent { id, approve: true }) if id == "proposal")
        );
        state.reviewed("other", Ok(vec![]));
        assert_eq!(state.pending.len(), 1);
        state.reviewed("proposal", Err("写入失败".into()));
        press(&mut state, KeyCode::Char('a'), &tx);
        state.reviewed("proposal", Ok(vec![]));
        assert!(state.pending.is_empty());
        assert_eq!(state.status, "Loop 已启用");
    }

    #[test]
    fn result_marks_grounded_links_and_labels_evidence_free_ones_as_inference() {
        use rumi_core::protocol::{MullEvidence, MullEvidenceKind};

        let palette = super::super::state::bare("tester").palette;
        let mut state = State {
            open: true,
            details: true,
            ..State::default()
        };
        state.sync(Ok(vec![intent("first", "回归测试")]));
        state.run = Some(Run {
            request: "req".into(),
            intent: "first".into(),
            started: Instant::now(),
        });
        state.finished(
            "req",
            Ok(MullLink {
                label: "联结".into(),
                insight: "想法".into(),
                evidence: vec![MullEvidence {
                    kind: MullEvidenceKind::Task,
                    reference: "card-1".into(),
                    excerpt: "摘要".into(),
                }],
            }),
        );
        assert!(state.status.contains("已挂可回读依据"), "{}", state.status);
        let mut terminal = Terminal::new(TestBackend::new(160, 54)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .filter(|symbol| !symbol.trim().is_empty())
            .collect();
        assert!(text.contains("card-1"), "{text}");
        assert!(text.contains("依据[账本卡]"), "{text}");

        state.run = Some(Run {
            request: "req2".into(),
            intent: "first".into(),
            started: Instant::now(),
        });
        state.finished(
            "req2",
            Ok(MullLink {
                label: "联结".into(),
                insight: "找不到依据".into(),
                evidence: Vec::new(),
            }),
        );
        assert!(state.status.contains("推断"), "{}", state.status);
        terminal
            .draw(|frame| draw(frame, &mut state, palette))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .filter(|symbol| !symbol.trim().is_empty())
            .collect();
        assert!(text.contains("未找到可回读依据"), "{text}");
    }
}
