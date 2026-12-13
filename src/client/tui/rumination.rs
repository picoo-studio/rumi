use std::collections::{hash_map::DefaultHasher, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    symbols::Marker,
    widgets::{canvas, Block, Clear, Paragraph, Wrap},
    Frame,
};
use rumi_core::protocol::{ClientMsg, RuminationLink, RuminationTerm};
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::UiState;
use crate::ruminations::{self, Cloud, LABEL_MAX};

#[derive(Default)]
pub(super) struct State {
    pub(super) open: bool,
    cloud: Cloud,
    seed: Vec<RuminationTerm>,
    terms: Vec<RuminationTerm>,
    focused: usize,
    slots: [Option<usize>; 2],
    hits: Vec<(usize, Rect)>,
    draft: Option<Draft>,
    adding: Option<String>,
    status: String,
    scroll: u16,
}

struct Draft {
    id: String,
    pair: [RuminationTerm; 2],
    state: DraftState,
}

enum DraftState {
    Pending(Instant),
    Ready(RuminationLink),
}

impl State {
    pub(super) fn can_resume(&self) -> bool {
        !self.cloud.name.is_empty()
    }

    pub(super) fn animating(&self) -> bool {
        self.open && self.pending()
    }

    fn rebuild(&mut self) {
        let focused = self.terms.get(self.focused).cloned();
        let slots = self
            .slots
            .map(|slot| slot.and_then(|i| self.terms.get(i).cloned()));
        let mut seen = HashSet::new();
        self.terms = self
            .cloud
            .links
            .iter()
            .map(|link| &link.term)
            .chain(&self.cloud.terms)
            .chain(&self.seed)
            .filter(|term| seen.insert(term.label.to_lowercase()))
            .cloned()
            .collect();
        let index = |term: RuminationTerm| self.terms.iter().position(|t| t.label == term.label);
        self.focused = focused.and_then(index).unwrap_or_default();
        self.slots = slots.map(|slot| slot.and_then(index));
        self.hits.clear();
    }

    fn pending(&self) -> bool {
        matches!(
            self.draft.as_ref().map(|draft| &draft.state),
            Some(DraftState::Pending(_))
        )
    }

    fn select(&mut self) {
        if self.pending() || self.terms.is_empty() {
            return;
        }
        let idx = self.focused;
        self.slots = match self.slots {
            [Some(a), b] if a == idx => [b, None],
            [a, Some(b)] if b == idx => [a, None],
            [None, _] => [Some(idx), None],
            [a, _] => [a, Some(idx)],
        };
        self.draft = None;
        self.status.clear();
    }

    fn reply(&mut self, id: &str, result: Result<RuminationLink, String>) {
        let Some(draft) = self
            .draft
            .as_mut()
            .filter(|draft| draft.id == id && matches!(draft.state, DraftState::Pending(_)))
        else {
            return;
        };
        match result {
            Ok(mut link) => {
                let base = link.label.clone();
                let present = |name: &str| {
                    self.terms
                        .iter()
                        .any(|term| term.label.to_lowercase() == name.to_lowercase())
                };
                let mut n = 2;
                while present(&link.label) {
                    let suffix = format!(" ({n})");
                    link.label = base.chars().take(LABEL_MAX - suffix.len()).collect();
                    link.label.push_str(&suffix);
                    n += 1;
                }
                draft.state = DraftState::Ready(link);
                self.status = "预览仅自己可见；s 保存到本机笔记".into();
            }
            Err(error) => {
                self.draft = None;
                self.status = error;
            }
        }
    }

    pub(super) fn disconnected(&mut self) {
        if self.pending() {
            self.draft = None;
            self.status = "Hub 已断开，重连后按 Enter 重试".into();
        }
    }

    pub(super) fn tick(&mut self) -> bool {
        if let Some(DraftState::Pending(since)) = self.draft.as_ref().map(|draft| &draft.state) {
            if since.elapsed() >= Duration::from_secs(125) {
                self.draft = None;
                self.status = "未收到碰撞回执；检查 Hub 版本后重试".into();
                return self.open;
            }
        }
        false
    }
}

pub(super) fn command(ui: &mut UiState, arg: &str) {
    if arg.is_empty() {
        if ui.rumination.can_resume() {
            ui.rumination.open = true;
        } else {
            ui.toast = "用法：/ruminate 云名 | 目标（创建或改目标）；/ruminate 云名（打开）".into();
        }
        return;
    }
    let (name, goal) = arg
        .split_once('|')
        .map_or((arg, None), |(name, goal)| (name, Some(goal)));
    let Some(data) = crate::data_dir() else {
        ui.toast = "找不到本机数据目录".into();
        return;
    };
    match ruminations::open(data, name, goal) {
        Ok(cloud) => {
            if ui.rumination.cloud.name != cloud.name || ui.rumination.cloud.goal != cloud.goal {
                ui.rumination = State::default();
            }
            ui.rumination.cloud = cloud;
            ui.dictionary
                .refresh_from_data_dir(Some(data), ui.note_links);
            ui.rumination.seed = ui
                .dictionary
                .entry_completions("")
                .into_iter()
                .filter(|item| item.name.chars().count() <= LABEL_MAX)
                .take(128)
                .map(|term| RuminationTerm {
                    label: term.name.into(),
                    source: format!("词典：{}", term.name),
                    excerpt: ruminations::excerpt(term.hint),
                })
                .collect();
            ui.rumination.rebuild();
            ui.rumination.open = true;
        }
        Err(error) => ui.toast = error,
    }
}

pub(super) fn reply(ui: &mut UiState, id: &str, result: Result<RuminationLink, String>) {
    ui.rumination.reply(id, result);
}

pub(super) fn paste(state: &mut State, text: &str) {
    if let Some(input) = &mut state.adding {
        let room = LABEL_MAX - input.chars().count();
        input.extend(text.chars().filter(|ch| !ch.is_control()).take(room));
    }
}

pub(super) fn key(state: &mut State, key: KeyEvent, net: Option<&mpsc::Sender<ClientMsg>>) {
    if let Some(input) = &mut state.adding {
        match key.code {
            KeyCode::Esc => state.adding = None,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Enter => {
                let result =
                    crate::data_dir()
                        .ok_or_else(|| "找不到本机数据目录".into())
                        .and_then(|data| {
                            if state.terms.iter().any(|term| {
                                term.label.to_lowercase() == input.trim().to_lowercase()
                            }) {
                                return Err("此词已在云中".into());
                            }
                            ruminations::add_term(data, &state.cloud.name, input)
                        });
                match result {
                    Ok(cloud) => {
                        let label = input.trim().to_owned();
                        state.adding = None;
                        state.cloud = cloud;
                        state.rebuild();
                        if let Some(i) = state.terms.iter().position(|term| term.label == label) {
                            state.focused = i;
                        }
                        state.status.clear();
                    }
                    Err(error) => state.status = error,
                }
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && input.chars().count() < LABEL_MAX
                    && !ch.is_control() =>
            {
                input.push(ch)
            }
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc => state.open = false,
        KeyCode::Char(' ') => state.select(),
        KeyCode::Char('+') if !state.pending() => state.adding = Some(String::new()),
        KeyCode::Left | KeyCode::Char('h') => navigate(state, -1, 0),
        KeyCode::Right | KeyCode::Char('l') => navigate(state, 1, 0),
        KeyCode::Up | KeyCode::Char('k') => navigate(state, 0, -1),
        KeyCode::Down | KeyCode::Char('j') => navigate(state, 0, 1),
        KeyCode::Tab => move_focus(state, 1),
        KeyCode::BackTab => move_focus(state, -1),
        KeyCode::PageUp => state.scroll = state.scroll.saturating_sub(3),
        KeyCode::PageDown => state.scroll = (state.scroll + 3).min(2_000),
        KeyCode::Enter if state.draft.is_none() => {
            let [Some(a), Some(b)] = state.slots else {
                state.status = "先选 A、B 两个词".into();
                return;
            };
            let Some(net) = net else {
                state.status = "尚未连上 Hub".into();
                return;
            };
            let pair = [state.terms[a].clone(), state.terms[b].clone()];
            let id = format!("{}-{}", std::process::id(), rumi_core::protocol::nid());
            if net
                .try_send(ClientMsg::Ruminate {
                    id: id.clone(),
                    goal: state.cloud.goal.clone(),
                    pair: Box::new(pair.clone()),
                })
                .is_err()
            {
                state.status = "碰撞请求未发出".into();
                return;
            }
            state.draft = Some(Draft {
                id,
                pair,
                state: DraftState::Pending(Instant::now()),
            });
            state.scroll = 0;
            state.status = "碰撞中… 可以 Esc 返回，稍后 /ruminate 查看".into();
        }
        KeyCode::Char('s') => {
            let Some(Draft {
                id,
                pair,
                state: DraftState::Ready(link),
            }) = &state.draft
            else {
                return;
            };
            let label = link.label.clone();
            let saved = crate::data_dir()
                .ok_or_else(|| "找不到本机数据目录".into())
                .and_then(|data| ruminations::save(data, &state.cloud, id, pair, link));
            match saved {
                Ok(cloud) => {
                    state.cloud = cloud;
                    state.draft = None;
                    state.slots = [None, None];
                    state.rebuild();
                    if let Some(i) = state.terms.iter().position(|term| term.label == label) {
                        state.focused = i;
                    }
                    state.status = format!("「{label}」已写入本机笔记并回流");
                }
                Err(error) => state.status = error,
            }
        }
        _ => {}
    }
}

fn move_focus(state: &mut State, by: isize) {
    if !state.terms.is_empty() {
        state.focused =
            (state.focused as isize + by).rem_euclid(state.terms.len() as isize) as usize;
    }
}

fn navigate(state: &mut State, dx: i32, dy: i32) {
    let Some((_, focus)) = state.hits.iter().find(|(i, _)| *i == state.focused) else {
        move_focus(state, dx.signum() as isize + dy.signum() as isize);
        return;
    };
    let (x, y) = center(*focus);
    if let Some((id, _)) = state
        .hits
        .iter()
        .filter_map(|(id, hit)| {
            let (nx, ny) = center(*hit);
            let horizontal = nx - x;
            let vertical = ny - y;
            let forward = dx * horizontal + dy * vertical;
            let cross = dx * vertical - dy * horizontal;
            (forward > 0).then_some((*id, forward + 3 * cross.abs()))
        })
        .min_by_key(|(_, distance)| *distance)
    {
        state.focused = id;
    } else {
        move_focus(state, dx.signum() as isize + dy.signum() as isize);
    }
}

fn center(rect: Rect) -> (i32, i32) {
    (i32::from(rect.x + rect.width / 2), i32::from(rect.y))
}

pub(super) fn mouse(state: &mut State, mouse: MouseEvent) {
    if state.adding.is_none() && mouse.kind == MouseEventKind::Up(MouseButton::Left) {
        if let Some((id, _)) = state.hits.iter().find(|(_, rect)| {
            rect.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
        }) {
            state.focused = *id;
            state.select();
        }
    }
}

fn clips(text: &str, width: u16) -> String {
    if text.width() <= usize::from(width) {
        return text.into();
    }
    let mut budget = usize::from(width.saturating_sub(1));
    let mut prefix = text
        .chars()
        .take_while(|ch| {
            let w = ch.width().unwrap_or(0);
            if w > budget {
                return false;
            }
            budget -= w;
            true
        })
        .collect::<String>();
    prefix.push('…');
    prefix
}

fn labels(state: &State, area: Rect) -> Vec<(usize, Rect, String)> {
    if area.is_empty() {
        return Vec::new();
    }
    let cols = (area.width / 19).max(1);
    let spacing = if area.height >= 8 { 2 } else { 1 };
    let page_size = usize::from(cols) * usize::from(area.height / spacing);
    let start = state.focused / page_size * page_size;
    let cell = area.width / cols;
    state
        .terms
        .iter()
        .enumerate()
        .skip(start)
        .take(page_size)
        .map(|(i, term)| {
            let mut hash = DefaultHasher::new();
            term.label.hash(&mut hash);
            let slot = (i - start) as u16;
            let label = clips(&term.label, cell.saturating_sub(3).max(1));
            let width = label.width().max(1) as u16;
            let spare = cell.saturating_sub(width);
            let offset = (hash.finish() % u64::from(spare.max(1))) as u16;
            let x = area.x + (slot % cols) * cell + offset;
            let y = area.y + (slot / cols) * spacing;
            (i, Rect::new(x, y, width, 1), label)
        })
        .collect()
}

pub(super) fn draw(frame: &mut Frame, state: &mut State) {
    state.hits.clear();
    if !state.open {
        return;
    }
    let screen = frame.area();
    let area = if screen.width >= 76 && screen.height >= 20 {
        Rect::new(
            screen.x + 3,
            screen.y + 2,
            screen.width - 6,
            screen.height - 4,
        )
    } else {
        screen
    };
    frame.render_widget(Clear, area);
    let block = Block::bordered().title(format!(" 思考云 · {} ", state.cloud.name));
    let inside = block.inner(area);
    frame.render_widget(block, area);
    if inside.height < 6 || inside.width < 5 {
        frame.render_widget(Paragraph::new("放大窗口 · Esc 返回"), inside);
        return;
    }
    let header = Rect::new(inside.x, inside.y, inside.width, 2);
    frame.render_widget(
        Paragraph::new(format!("目标：{}", state.cloud.goal))
            .style(Style::default().fg(Color::Cyan))
            .wrap(Wrap { trim: true }),
        header,
    );
    let ready = state.draft.as_ref().and_then(|draft| match &draft.state {
        DraftState::Ready(link) => Some(link),
        DraftState::Pending(_) => None,
    });
    let foot_height = if ready.is_some() {
        (inside.height / 2).max(3)
    } else {
        3
    };
    let cloud = Rect::new(
        inside.x,
        inside.y + 2,
        inside.width,
        inside.height - 2 - foot_height,
    );
    let labels = labels(state, cloud);
    state.hits = labels.iter().map(|(i, rect, _)| (*i, *rect)).collect();
    if !cloud.is_empty() {
        let point = |id| {
            state.hits.iter().find(|(i, _)| *i == id).map(|(_, rect)| {
                let (x, _) = center(*rect);
                (
                    f64::from(x - i32::from(cloud.x)) + 0.5,
                    f64::from(cloud.bottom() - rect.y) - 0.65,
                )
            })
        };
        let segment = |a, b, color| {
            let (x1, y1) = point(a)?;
            let (x2, y2) = point(b)?;
            Some(canvas::Line {
                x1,
                y1,
                x2,
                y2,
                color,
            })
        };
        frame.render_widget(
            canvas::Canvas::default()
                .marker(Marker::Braille)
                .x_bounds([0., f64::from(cloud.width)])
                .y_bounds([0., f64::from(cloud.height)])
                .paint(|ctx| {
                    for (id, _, _) in &labels {
                        let Some((x, y)) = point(*id) else { continue };
                        ctx.draw(&canvas::Points {
                            coords: &[(x - 0.5, y - 0.7), (x + 1.5, y - 0.4)],
                            color: Color::DarkGray,
                        });
                    }
                    for saved in &state.cloud.links {
                        let locate =
                            |label: &str| state.terms.iter().position(|term| term.label == label);
                        if let Some(id) = locate(&saved.term.label) {
                            for label in &saved.inputs {
                                if let Some(line) = locate(label)
                                    .and_then(|other| segment(id, other, Color::DarkGray))
                                {
                                    ctx.draw(&line);
                                }
                            }
                        }
                    }
                    if let [Some(a), Some(b)] = state.slots {
                        if let Some(line) = segment(a, b, Color::Cyan) {
                            ctx.draw(&line);
                            if let Some(DraftState::Pending(since)) =
                                state.draft.as_ref().map(|draft| &draft.state)
                            {
                                let t = (since.elapsed().as_millis() % 1200) as f64 / 1200.;
                                let x = line.x1 + (line.x2 - line.x1) * t;
                                let y = line.y1 + (line.y2 - line.y1) * t;
                                ctx.draw(&canvas::Points {
                                    coords: &[(x, y), (x, y + 0.26)],
                                    color: Color::White,
                                });
                            }
                        }
                    }
                }),
            cloud,
        );
    }
    for (i, rect, label) in labels {
        let mut style = if state.slots.contains(&Some(i)) {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if state
            .cloud
            .links
            .iter()
            .any(|link| link.term.label == state.terms[i].label)
        {
            Style::default().fg(Color::Magenta)
        } else {
            Style::default().fg(Color::Gray)
        };
        if state.focused == i {
            style = style.add_modifier(Modifier::REVERSED);
        }
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(label).style(style), rect);
    }
    let footer = Rect::new(inside.x, cloud.bottom(), inside.width, foot_height);
    let slot = |i: usize| {
        state.slots[i]
            .map(|idx| state.terms[idx].label.as_str())
            .unwrap_or("—")
    };
    let location = if state.terms.is_empty() {
        0
    } else {
        state.focused + 1
    };
    frame.render_widget(
        Paragraph::new(format!(
            "A {}  ×  B {}  [{location}/{}]",
            slot(0),
            slot(1),
            state.terms.len()
        )),
        Rect::new(footer.x, footer.y, footer.width, 1),
    );
    let detail = state
        .adding
        .as_ref()
        .map(|input| format!("新词：{input}"))
        .or_else(|| (!state.status.is_empty()).then(|| state.status.clone()))
        .or_else(|| {
            state
                .terms
                .get(state.focused)
                .map(|term| format!("{} · {}", term.source, term.excerpt))
        })
        .unwrap_or_else(|| "词池为空；按 + 加词".into());
    frame.render_widget(
        Paragraph::new(detail),
        Rect::new(footer.x, footer.y + 1, footer.width, 1),
    );
    let guide = if state.adding.is_some() {
        "Enter 加入 · Esc 取消"
    } else if ready.is_some() {
        "s 保存 · PgUp/PgDn 滚动预览 · 空格重新选词 · Esc 返回"
    } else {
        "↑↓←→/Tab 移动 · 空格/点击选词 · + 加词 · Enter 碰撞 · s 保存 · Esc 返回"
    };
    frame.render_widget(
        Paragraph::new(guide),
        Rect::new(footer.x, footer.bottom() - 1, footer.width, 1),
    );
    if let Some(link) = ready {
        let preview = Rect::new(footer.x, footer.y + 2, footer.width, footer.height - 3);
        frame.render_widget(
            Paragraph::new(format!(
                "{} · 模型联想，未核实\n{}",
                link.label, link.insight
            ))
            .wrap(Wrap { trim: false })
            .scroll((state.scroll, 0)),
            preview,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> State {
        State {
            open: true,
            terms: ["词条甲", "long mixed 中英 term", "词条丙"]
                .map(|label| RuminationTerm {
                    label: label.into(),
                    source: "测试".into(),
                    excerpt: String::new(),
                })
                .into(),
            ..State::default()
        }
    }

    #[test]
    fn resize_keeps_focus_slots_and_non_overlapping_labels() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut state = fixture();
        state.select();
        state.focused = 1;
        state.select();
        let mut terminal = Terminal::new(TestBackend::new(62, 16)).unwrap();
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert!(state.hits.iter().any(|(i, _)| *i == state.focused));
        terminal.backend_mut().resize(10, 10);
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert!(state.hits.iter().any(|(i, _)| *i == state.focused));
        for width in [62, 10, 4] {
            let area = Rect::new(0, 0, width, 8);
            let labels = labels(&state, area);
            assert!(labels.iter().any(|(i, _, _)| *i == state.focused));
            for (i, (_, rect, text)) in labels.iter().enumerate() {
                assert!(rect.right() <= area.right());
                assert_eq!(rect.width as usize, text.width());
                assert!(labels[i + 1..]
                    .iter()
                    .all(|(_, next, _)| !rect.intersects(*next)));
            }
        }
        assert_eq!(state.slots, [Some(0), Some(1)]);
        state.select();
        assert_eq!(state.slots, [Some(0), None]);
    }

    #[test]
    fn only_a_matching_pending_result_becomes_a_preview() {
        let mut state = fixture();
        state.draft = Some(Draft {
            id: "current".into(),
            pair: [state.terms[0].clone(), state.terms[1].clone()],
            state: DraftState::Pending(Instant::now()),
        });
        state.reply("stale", Err("wrong".into()));
        assert!(state.pending());
        state.reply(
            "current",
            Ok(RuminationLink {
                label: "联结".into(),
                insight: "结果".into(),
            }),
        );
        state.reply("current", Err("duplicate".into()));
        assert!(matches!(state.draft.unwrap().state, DraftState::Ready(_)));
    }
}
